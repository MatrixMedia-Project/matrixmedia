use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::info;

use mm_api::middleware::AuthConfig;
use mm_api::state::AppState;
use mm_core::cache::{RedisCache, TokenCache};
use mm_core::config::Config;
use mm_core::media::{CdnStorage, LocalStorage, MediaStorage};
use mm_core::metrics::Metrics;
use mm_db::Database;
use mm_db::PgDatabase;
use mm_matrix::appservice::AppserviceHandler;
use mm_payment::EntitlementService;
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use mm_payment::stripe::StripeProvider;
use mm_sfu::livekit::LiveKitAdapter;
use mm_sfu::{CircuitBreakerAdapter, SfuAdapter};

/// Wire up all services and start the HTTP servers.
///
/// Returns when the cancellation token is triggered (graceful shutdown).
pub async fn run(
    // `mut` for one reason: a misconfigured S1 proxy is forced off below rather
    // than allowed to break every viewer join (FR-346).
    mut config: Config,
    cancel: CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let client_bind = config.server.client_bind.clone();
    let admin_bind = config.server.admin_bind.clone();
    let metrics_port = config.server.metrics_port;

    // ---------------------------------------------------------------
    // 1. Database (PostgreSQL -- single DB for all tables)
    // ---------------------------------------------------------------
    let pg_url = &config.database.url;
    let db = PgDatabase::new(pg_url).await?;
    db.migrate().await?;
    info!("PostgreSQL database initialized");

    // ---------------------------------------------------------------
    // 1b. Dashboard settings: import (first boot), overlay, safe mode.
    //     From here on `config` is the EFFECTIVE config (file + env + database);
    //     handlers read the live copy through the settings handle.
    // ---------------------------------------------------------------
    let (keys, key_error) = match mm_core::settings::crypto::KeyRing::from_env() {
        Ok(keys) => (keys, None),
        Err(e) => {
            tracing::error!(error = %e, "settings: encryption key unusable — secrets stay file/env-sourced");
            (None, Some(e))
        }
    };
    let settings = mm_api::settings_service::SettingsService::boot(
        db.pool().clone(),
        config,
        keys,
        mm_api::settings_service::BootOptions { key_error, ..mm_api::settings_service::BootOptions::production() },
        cancel.clone(),
    )
    .await?;
    let config: Config = (*settings.handle().load()).clone();
    let config_handle = settings.handle().clone();
    let widget_dir = config.server.widget_dir.clone();
    if config.server.cors_origins.is_empty() {
        tracing::warn!(
            "No MM_CORS_ORIGINS configured, using localhost defaults. Set explicit origins for production."
        );
    }
    // Name the alert webhook's mode once: "Config override: MM_ALERT_WEBHOOK_TOKEN" is
    // also logged for an empty value, so it cannot confirm a token took effect.
    if config.server.alert_webhook_token.is_empty() {
        tracing::warn!(
            "alert webhook: MM_ALERT_WEBHOOK_TOKEN not set; /_mm/internal/alert-webhook accepts any request \
             that reaches mm-core directly from a private address. Set it wherever something NATs traffic \
             to mm-core's port (deploy/README.md, Observability)."
        );
    } else {
        tracing::info!("alert webhook: bearer token required");
    }

    // ---------------------------------------------------------------
    // 2. Homeserver client
    // ---------------------------------------------------------------
    let bot_user_id = format!(
        "@{}:{}",
        config.matrix.bot_localpart, config.matrix.server_name
    );
    let hs_client = mm_matrix::client::HomeserverClient::new(
        config.matrix.homeserver_url.clone(),
        config.matrix.as_token.clone(),
        bot_user_id,
    );

    // ---------------------------------------------------------------
    // 3. SFU adapter (LiveKit + circuit breaker)
    // ---------------------------------------------------------------
    let livekit_url = config
        .sfu
        .livekit_url
        .clone()
        .unwrap_or_else(|| "http://localhost:7880".to_string());
    let lk_adapter = LiveKitAdapter::new(
        livekit_url,
        config.sfu.livekit_api_key.clone(),
        config.sfu.livekit_api_secret.clone(),
        config.sfu.livekit_public_url.clone(),
    );
    let sfu = CircuitBreakerAdapter::new(lk_adapter);
    info!("SFU adapter: {}", sfu.name());

    // ---------------------------------------------------------------
    // 4. Token cache
    // ---------------------------------------------------------------
    let token_cache = TokenCache::default();

    // ---------------------------------------------------------------
    // 5. Media storage backend
    // ---------------------------------------------------------------
    let storage: Box<dyn MediaStorage> = match config.storage.backend.as_str() {
        "s3" => {
            #[cfg(feature = "s3")]
            {
                use mm_core::media::S3Storage;
                let s3 = S3Storage::new(&config.storage.s3)
                    .await
                    .map_err(|e| format!("S3 storage init failed: {e}"))?;
                info!("Storage backend: S3 (bucket={})", config.storage.s3.bucket);
                if config.cdn.enabled {
                    info!(
                        "CDN enabled: {} (TTL={}s)",
                        config.cdn.base_url, config.cdn.default_ttl_secs
                    );
                    Box::new(CdnStorage::new(
                        s3,
                        config.cdn.base_url.clone(),
                        config.cdn.signing_key.clone(),
                        Duration::from_secs(config.cdn.default_ttl_secs),
                    ))
                } else {
                    Box::new(s3)
                }
            }
            #[cfg(not(feature = "s3"))]
            {
                return Err("S3 storage backend requested but not compiled in. \
                            Build with --features s3"
                    .into());
            }
        }
        _ => {
            info!("Storage backend: local ({})", config.storage.local_path);
            let local = LocalStorage::new(&config.storage.local_path);
            if config.cdn.enabled {
                info!(
                    "CDN enabled: {} (TTL={}s)",
                    config.cdn.base_url, config.cdn.default_ttl_secs
                );
                Box::new(CdnStorage::new(
                    local,
                    config.cdn.base_url.clone(),
                    config.cdn.signing_key.clone(),
                    Duration::from_secs(config.cdn.default_ttl_secs),
                ))
            } else {
                Box::new(local)
            }
        }
    };
    let media_storage = Arc::<dyn MediaStorage>::from(storage);

    // ---------------------------------------------------------------
    // 6. Appservice handler — wired with the database pool, so the newsfeed
    //    indexer fan-out has a Postgres connection.
    // ---------------------------------------------------------------
    //    ADR-0011: it reads the built-in namespaces plus the configured one and
    //    every namespace this server has written (read once here; both
    //    settings apply on restart).
    let mut written_namespaces = vec![config.matrix.event_namespace.clone()];
    match mm_db::Database::list_event_namespaces(&db).await {
        Ok(history) => written_namespaces.extend(
            history
                .into_iter()
                .filter(|(_, profile)| mm_core::event_namespace::is_known_profile(profile))
                .map(|(namespace, _)| namespace),
        ),
        Err(e) => tracing::warn!(error = %e, "could not read the event namespace history"),
    }
    let appservice_handler = AppserviceHandler::with_feed_indexer(
        hs_client.clone(),
        db.pool().clone(),
        config.matrix.server_name.clone(),
    )
    .with_read_namespaces(written_namespaces)
    .with_feed_sender_check(mm_matrix::feed_indexer::SenderCheck::from_setting(
        &config.matrix.feed_sender_check,
    ))
    .with_federation_lists(
        config.federation.allow_list.clone(),
        config.federation.deny_list.clone(),
    );

    // ---------------------------------------------------------------
    // 7. Prometheus metrics
    // ---------------------------------------------------------------
    let metrics = Metrics::new();
    metrics
        .event_legacy_contract_active
        .set(i64::from(config.matrix.legacy_contract_active()));

    // ---------------------------------------------------------------
    // 7b. Redis cache (optional -- shared L2 cache across instances)
    //     The connect gives up after mm_core::cache::REDIS_CONNECT_TIMEOUT, so an
    //     unreachable redis_url cannot hold up the API and the dashboard. Never log the
    //     URL: it may carry a password.
    // ---------------------------------------------------------------
    let redis_cache: Option<Arc<RedisCache>> = if !config.monetization.redis_url.is_empty() {
        match RedisCache::new(&config.monetization.redis_url).await {
            Ok(r) => {
                info!("Redis cache connected");
                Some(Arc::new(r))
            }
            Err(e) => {
                tracing::warn!(error = %e, "Redis unavailable, falling back to moka");
                None
            }
        }
    } else {
        info!("No MM_REDIS_URL configured -- using moka-only caching");
        None
    };

    // ---------------------------------------------------------------
    // 7c. Monetization: Stripe (conditional)
    // ---------------------------------------------------------------
    // The PG pool is shared from PgDatabase -- no separate connection needed.
    // Each Stripe webhook in flight holds two of its connections: size the
    // webhook slots for this pool, so a burst cannot starve API traffic.
    mm_api::monetization::init_webhook_slots(db.pool().options().get_max_connections());
    let db_pool = db.pool().clone();
    let (stripe_client, payment_registry, entitlement_service) =
        if config.monetization.enabled {
            // Last check before the keys are used, with the same rules and build policy
            // (release build, MM_ALLOW_MOCK) the settings overlay applied: a stored value
            // that breaks them already put the server in safe mode, so only a file/env
            // value can still fail here — e.g. a mock Stripe key in a release build.
            let policy = settings.build_policy();
            config
                .monetization
                .validate_for(policy)
                .map_err(|e| format!("Monetization config: {e}"))?;
            if policy.release_build
                && config
                    .monetization
                    .stripe_secret_key
                    .starts_with(mm_core::config::MOCK_STRIPE_KEY_PREFIX)
            {
                tracing::warn!("MockProvider keys allowed in release build via MM_ALLOW_MOCK=true");
            }

            info!("Monetization enabled -- using shared PG pool");
            if config.monetization.stripe_connect_mode == "destination" {
                tracing::warn!(
                    "Stripe destination mode: creators' money passes through this operator's Stripe account"
                );
            }

            // Create Stripe client (honoring MM_STRIPE_API_BASE for test/fake servers)
            let stripe_api_base = config.monetization.stripe_api_base.as_str();
            let stripe =
                stripe::Client::from_url(stripe_api_base, &config.monetization.stripe_secret_key);
            info!("Stripe client initialized (api_base={stripe_api_base})");

            // Build payment provider registry
            let mut registry = PaymentProviderRegistry::new();
            // Per-user sandbox (V047): always available under the "mock"
            // name so mock-flagged users resolve to it while everyone else
            // uses the real provider on the same server. Never selected
            // unless the caller is allowlisted (fail closed).
            registry.register(Arc::new(MockProvider::new()));
            if config
                .monetization
                .stripe_secret_key
                .starts_with(mm_core::config::MOCK_STRIPE_KEY_PREFIX)
                || config.monetization.stripe_secret_key.is_empty()
            {
                info!("Using MockProvider as 'stripe' (no real Stripe key configured)");
                registry.register(Arc::new(MockProvider::with_name("stripe")));
            } else {
                let stripe_provider = Arc::new(StripeProvider::with_api_base(
                    stripe_api_base,
                    &config.monetization.stripe_secret_key,
                    &config.monetization.webhook_signing_secret,
                ));
                registry.register(stripe_provider);
            }
            info!("Payment registry: {:?}", registry.available_providers());

            // Per-user sandbox seed (V047): merge configured MXIDs into the
            // allowlist. Insert-if-absent only: the admin endpoint manages
            // the list afterwards, and a restart must not re-enable a user
            // the admin disabled (nor clear auto_settle).
            for mxid in &config.monetization.mock_users {
                match db.seed_mock_user(mxid).await {
                    Ok(_) => info!("Payments sandbox seeded for {mxid}"),
                    Err(e) => tracing::warn!(
                        "Payments sandbox seed failed for {mxid}: {e}"
                    ),
                }
            }

            // Initialize entitlement service when subscriptions are enabled.
            let ent_service = if config.monetization.subscriptions_enabled {
                info!("Entitlement service initialized (subscriptions enabled)");
                Some(Arc::new(EntitlementService::new(
                    db_pool.clone(),
                    redis_cache.clone(),
                    Some(metrics.redis_fallback_total.clone()),
                )))
            } else {
                None
            };

            (
                Some(stripe),
                Some(Arc::new(registry)),
                ent_service,
            )
        } else {
            info!("Monetization disabled -- skipping Stripe init");
            (stripe_client_while_off(&config.monetization), None, None)
        };
    // What works only with payments goes by this, not by the setting: it is never on without
    // the Stripe client and the registry that were made above. A client alone does not mean it.
    let payments_on = stripe_client.is_some() && payment_registry.is_some();
    let payments_pool = payments_on.then(|| db_pool.clone());

    // ---------------------------------------------------------------
    // 8. Build shared AppState
    // ---------------------------------------------------------------
    // ---------------------------------------------------------------
    // 8a. Advertising engine (Phase 9)
    // ---------------------------------------------------------------
    let ad_engine = if config.advertising.enabled {
        if let Some(ref pool) = payments_pool {
            let public_url = config.server.public_url.clone().unwrap_or_default();
            let engine = mm_ads::AdDecisionEngine::new(
                config.advertising.clone(),
                pool.clone(),
                public_url,
            );
            info!("Advertising engine initialized");
            Some(Arc::new(engine))
        } else {
            tracing::warn!("Advertising enabled but no PG pool -- skipping ad engine");
            None
        }
    } else {
        None
    };

    // ---------------------------------------------------------------
    // 8b. Media switch client (Phase 9 — ad injection via WebRTC switching)
    // ---------------------------------------------------------------
    if config.advertising.switch_auth_secret_opt().is_some() {
        info!("mm-switch auth: HMAC token signing enabled");
    }
    if config.turn.shared_secret_opt().is_some() {
        info!(
            "TURN ephemeral credentials enabled (ttl={}s, {} url(s))",
            config.turn.ttl_secs,
            config.turn.urls.len()
        );
    }

    // The configured switch_url is the fleet's ORIGIN. Fleet nodes are added to
    // the pool at runtime by the fleet runner; with none registered the pool
    // resolves everything to this client, which is byte-for-byte the behaviour
    // before the pool existed (FR-102).
    // FR-346 needs a secret: the proxy mints a per-request viewer-role token, and
    // forwarding an UNBOUND offer would place a viewer on a node with no identity
    // at all. Rather than refuse to boot — mm-core is the whole service, and taking
    // it down is worse than not proxying — the proxy stays off and this says so.
    // The rule itself is `switch_proxy::proxy_enabled`, applied where the join
    // reads the config: `config` here is a copy, so clearing a flag on it would
    // change nothing a handler sees.
    // The proxy is wanted with its flag or with a relay media path (relays are reached only
    // through it).
    let relay_path =
        mm_core::fleet::media_path::effective(config.fleet.media_path, config.fleet.mode)
            != mm_core::config::MediaPath::Core;
    if (config.fleet.proxy_viewers || relay_path) && !mm_api::switch_proxy::proxy_enabled(&config) {
        tracing::error!(
            "fleet.proxy_viewers or a relay fleet.media_path is set but \
             MM_SWITCH_AUTH_SECRET is unset — the S1 proxy cannot mint a bound viewer \
             token, so it stays OFF, clients keep talking to the switch directly and no \
             viewer reaches a relay. Set the secret to enable it."
        );
    }
    if mm_api::switch_proxy::proxy_enabled(&config) {
        info!("S1 viewer proxy: ENABLED — clients will signal through mm-core (FR-346)");
    }

    let switch_pool = if !config.advertising.switch_url.is_empty() {
        let client = match config.advertising.switch_auth_secret_opt() {
            Some(secret) => mm_core::switch_client::SwitchClient::with_auth(
                &config.advertising.switch_url,
                secret.to_string(),
            ),
            None => mm_core::switch_client::SwitchClient::new(&config.advertising.switch_url),
        };
        info!(
            "Media switch origin: {} (fleet mode: {})",
            config.advertising.switch_url, config.fleet.mode
        );
        Some(Arc::new(mm_api::switch_pool::SwitchPool::new(Arc::new(
            client,
        ))))
    } else {
        None
    };

    // Built once, here. The discovery handlers used to construct one per request, which
    // meant the engine's 5-minute cache started cold every single time — so the
    // unauthenticated trending endpoint ran a full recalculation on every hit.
    let trending_engine = payments_pool.clone().map(|pool| {
        Arc::new(mm_recommendations::trending::TrendingEngine::new(
            pool,
            config.matrix.server_name.clone(),
        ))
    });

    // The bot's DMs to subscribers (a creator's Stripe disconnect notice, a creator's closed
    // account), sent into the same account room the credit notices use. Also with payments
    // off: subscriptions from before may still run.
    let subscriber_notifier = Some(mm_api::account_notices::SubscriberNotifier::new(Arc::new(
        mm_api::account_notices::BotNotifier::new(db_pool.clone(), hs_client.clone()),
    )));

    let shared_state = Arc::new(AppState {
        db: Box::new(db),
        sfu: Box::new(sfu),
        hs_client,
        token_cache,
        config_handle: config_handle.clone(),
        settings: settings.clone(),
        appservice_handler,
        metrics,
        started_at: std::time::Instant::now(),
        db_pool,
        payments_on,
        stripe_client,
        payment_registry,
        // The demo wallet (mm-fakestripe) is a local one, over plain HTTP. Demo mode is
        // refused together with a live Stripe key.
        lnurl_client: if config.monetization.demo_mode {
            mm_payment::lnurl::LnurlPayClient::new_allowing_local()
        } else {
            mm_payment::lnurl::LnurlPayClient::new()
        },
        lightning_rate: mm_payment::rate::LightningRate::from_mempool_space(),
        entitlement_service,
        redis: redis_cache,
        ad_engine,
        switch_pool,
        broadcast_servers: Arc::new(mm_api::broadcast_servers::SnapshotCell::new()),
        ad_switches: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        signup_limiter: mm_api::rate_limit::LiveQuotaLimiter::new(
            config.matrix.signup_rate_limit_per_ip_per_hour,
        ),
        signup_avail_limiter: mm_api::rate_limit::SignupRateLimiter::new(60),
        synapse_admin: std::sync::Arc::new(mm_core::synapse_admin::SynapseAdminClient::new(
            &config.matrix.homeserver_url,
            config.matrix.synapse_registration_secret.clone(),
        )),
        media_storage,
        announcement_cache: Arc::new(
            moka::future::Cache::builder()
                .max_capacity(1)
                .time_to_live(std::time::Duration::from_secs(30))
                .build(),
        ),
        feed_cache: Arc::new(
            moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(std::time::Duration::from_secs(30))
                .build(),
        ),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(
            config.server.search_rate_limit_per_minute,
        ),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        stream_edit_limiter: mm_api::rate_limit::SignupRateLimiter::per_minute(
            mm_api::rate_limit::STREAM_EDITS_PER_MINUTE,
        ),
        permissions_cache: Arc::new(mm_api::middleware::tier_gate::new_permissions_cache()),
        trending_engine,
        subscriber_notifier,
    });

    // Federated catalogue puller (F3): every 5 minutes, pull each
    // allow-listed peer's catalogue delta into our index. No peers
    // configured = the task idles. Failures are logged, never fatal.
    {
        let state = shared_state.clone();
        let peers: Vec<String> = config
            .federation
            .allow_list
            .iter()
            .filter(|p| !mm_core::federation::is_deny_listed(p, &config.federation.deny_list))
            .cloned()
            .collect();
        if config.federation.enabled && !peers.is_empty() {
            let peers = Arc::new(peers);
            let pull_cancel = cancel.clone();
            supervise("federated_catalogue_pull", cancel.clone(), move || {
                let (state, peers) = (state.clone(), peers.clone());
                let due = tokio::time::interval(Duration::from_secs(300));
                paced("federated_catalogue_pull", due, pull_cancel.clone(), move || {
                    let (state, peers) = (state.clone(), peers.clone());
                    async move { mm_api::federation_catalog::pull_peers(&state, &peers).await }
                })
            });
        }
    }

    // Subscription reconcile (TWITCH-72): daily Stripe-vs-DB comparison,
    // recorded for the operator report. Runs only make sense with a pool.
    if shared_state.payments_on {
        let (state, reconcile_cancel) = (shared_state.clone(), cancel.clone());
        supervise("subscription_reconcile", cancel.clone(), move || {
            let state = state.clone();
            let due = mm_api::subs_reconcile::schedule();
            paced("subscription_reconcile", due, reconcile_cancel.clone(), move || {
                let state = state.clone();
                async move { mm_api::subs_reconcile::scheduled_run(&state).await }
            })
        });
        // Every 5 minutes: pending cancels whose period is over, and the next month of the free ones.
        let (state, lapsed_cancel) = (shared_state.clone(), cancel.clone());
        supervise("lapsed_cancellations", cancel.clone(), move || {
            let state = state.clone();
            let mut due = tokio::time::interval(Duration::from_secs(300));
            due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            paced("lapsed_cancellations", due, lapsed_cancel.clone(), move || {
                let state = state.clone();
                async move {
                    mm_api::monetization::sweep_lapsed_cancellations(&state).await;
                    mm_api::monetization::renew_free_subscriptions(&state).await;
                }
            })
        });
    }

    // Closed Matrix accounts: what they pay and are paid is stopped, and what they left here
    // is cleaned up. Also with payments off: what was sold before still runs at Stripe.
    {
        let (state, closed_cancel) = (shared_state.clone(), cancel.clone());
        supervise("closed_accounts", cancel.clone(), move || {
            let state = state.clone();
            let due = mm_api::closed_accounts::schedule();
            paced("closed_accounts", due, closed_cancel.clone(), move || {
                let state = state.clone();
                async move { mm_api::closed_accounts::run(&state).await }
            })
        });
    }

    // What still runs in a channel that an operator has blocked.
    {
        let (state, blocked_cancel) = (shared_state.clone(), cancel.clone());
        supervise("blocked_channels", cancel.clone(), move || {
            let state = state.clone();
            let due = mm_api::channels::schedule();
            paced("blocked_channels", due, blocked_cancel.clone(), move || {
                let state = state.clone();
                async move { mm_api::channels::keep_blocked(&state).await }
            })
        });
    }

    // Re-attach MP4 transcode pollers to rows orphaned by a restart
    // (one-shot sweep; see mm_api::mp4_tracker).
    // Recordings live on the origin, so the tracker polls the origin.
    if let Some(switch) = shared_state.origin_switch() {
        tokio::spawn(mm_api::mp4_tracker::resume_pending(
            shared_state.db_pool.clone(),
            switch,
            mm_api::mp4_tracker::Pace::default(),
        ));
    }
    // Files of deleted recordings that the media server still has.
    if let Some(switch) = shared_state.origin_switch() {
        let pool = shared_state.db_pool.clone();
        let files_cancel = cancel.clone();
        supervise("recording_file_deletions", cancel.clone(), move || {
            mm_api::recording_files::run(pool.clone(), switch.clone(), files_cancel.clone())
        });
    }

    // No caption boot sweep: mm-caption-worker polls `pending` rows itself,
    // so a restart needs no re-drive — the worker reclaims them on its next
    // poll (crash-safe by construction, see mm-caption-worker).

    // ---------------------------------------------------------------
    // 9. Auth config for middleware extractors
    // ---------------------------------------------------------------
    let auth_config = AuthConfig {
        jwt_signing_key: config.jwt_signing_key.clone(),
        admin_token: config.server.admin_token.clone(),
        hs_token: config.matrix.hs_token.clone(),
        matrix_homeserver_url: config.matrix.homeserver_url.clone(),
    };

    // ---------------------------------------------------------------
    // 10. Build routers
    // ---------------------------------------------------------------
    // The client port's routes, assembled in mm_api so the route-presence
    // test (crates/mm-api/tests/route_presence.rs) checks exactly these.
    if let Some(dir) = widget_dir.as_deref().filter(|d| !d.is_empty()) {
        info!("Serving widget static files from {dir} at /_mm/widget/");
    }
    let client_app = mm_api::client_port_router(shared_state.clone(), widget_dir.as_deref());

    let client_router = mm_api::middleware::apply_middleware(
        client_app,
        config_handle.clone(),
        auth_config.clone(),
    );
    let admin_router = mm_api::middleware::apply_middleware(
        mm_api::admin_router(shared_state.clone()),
        config_handle.clone(),
        auth_config,
    );

    let metrics_router = mm_api::metrics_router(shared_state.clone());

    // ---------------------------------------------------------------
    // 11. Bind listeners
    // ---------------------------------------------------------------

    // Bind client API.
    let client_listener = tokio::net::TcpListener::bind(&client_bind).await?;
    info!("Client API listening on {client_bind}");

    // Bind admin API.
    let admin_listener = tokio::net::TcpListener::bind(&admin_bind).await?;
    info!("Admin API listening on {admin_bind}");

    // Bind metrics API.
    let metrics_addr = SocketAddr::from(([0, 0, 0, 0], metrics_port));
    let metrics_listener = tokio::net::TcpListener::bind(metrics_addr).await?;
    info!("Metrics endpoint listening on {metrics_addr}");

    // ---------------------------------------------------------------
    // 12. Spawn servers
    // ---------------------------------------------------------------

    let cancel_clone = cancel.clone();

    // Serve client API. With the peer address: the alert webhook trusts a
    // tokenless request only when it comes straight from a private address.
    let client_handle = tokio::spawn(async move {
        axum::serve(
            client_listener,
            client_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(cancel_clone.cancelled_owned())
        .await
        .expect("client server failed");
    });

    let cancel_clone = cancel.clone();

    // Serve admin API.
    let admin_handle = tokio::spawn(async move {
        axum::serve(admin_listener, admin_router)
            .with_graceful_shutdown(cancel_clone.cancelled_owned())
            .await
            .expect("admin server failed");
    });

    let cancel_clone = cancel.clone();

    // Serve metrics API.
    let metrics_handle = tokio::spawn(async move {
        axum::serve(metrics_listener, metrics_router)
            .with_graceful_shutdown(cancel_clone.cancelled_owned())
            .await
            .expect("metrics server failed");
    });

    // SFU health poller — keeps `mm_sfu_health_status` truthful instead of
    // sitting at the IntGauge default of 0 (which Grafana / alerts read as
    // "unhealthy"). Without this loop nothing ever sets the gauge, so the
    // metric is permanently 0 even when LiveKit is fine.
    //
    // 15s tick matches Prometheus' default scrape interval; circuit breaker
    // already debounces/short-circuits failing calls so we don't hammer
    // LiveKit during outages.
    let sfu_poll_state = shared_state.clone();
    let sfu_poll_cancel = cancel.clone();
    supervise("sfu_health_poll", cancel.clone(), move || {
        let sfu_poll_state = sfu_poll_state.clone();
        let sfu_poll_cancel = sfu_poll_cancel.clone();
        async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = sfu_poll_cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let healthy = sfu_poll_state.sfu.health_check().await.is_ok();
                    sfu_poll_state.metrics.sfu_health_status.set(if healthy { 1 } else { 0 });
                    mm_core::metrics_global::heartbeat("sfu_health_poll");
                }
            }
        }
        }
    });

    // Reports: every minute, fetch what is new in Synapse and tell the operators' room about
    // everything that is new. Failures are logged and tried again in the next minute.
    let mod_sync_state = shared_state.clone();
    let mod_sync_cancel = cancel.clone();
    supervise("moderation_sync", cancel.clone(), move || {
        let mod_sync_state = mod_sync_state.clone();
        let mod_sync_cancel = mod_sync_cancel.clone();
        async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = mod_sync_cancel.cancelled() => break,
                _ = ticker.tick() => {
                    mm_api::reports::check_reports(&mod_sync_state).await;
                    // Beats on a failed sync too: the loop is alive and retrying, which is
                    // a different condition from the loop being gone. Sync failures have
                    // their own signal.
                    mm_core::metrics_global::heartbeat("moderation_sync");
                }
            }
        }
        }
    });

    // Catalogue sync: keep this server's public channels and categories in
    // the search catalogue, so a channel unlisted in the app drops out within one tick.
    // Failures log and retry next tick.
    let cat_sync_state = shared_state.clone();
    let cat_sync_cancel = cancel.clone();
    supervise("catalogue_sync", cancel.clone(), move || {
        let cat_sync_state = cat_sync_state.clone();
        let cat_sync_cancel = cat_sync_cancel.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cat_sync_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        match mm_api::catalogue::sync_local_channels(&cat_sync_state, false).await {
                            Ok(c) if c.written > 0 || c.removed > 0 => info!(
                                eligible = c.eligible, written = c.written, removed = c.removed,
                                "catalogue: channels synced"
                            ),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "catalogue: channel sync failed"),
                        }
                        match mm_api::catalogue::sync_categories(&cat_sync_state, false).await {
                            Ok(c) if c.written > 0 || c.removed > 0 => info!(
                                eligible = c.eligible, written = c.written, removed = c.removed,
                                "catalogue: categories synced"
                            ),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "catalogue: category sync failed"),
                        }
                        mm_core::metrics_global::heartbeat("catalogue_sync");
                    }
                }
            }
        }
    });

    // Catalogue reconcile: once per start, in the background. Fills the search
    // catalogue with everything eligible that predates the writers and repairs
    // stale rows. Best-effort: never delays or fails startup.
    let reconcile_state = shared_state.clone();
    tokio::spawn(async move {
        match mm_api::catalogue::reconcile(
            &reconcile_state,
            mm_api::catalogue::ReconcileScope::All,
            false,
        )
        .await
        {
            Ok(report) => info!(?report, "catalogue: startup reconcile done"),
            Err(e) => tracing::warn!(error = %e, "catalogue: startup reconcile failed"),
        }
    });

    // Dynamic TURN row reaper: every 60s, delete expired `turn_users` rows.
    // The end-of-call hook is the fast path; this is the backstop for crashed
    // hosts, non-stream calls, and missed revokes. Unconditional: a cheap
    // single DELETE that no-ops when the feature is off (empty table).
    let turn_reap_state = shared_state.clone();
    let turn_reap_cancel = cancel.clone();
    supervise("turn_reaper", cancel.clone(), move || {
        let turn_reap_state = turn_reap_state.clone();
        let turn_reap_cancel = turn_reap_cancel.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = turn_reap_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        match mm_db::turn_db::reap_expired_turn_users(&turn_reap_state.db_pool).await {
                            Ok(n) if n > 0 => info!(removed = n, "turn reaper: expired TURN rows"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "turn reaper failed, retrying next tick"),
                        }
                        mm_core::metrics_global::heartbeat("turn_reaper");
                    }
                }
            }
        }
    });

    // Share-link sweep: every 60s, delete expired `mm_share_grants` rows
    // (V058; liveness is also enforced at read time) except those of a running
    // broadcast, which are still needed (`reap_expired_grants` says for what),
    // and flip expired pending `mm_paywall_claims` to `expired` (V059;
    // succeeded claims never lapse). Unconditional: two cheap statements
    // that no-op while the tables are empty.
    let share_sweep_state = shared_state.clone();
    let share_sweep_cancel = cancel.clone();
    supervise("share_sweep", cancel.clone(), move || {
        let share_sweep_state = share_sweep_state.clone();
        let share_sweep_cancel = share_sweep_cancel.clone();
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = share_sweep_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        match mm_db::share_grants_db::reap_expired_grants(&share_sweep_state.db_pool).await {
                            Ok(n) if n > 0 => info!(removed = n, "share sweep: expired share grants"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "share sweep: grant reap failed, retrying next tick"),
                        }
                        match mm_db::paywall_db::expire_pending_claims(&share_sweep_state.db_pool).await {
                            Ok(n) if n > 0 => info!(expired = n, "share sweep: expired paywall claims"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "share sweep: claim expiry failed, retrying next tick"),
                        }
                        mm_core::metrics_global::heartbeat("share_sweep");
                    }
                }
            }
        }
    });

    // Stream liveness sweep: every 60s, auto-end streams that are not live (no
    // active mm-switch WebRTC publisher and no LiveKit participants) for longer
    // than `streaming.auto_end_grace_secs` (default 600s), and streams that
    // started more than `streaming.max_broadcast_secs` ago (default 12h), live
    // or not. Both go through the host-end path (`end_and_finalise_stream`):
    // recordings finalised, switch source removed, terminal marker written.
    // The generous grace window protects the host resume flow
    // (POST /streams/{id}/resume): a briefly-disconnected host must never
    // have their broadcast killed mid-reconnect. Spawned unconditionally:
    // `run_stream_sweep` reads both settings from the live config every tick,
    // so a change (including toggling either to/from 0, which turns that rule
    // off) applies without a restart.
    // The same tick lets recordings go on that lost their recorder, for example
    // in a restart of mm-switch (`mm_api::recording_restart`).
    info!(
        "Stream liveness sweep: tick 60s, grace from streaming.auto_end_grace_secs (currently {}s; 0 = off), cap from streaming.max_broadcast_secs (currently {}s; 0 = no limit)",
        config.streaming.auto_end_grace_secs,
        config.streaming.max_broadcast_secs
    );
    {
        let sweep_state = shared_state.clone();
        let sweep_cancel = cancel.clone();
        supervise("stream_sweep", cancel.clone(), move || {
            let sweep_state = sweep_state.clone();
            let sweep_cancel = sweep_cancel.clone();
            async move {
            let mut sweeper = mm_api::stream_lifecycle::StreamSweeper::new();
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = sweep_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let report =
                            mm_api::stream_lifecycle::run_stream_sweep(&sweep_state, &mut sweeper)
                                .await;
                        if !report.ended.is_empty() {
                            info!(
                                ended = report.ended.len(),
                                over_max_duration = report.over_max_duration.len(),
                                ended_paused = report.ended_paused.len(),
                                checked = report.checked,
                                marker_failures = report.marker_failures,
                                "stream sweep: auto-ended streams"
                            );
                        }
                        mm_core::metrics_global::heartbeat("stream_sweep");
                    }
                }
            }
        }
        });
    }

    // Pause watcher: every 5 s read mm-switch's source list; a listed programme source that
    // is inactive marks its stream paused (`publisher_gone`), a marked stream whose source is
    // listed active again is cleared. An unreadable list changes nothing.
    {
        let pause_state = shared_state.clone();
        let pause_cancel = cancel.clone();
        supervise("stream_pause_watch", cancel.clone(), move || {
            let pause_state = pause_state.clone();
            let pause_cancel = pause_cancel.clone();
            async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(
                    mm_api::stream_pause::PAUSE_WATCH_INTERVAL_SECS,
                ));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = pause_cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            let report = mm_api::stream_pause::run_pause_watch(&pause_state).await;
                            if !report.marked.is_empty() || !report.cleared.is_empty() {
                                info!(
                                    marked = report.marked.len(),
                                    cleared = report.cleared.len(),
                                    "stream pause watch: pause marks changed"
                                );
                            }
                            mm_core::metrics_global::heartbeat("stream_pause_watch");
                        }
                    }
                }
            }
        });
    }

    // Ad conversion health (internal spec 2026-10-11): queue depth, stuck jobs, failures and the
    // worker's heartbeat, read from the database every 30 s — mm-media-worker has no port.
    //
    // See `ad_conversion_health_loop` for when it beats.
    if let Some(engine) = shared_state.ad_engine.clone() {
        let pool = engine.creative_service().pool().clone();
        let health_cancel = cancel.clone();
        supervise("ad_conversion_health", cancel.clone(), move || {
            ad_conversion_health_loop(pool.clone(), health_cancel.clone())
        });
    }

    // Broadcast servers collector: every 10 s, observe mm-switch, LiveKit and the active
    // streams and cache one snapshot for GET /_mm/admin/v1/broadcast-servers, so a page
    // load never probes a server. Reads the config each tick (Live settings apply).
    {
        let bs_state = shared_state.clone();
        let bs_cancel = cancel.clone();
        supervise("broadcast_servers", cancel.clone(), move || {
            let bs_state = bs_state.clone();
            let bs_cancel = bs_cancel.clone();
            async move {
                let mut trackers = mm_api::broadcast_servers::Trackers::default();
                let mut ticker = tokio::time::interval(Duration::from_secs(
                    mm_api::broadcast_servers::COLLECT_INTERVAL_SECS,
                ));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = bs_cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            // Race the probes against shutdown: a hung switch or SFU call
                            // must not hold the process open until its own timeout.
                            tokio::select! {
                                _ = bs_cancel.cancelled() => break,
                                _ = mm_api::broadcast_servers::collect_tick(&bs_state, &mut trackers) => {}
                            }
                            mm_core::metrics_global::heartbeat("broadcast_servers");
                        }
                    }
                }
            }
        });
    }

    // Settings revision poll (spec §5.7): picks up Live changes saved on other
    // instances and restarts this one when "Apply & restart" asks for it.
    let poll_settings = settings.clone();
    let poll_cancel = cancel.clone();
    supervise("settings_poll", cancel.clone(), move || {
        let poll_settings = poll_settings.clone();
        let poll_cancel = poll_cancel.clone();
        async move {
            let mut ticker = tokio::time::interval(poll_settings.poll_interval());
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = poll_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        if let Err(e) = poll_settings.poll_once().await {
                            tracing::warn!(error = %e, "settings: revision poll failed");
                        }
                        mm_core::metrics_global::heartbeat("settings_poll");
                    }
                }
            }
        }
    });

    // Egress metering, and — only if an operator switched it on — billing.
    //
    // Two conditions, both hard: a switch to poll, and Postgres to write to. Usage
    // events, baselines and wallets are all Postgres-only; on SQLite there is
    // nothing to meter into, and starting a loop that fails every 60s would be a
    // log full of noise standing in for a feature that is not available.
    let meter_secs = config.fleet.meter_interval_secs;
    // Read back from AppState: both were moved into it above.
    match (
        meter_secs > 0,
        shared_state.switch_pool.as_ref(),
        shared_state.payments_pool(),
    ) {
        (true, Some(pool), Some(pg)) => {
            let billing = config.fleet.billing_enabled;
            let batch = config.fleet.rating_batch;
            if billing {
                info!(
                    "Egress meter ENABLED (tick {meter_secs}s) and BILLING IS ON — wallets will be charged, batch {batch}"
                );
            } else {
                info!(
                    "Egress meter enabled (tick {meter_secs}s); billing is OFF, so usage is recorded and will be written off, not charged, when billing is enabled (MM_BILLING_ENABLED=true)"
                );
            }
            let meter_pool = pool.clone();
            let meter_db = mm_db::metering_db::PgMeteringDb::new(pg.clone());
            let meter_wallet = mm_db::wallet_db::PgWalletDb::new(pg.clone());
            let meter_cancel = cancel.clone();
            supervise("egress_meter", cancel.clone(), move || {
                let switch_pool = meter_pool.clone();
                let meter_db = meter_db.clone();
                let meter_wallet = meter_wallet.clone();
                let meter_cancel = meter_cancel.clone();
                async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(meter_secs));
                    // Delay, not Burst: a tick missed because the previous sweep ran
                    // long must not be made up by firing several immediately. Each
                    // sweep reads every node's counters and writes usage, and a burst
                    // of them would pile transactions on top of the slow thing that
                    // caused the delay.
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // The backlog at the last "billing is off" warning, so it fires
                    // on doubling rather than every tick (see backlog_warning_due).
                    // Local to the loop body: a supervised restart says it once
                    // more, which is right — a restart is worth re-stating it.
                    let mut last_warned: Option<i64> = None;
                    loop {
                        tokio::select! {
                            _ = meter_cancel.cancelled() => break,
                            _ = ticker.tick() => {
                                // Rebuilt every tick, not captured once: nodes are
                                // provisioned and reaped while this loop runs, and a
                                // stale list would keep polling a destroyed node
                                // (counted as unreachable) and never poll a new one
                                // (its egress unbilled).
                                let nodes = metered_nodes(&switch_pool).await;
                                let tick = mm_fleet::meter_loop::meter_tick(
                                    &meter_db,
                                    &meter_wallet,
                                    &nodes,
                                    billing,
                                    batch,
                                    chrono::Utc::now(),
                                )
                                .await;
                                mm_fleet::meter_loop::publish(&tick, billing);
                                last_warned =
                                    mm_fleet::meter_loop::log_tick(&tick, billing, last_warned);
                                // Unconditional, like every other supervised loop:
                                // "the loop is alive" is a different condition from
                                // "the sweep succeeded", and the sweep has its own
                                // signals.
                                mm_core::metrics_global::heartbeat("egress_meter");
                            }
                        }
                    }
                }
            });
        }
        (false, _, _) => info!("Egress and GPU-minute meter disabled (fleet.meter_interval_secs = 0)"),
        (true, None, _) => {
            info!("Egress and GPU-minute meter disabled: no switch configured, so there is nothing to poll")
        }
        (true, Some(_), None) => tracing::warn!(
            "Egress and GPU-minute meter disabled: it needs Postgres (usage events, baselines and \
             wallets are Postgres-only) and this instance has none. Egress and \
             GPU-minutes are NOT being metered."
        ),
    }

    // The low-balance ladder (design §17.4, media path module 2). Evaluates every live
    // stream against its host's prepaid account under the credit rules: warns the
    // streamer once per threshold, stops provisioning below zero, and stops relay
    // delivery for a stream at the end of its allowance once that was announced and the
    // notice lead time has passed. A live stream is never ended and a recording never
    // stopped for balance reasons. The credit settings are read live every tick;
    // billing, the mode, the interval and the batch as read at start.
    let ladder_secs = config.fleet.ladder_interval_secs;
    match (ladder_secs > 0, shared_state.payments_pool()) {
        (true, Some(pg)) => {
            let mode = config.fleet.ladder_mode;
            let billing_enabled = config.fleet.billing_enabled;
            match mode {
                mm_fleet::ladder_loop::LadderMode::Observe => info!(
                    "Low-balance ladder: OBSERVE (tick {ladder_secs}s) — accounts are charged \
                     if billing is on, and the ladder's decisions are recorded, but nobody is \
                     notified, refused or moved. A stream is never ended for balance reasons."
                ),
                mm_fleet::ladder_loop::LadderMode::Degrade => tracing::warn!(
                    "Low-balance ladder: DEGRADE (tick {ladder_secs}s) — the credit rules are \
                     in force: streamers are notified, new streams are refused below zero, and \
                     relay delivery stops for a stream at the end of its allowance once that \
                     was announced. A stream is never ended for balance reasons."
                ),
                mm_fleet::ladder_loop::LadderMode::Full => tracing::warn!(
                    "Low-balance ladder: FULL (tick {ladder_secs}s) — the same as degrade: the \
                     credit rules are in force: streamers are notified, new streams are refused \
                     below zero, and relay delivery stops for a stream at the end of its \
                     allowance once that was announced. A stream is never ended for balance \
                     reasons."
                ),
            }

            let ladder_db = mm_db::ladder_db::PgLadderDb::new(pg.clone());
            let ladder_notices = pg.clone();
            let ladder_credits: Arc<dyn mm_fleet::credit_source::CreditSource> =
                Arc::new(mm_fleet::credit_source::PgCreditSource::new(
                    pg.clone(),
                    config.fleet.wallet_currency.clone(),
                ));
            let ladder_notifier: Arc<dyn mm_fleet::credit_notices::CreditNotifier> =
                Arc::new(mm_api::account_notices::BotNotifier::new(
                    pg.clone(),
                    shared_state.hs_client.clone(),
                ));
            let ladder_actuator: Arc<dyn mm_fleet::ladder_loop::LadderActuator> = Arc::new(
                mm_api::ladder_actuator::StateLadderActuator::new(shared_state.clone()),
            );
            let ladder_batch = config.fleet.ladder_batch;
            let ladder_live = shared_state.config_handle.clone();
            let ladder_cancel = cancel.clone();
            supervise("demotion_ladder", cancel.clone(), move || {
                let ladder_db = ladder_db.clone();
                let ladder_notices = ladder_notices.clone();
                let ladder_credits = ladder_credits.clone();
                let ladder_notifier = ladder_notifier.clone();
                let ladder_actuator = ladder_actuator.clone();
                let ladder_live = ladder_live.clone();
                let ladder_cancel = ladder_cancel.clone();
                async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(ladder_secs));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            _ = ladder_cancel.cancelled() => break,
                            _ = ticker.tick() => {
                                let ctx = mm_fleet::ladder_loop::LadderContext {
                                    db: &ladder_db,
                                    notices: &ladder_notices,
                                    credits: ladder_credits.as_ref(),
                                    actuator: ladder_actuator.as_ref(),
                                    notifier: ladder_notifier.as_ref(),
                                };
                                // Built every tick so the credit settings are the live ones.
                                let rules = mm_fleet::ladder_loop::LadderRules {
                                    billing_enabled,
                                    mode,
                                    settings: ladder_live.load().fleet.credit_settings(),
                                    policy: mm_core::fleet::ladder::LadderPolicy::default(),
                                    page_size: ladder_batch,
                                };
                                match mm_fleet::ladder_loop::ladder_tick(
                                    &ctx,
                                    &rules,
                                    chrono::Utc::now(),
                                )
                                .await
                                {
                                    Ok(report) => {
                                        mm_fleet::ladder_loop::log_tick(&report, mode);
                                    }
                                    Err(e) => tracing::error!("demotion ladder: {e}"),
                                }
                                mm_fleet::ladder_loop::publish(&ladder_db).await;
                                mm_core::metrics_global::heartbeat("demotion_ladder");
                            }
                        }
                    }
                }
            });
        }
        (false, _) => info!("Demotion ladder disabled (fleet.ladder_interval_secs = 0)"),
        (true, None) => tracing::warn!(
            "Low-balance ladder disabled: it needs Postgres (accounts, notices and ladder \
             state are Postgres-only). Streamers are NOT warned about their balance and \
             no restriction is applied."
        ),
    }

    // Fleet health (spec D-C8): the runner's heartbeat age, rented machines, overruns and
    // providers needing a human, read from the database every 15 s, so the alerts that must
    // fire while the runner is down have their inputs. The pool is the one every instance has.
    //
    // See `fleet_health_loop` for when it beats.
    {
        let health_db = shared_state.db_pool.clone();
        let health_cancel = cancel.clone();
        supervise("fleet_health", cancel.clone(), move || {
            fleet_health_loop(health_db.clone(), health_cancel.clone())
        });
    }

    // GPU rental planning (spec §6.4). The census, the wallet and the opt-in live here, so the
    // plan is made here; every teardown it decides is only ORDERED (deferred destroy) and the
    // fleet runner, the one process holding provider tokens, completes it. Transcoders only:
    // the per-broadcast fan-out ceiling is 0, and relays are ordered by the pool tick that runs
    // after each planner tick. Under `frozen` it only releases the machines of ended broadcasts.
    // A transcoder is planned only where some provider has transcode software
    // (`PgTranscodeSupply`).
    match (
        shared_state.switch_pool.as_ref(),
        shared_state.payments_pool(),
    ) {
        (Some(switch_pool), Some(pg)) => {
            let live_config = shared_state.config_handle.clone();
            let mut policy = mm_core::fleet::planner::FleetPolicy::conservative(
                live_config.load().fleet.default_region.clone(),
                "chosen-at-rent",
            )
            .with_billing_increment(mm_core::fleet::billing::BillingIncrement::PerMinute);
            // Per-broadcast fan-out is off: relays now come from the operator-paid pool
            // (`pool_autoscale`, sized by fleet.media_path below), which replaces the
            // wallet-gated per-broadcast ceiling fleet.max_fanout_nodes_per_broadcast.
            // Transcoders are unaffected.
            policy.max_fanout_nodes_per_broadcast = 0;
            let planner = Arc::new(
                mm_fleet::runner::FleetRunner::new(
                    mm_fleet::desired::DesiredStore::new(pg.clone()),
                    Box::new(mm_api::fleet_census::SwitchCensus::new(
                        switch_pool.clone(),
                        pg.clone(),
                    )),
                    Box::new(mm_fleet::wallet_billing::WalletBillingSource::new(
                        pg.clone(),
                        config.fleet.wallet_currency.clone(),
                    )),
                    Box::new(mm_fleet::runner::PgTranscodeOptIns::new(pg.clone())),
                    policy,
                )
                .with_deferred_destroy()
                .with_transcode_supply(Box::new(
                    mm_fleet::placement_db::PgTranscodeSupply::new(pg.clone(), live_config.clone()),
                ))
                .with_funding_signals(Box::new(mm_fleet::runner::PgFundingSignals::new(
                    pg.clone(),
                ))),
            );
            info!(
                region = %live_config.load().fleet.default_region,
                "Fleet planner running (tick 10 s: transcoders, and the relay pool sized in the same loop; teardowns are completed by mm-fleet-runner)"
            );
            let planner_cancel = cancel.clone();
            let pool_db = pg.clone();
            supervise("fleet_planner", cancel.clone(), move || {
                let (planner, token, live, pool_db) = (
                    planner.clone(),
                    planner_cancel.clone(),
                    live_config.clone(),
                    pool_db.clone(),
                );
                async move {
                    // Beats on entry, so the series exists before the first tick: a planner
                    // that fails every tick then goes stale (`MMBackgroundTaskStalled`), where
                    // one that never beat would have no series to go stale.
                    mm_core::metrics_global::heartbeat("fleet_planner");
                    // Whether the warning that no relay could serve viewers was given since
                    // it last became true: once, not on every tick.
                    let mut no_relay_capacity_warned = false;
                    let mut ticker = tokio::time::interval(Duration::from_secs(10));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            _ = token.cancelled() => break,
                            _ = ticker.tick() => {
                                // One snapshot per tick: the region follows its live setting,
                                // and the mode is mm-core's own.
                                let cfg = live.load();
                                planner.set_region(&cfg.fleet.default_region);
                                // The census the planner read, for the pool below. None when
                                // it was not read (`off`, a census or planner failure).
                                let mut census: Option<Vec<mm_fleet::runner::LiveBroadcast>> = None;
                                match planner
                                    .tick(&mm_fleet::provider::NoProvider, cfg.fleet.mode, chrono::Utc::now())
                                    .await
                                {
                                    Ok(mut r) => {
                                        census = r.live.take();
                                        if !r.planned.is_empty()
                                            || !r.torn_down.is_empty()
                                            || !r.not_promoted.is_empty()
                                            || !r.skipped.is_empty()
                                        {
                                            info!(
                                                mode = r.mode,
                                                planned = r.planned.len(),
                                                torn_down = r.torn_down.len(),
                                                not_promoted = r.not_promoted.len(),
                                                skipped = r.skipped.len(),
                                                "fleet planner tick"
                                            )
                                        }
                                        // Only a tick that ran beats: a failing planner orders
                                        // no teardown, and must not look alive.
                                        mm_core::metrics_global::heartbeat("fleet_planner");
                                    }
                                    Err(e) => tracing::error!("fleet planner: {e}"),
                                }
                                // The relay pool, from the same snapshot. It runs whatever the
                                // planner did: its first step keeps relays with viewers alive.
                                // With no census it sizes from no demand, which orders nothing
                                // and retires nothing a previous tick wanted (those were just
                                // extended a full lease window ahead); only growth waits.
                                // Only streams whose stored state uses relays count, whatever
                                // fleet.media_path says now (a stream keeps the state it started
                                // in); with the states unreadable it sizes from no demand, the
                                // same way.
                                let stream_viewers = match census {
                                    Some(live) => {
                                        use mm_fleet::pool_autoscale::{live_media_paths, relay_stream_viewers};
                                        match live_media_paths(&pool_db).await {
                                            Ok(stored) => relay_stream_viewers(&live, &stored),
                                            Err(e) => {
                                                tracing::error!(
                                                    "relay pool: reading the streams' media paths failed: {e}"
                                                );
                                                Vec::new()
                                            }
                                        }
                                    }
                                    None => Vec::new(),
                                };
                                // Sized with the capacity the relays are stamped with when
                                // rented. With none (no enabled provider whose relays can
                                // serve viewers) nothing is ordered; extension and
                                // retirement go on.
                                let capacity_per_node =
                                    match mm_fleet::placement_db::relay_capacity(&pool_db).await {
                                        Ok(Some(capacity)) => {
                                            no_relay_capacity_warned = false;
                                            Some(capacity)
                                        }
                                        Ok(None) => {
                                            if !no_relay_capacity_warned {
                                                no_relay_capacity_warned = true;
                                                tracing::warn!(
                                                    "relay pool: no enabled provider's relays can serve \
                                                     viewers (Hetzner today), so no relay is ordered"
                                                );
                                            }
                                            None
                                        }
                                        Err(e) => {
                                            tracing::error!(
                                                "relay pool: reading the relay providers failed: {e}"
                                            );
                                            None
                                        }
                                    };
                                let pool_inputs = mm_fleet::pool_autoscale::PoolInputs {
                                    mode: cfg.fleet.mode,
                                    threshold: cfg.fleet.relay_viewer_threshold,
                                    ceiling: cfg.fleet.max_relay_nodes,
                                    capacity_per_node,
                                    region: cfg.fleet.default_region.clone(),
                                    stream_viewers,
                                };
                                match mm_fleet::pool_autoscale::tick(&pool_db, &pool_inputs, chrono::Utc::now())
                                    .await
                                {
                                    Ok(p) => {
                                        if !p.created.is_empty() || !p.retired.is_empty() {
                                            info!(
                                                wanted = p.wanted,
                                                created = p.created.len(),
                                                extended = p.extended.len(),
                                                retired = p.retired.len(),
                                                "relay pool tick"
                                            )
                                        }
                                    }
                                    Err(e) => tracing::error!("relay pool: {e}"),
                                }
                            }
                        }
                    }
                }
            });
        }
        _ => info!("Fleet planner off: it needs a switch and Postgres"),
    }

    // Pool-sync loop (relay fleet, WS-A Task 3): keeps `SwitchPool` in step with
    // `mm_fleet_nodes` as the runner provisions and tears down relays, and keeps the
    // relay tree: a stream not in state `core` that nears its viewer threshold is
    // seeded on the relays, each fed by the closest relay already carrying it (R2).
    // It also gives back the seats of viewers who are gone and disconnects those who may not
    // watch any more, which every server with a switch needs: unlike the fleet planner above it
    // runs with payments off too, where it finds no relays.
    match shared_state.switch_pool.as_ref() {
        Some(switch_pool) => {
            let pool_sync_pool = switch_pool.clone();
            let pool_sync_db = shared_state.db_pool.clone();
            let pool_sync_secret = config
                .advertising
                .switch_auth_secret_opt()
                .map(|s| s.to_string());
            // Live settings (fleet.mode, fleet.relay_viewer_threshold) are read from the
            // handle on every tick.
            let pool_sync_ctx = mm_api::pool_sync::PoolSyncContext::new(
                shared_state.config_handle.clone(),
                pool_sync_secret,
                config
                    .server
                    .public_url
                    .as_deref()
                    .map(|public| format!("{public}/_mm/switch")),
            )
            .with_viewer_access(mm_api::viewer_access::ViewerAccess::new(shared_state.clone()))
            .with_tvs(mm_api::tv::keep::TvKeeper::new(shared_state.clone()));
            let pool_sync_cancel = cancel.clone();
            supervise("pool_sync", cancel.clone(), move || {
                mm_api::pool_sync::run_pool_sync(
                    pool_sync_pool.clone(),
                    pool_sync_db.clone(),
                    pool_sync_ctx.clone(),
                    Duration::from_secs(10),
                    pool_sync_cancel.clone(),
                )
            });
            info!(
                "Pool sync running (tick 10 s): mm_fleet_nodes -> SwitchPool, relay tree, viewer seats and access"
            );
        }
        None => info!("Pool sync off: it needs a switch"),
    }

    // Wait for shutdown signal.
    //
    // SIGTERM matters more than SIGINT here: `docker stop` (and every orchestrator)
    // sends SIGTERM, and Rust's default action for it is to terminate the process
    // immediately. Handling only ctrl_c() meant the drain below NEVER ran in the
    // deployment that actually matters — in-flight requests were cut mid-flight on
    // every deploy.
    tokio::select! {
        _ = cancel.cancelled() => {
            info!("Shutdown signal received");
        }
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT (Ctrl+C) received, initiating graceful shutdown");
            cancel.cancel();
        }
        _ = terminate_signal() => {
            info!("SIGTERM received, initiating graceful shutdown");
            cancel.cancel();
        }
    }

    // Drain period.
    let drain = config.server.drain_seconds;
    info!("Draining for up to {drain}s...");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(drain), async {
        let _ = client_handle.await;
        let _ = admin_handle.await;
        let _ = metrics_handle.await;
    })
    .await;

    info!("Shutdown complete");
    Ok(())
}

/// Resolve when the process receives SIGTERM.
///
/// `docker stop`, Kubernetes, and systemd all use SIGTERM; Rust's default action
/// for it is immediate termination. Without this the graceful-drain path below is
/// dead code in production — it only ever ran for an interactive Ctrl+C.
///
/// On non-Unix targets this never resolves, which correctly leaves ctrl_c() as the
/// only shutdown trigger.
async fn terminate_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to install SIGTERM handler; \
                                            graceful shutdown on SIGTERM is unavailable");
                std::future::pending::<()>().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        std::future::pending::<()>().await;
    }
}

/// Every switch the meter should poll: the origin, plus each fleet node.
///
/// The origin is included deliberately. It is `owned` rather than `rented` and costs
/// nothing per hour, but its **egress** is billed like anyone else's, and in `frozen`
/// mode — the default — it is the only node serving viewers. Metering only the rented
/// fleet would meter nothing at all on every installation that has not opted in.
async fn metered_nodes(
    pool: &Arc<mm_api::switch_pool::SwitchPool>,
) -> Vec<mm_fleet::metering::MeteredNode> {
    let mut nodes = vec![mm_fleet::metering::MeteredNode {
        mm_node_id: mm_fleet::metering::ORIGIN_NODE_ID.to_string(),
        client: pool.origin(),
    }];
    for node in pool.nodes().await {
        if let Some(client) = pool.client_for_node(Some(&node.id)).await {
            nodes.push(mm_fleet::metering::MeteredNode {
                mm_node_id: node.id.to_string(),
                client,
            });
        }
    }
    nodes
}

/// With payments off nothing is sold, but what was sold before still runs at Stripe, and has to
/// be stopped there when an account is closed (`mm_api::closed_accounts`).
fn stripe_client_while_off(config: &mm_core::config::MonetizationConfig) -> Option<stripe::Client> {
    (!config.stripe_secret_key.is_empty())
        .then(|| stripe::Client::from_url(config.stripe_api_base.as_str(), &config.stripe_secret_key))
}

/// Run a background loop under supervision.
///
/// The three long-lived loops (SFU health, moderation sync, stream sweeper) were
/// bare `tokio::spawn`s whose JoinHandles were dropped. A panic inside one killed
/// that task permanently and SILENTLY: no log, no metric, and the server carried on
/// looking healthy while — say — streams stopped being swept. This wrapper catches
/// the panic, logs it loudly, and restarts the loop with a bounded backoff.
///
/// It exits cleanly (without restarting) when the cancellation token fires, so it
/// does not fight the shutdown path.
fn supervise<F, Fut>(
    name: &'static str,
    cancel: tokio_util::sync::CancellationToken,
    mut make_fut: F,
) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut backoff = std::time::Duration::from_secs(1);
        const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

        loop {
            if cancel.is_cancelled() {
                tracing::info!(task = name, "supervised task stopping (shutdown)");
                return;
            }

            // Run the loop as its own task and await the JoinHandle: a panic
            // surfaces as JoinError::is_panic(). This is the idiomatic tokio way to
            // observe a panic and needs no catch_unwind (and no extra dependency).
            match tokio::spawn(make_fut()).await {
                Ok(()) => {
                    if cancel.is_cancelled() {
                        tracing::info!(task = name, "supervised task finished (shutdown)");
                        return;
                    }
                    mm_core::metrics_global::BACKGROUND_TASK_RESTARTS
                        .with_label_values(&[name, "returned"])
                        .inc();
                    tracing::warn!(
                        task = name,
                        "supervised task returned unexpectedly; restarting"
                    );
                }
                Err(e) if e.is_panic() => {
                    mm_core::metrics_global::BACKGROUND_TASK_RESTARTS
                        .with_label_values(&[name, "panic"])
                        .inc();
                    tracing::error!(
                        task = name,
                        backoff_secs = backoff.as_secs(),
                        "supervised task PANICKED; restarting after backoff"
                    );
                }
                Err(e) => {
                    // Cancelled (runtime shutting down) — nothing to restart into.
                    tracing::info!(task = name, error = %e, "supervised task cancelled");
                    return;
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = cancel.cancelled() => {
                    tracing::info!(task = name, "supervised task stopping during backoff");
                    return;
                }
            }
            backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
        }
    })
}

/// A pass of a [`paced`] loop that takes longer than this counts as stuck.
const LONGEST_PASS: Duration = Duration::from_secs(30 * 60);

/// A loop for [`supervise`] whose passes come less often, or take longer, than
/// `MMBackgroundTaskStalled` allows (5 minutes without a beat): it also beats every minute while
/// it waits for the next one, and during a pass up to [`LONGEST_PASS`].
/// `cancel` ends it between two passes; one that is under way is not cut off.
async fn paced<P, Fut>(
    name: &'static str,
    mut due: tokio::time::Interval,
    cancel: tokio_util::sync::CancellationToken,
    mut pass: P,
) where
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut beat = tokio::time::interval(Duration::from_secs(60));
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = beat.tick() => {}
            _ = due.tick() => {
                let mut under_way = std::pin::pin!(pass());
                let stuck = tokio::time::Instant::now() + LONGEST_PASS;
                loop {
                    tokio::select! {
                        _ = &mut under_way => break,
                        _ = beat.tick(), if tokio::time::Instant::now() < stuck => {
                            mm_core::metrics_global::heartbeat(name);
                        }
                    }
                }
            }
        }
        mm_core::metrics_global::heartbeat(name);
    }
}

/// Samples the fleet's health from the database every 15 s and publishes it (see
/// `mm_fleet::health`). Beats `fleet_health` in two places, and both matter:
///
/// * once, on entry, so the series exists before the first sample: `MMBackgroundTaskStalled`
///   compares `time()` with the beat, and a loop that never beats leaves nothing to compare, so
///   a database that cannot be read from the start would raise no alert at all;
/// * after every sample that succeeded. If the database cannot be read the gauges stand still at
///   their last values, and the beat going stale is what lets that alert say so.
async fn fleet_health_loop(db: sqlx::PgPool, token: CancellationToken) {
    mm_core::metrics_global::heartbeat("fleet_health");
    let mut ticker = tokio::time::interval(Duration::from_secs(15));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = ticker.tick() => {
                // Raced against shutdown, like the other pollers: a database that does not
                // answer must not hold the process open.
                let sampled = tokio::select! {
                    _ = token.cancelled() => break,
                    s = mm_fleet::health::sample(&db) => s,
                };
                match sampled {
                    Ok(h) => {
                        mm_fleet::health::publish(&h);
                        mm_core::metrics_global::heartbeat("fleet_health");
                    }
                    Err(e) => tracing::warn!(error = %e, "fleet health sample failed"),
                }
            }
        }
    }
}

/// Reads the ad conversion queue's health from the database every 30 s and publishes it as
/// gauges (see `mm_api::ads_media::publish_health`). Beats `ad_conversion_health` in two places,
/// and both matter, as in [`fleet_health_loop`]:
///
/// * once, on entry, so the series exists before the first read: `MMBackgroundTaskStalled`
///   compares `time()` with the beat, and a loop that never beats leaves nothing to compare, so
///   a query that fails from the start would raise no alert at all;
/// * after every read that succeeded, and only then. If the query keeps failing the gauges stand
///   still at their last values, and the beat going stale is what lets that alert say so.
///
/// The read is raced against shutdown, so a database that does not answer cannot hold the
/// process open.
async fn ad_conversion_health_loop(pool: sqlx::PgPool, token: CancellationToken) {
    mm_core::metrics_global::heartbeat("ad_conversion_health");
    let mut ticker = tokio::time::interval(Duration::from_secs(30));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = ticker.tick() => {
                let read = tokio::select! {
                    _ = token.cancelled() => break,
                    r = mm_ads::conversion_db::health(&pool) => r,
                };
                match read {
                    Ok(h) => {
                        mm_api::ads_media::publish_health(&h);
                        mm_core::metrics_global::heartbeat("ad_conversion_health");
                    }
                    Err(e) => tracing::warn!(error = %e, "ad conversion health read failed"),
                }
            }
        }
    }
}

#[cfg(test)]
mod ad_conversion_health_tests {
    use super::*;

    /// The three tests below read and write the one `ad_conversion_health` heartbeat series, and
    /// `cargo test` runs them in parallel threads of one process.
    static BEAT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn beat() -> i64 {
        mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["ad_conversion_health"])
            .get()
    }

    /// The loop must beat before it has read anything, and leave promptly when told to stop. The
    /// pool never connects and the token is already cancelled, so no read can succeed: only the
    /// beat on entry can put the series there. The series is cleared first, so a beat left by
    /// anything else cannot satisfy the assertion.
    #[tokio::test]
    async fn the_ad_conversion_health_loop_beats_before_its_first_read_and_stops_on_cancel() {
        let _guard = BEAT.lock().await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody:none@127.0.0.1:1/none")
            .expect("a lazy pool is built without connecting");
        let token = CancellationToken::new();
        token.cancel();
        mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["ad_conversion_health"])
            .set(0);

        tokio::time::timeout(Duration::from_secs(5), ad_conversion_health_loop(pool, token))
            .await
            .expect("the loop must stop on cancel");

        // Any time after 2020: a wall-clock beat, not the 0 of a series nothing has set.
        assert!(beat() > 1_577_836_800, "ad_conversion_health has not beaten: {}", beat());
    }

    /// A read that is under way when the process shuts down must not hold it open. The listener
    /// completes the TCP handshake (the kernel does that from its backlog) and never answers, so
    /// the read hangs in the Postgres startup until the pool's 30 s acquire timeout; the loop has
    /// to leave on the token instead, well inside the 5 s allowed here.
    #[tokio::test]
    async fn a_read_in_flight_is_dropped_when_the_token_is_cancelled() {
        let _guard = BEAT.lock().await;
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let port = silent.local_addr().expect("local addr").port();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(30))
            .connect_lazy(&format!("postgres://nobody:none@127.0.0.1:{port}/none"))
            .expect("a lazy pool is built without connecting");
        let token = CancellationToken::new();
        let stop = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });

        tokio::time::timeout(Duration::from_secs(5), ad_conversion_health_loop(pool, token))
            .await
            .expect("a read in flight must not hold the loop past the cancel");
        drop(silent);
    }

    /// A read that fails must not beat: a beat that advanced anyway would hide a query that never
    /// succeeds from `MMBackgroundTaskStalled`. The read hangs for the pool's 1 s acquire timeout
    /// and then fails. The beat is cleared while it is still in flight, so only a beat made by
    /// the failing arm could put it back.
    #[tokio::test]
    async fn a_failed_read_does_not_beat() {
        let _guard = BEAT.lock().await;
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let port = silent.local_addr().expect("local addr").port();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy(&format!("postgres://nobody:none@127.0.0.1:{port}/none"))
            .expect("a lazy pool is built without connecting");
        let token = CancellationToken::new();
        // Cleared first, so that what the wait below sees is this run's entry beat.
        mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["ad_conversion_health"])
            .set(0);
        let running = tokio::spawn(ad_conversion_health_loop(pool, token.clone()));

        // The entry beat lands first; the read is then in flight for a second.
        let mut waited = 0;
        while beat() == 0 {
            assert!(waited < 100, "the entry beat never came");
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += 1;
        }
        mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["ad_conversion_health"])
            .set(0);

        // Past the acquire timeout: the read has failed and the loop has logged it.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(beat(), 0, "a failed read must not advance the heartbeat");

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("the loop must stop on cancel")
            .expect("the loop must not panic");
        drop(silent);
    }
}

#[cfg(test)]
mod fleet_health_tests {
    use super::*;

    /// The loop must beat before it has sampled anything. The pool never connects and the token
    /// is already cancelled, so no sample can succeed: only the beat on entry can put the
    /// series there.
    #[tokio::test]
    async fn the_fleet_health_loop_beats_before_its_first_sample() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody:none@127.0.0.1:1/none")
            .expect("a lazy pool is built without connecting");
        let token = CancellationToken::new();
        token.cancel();

        fleet_health_loop(pool, token).await;

        let beat = mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["fleet_health"])
            .get();
        // Any time after 2020: a wall-clock beat, not the 0 of a series nothing has set.
        assert!(beat > 1_577_836_800, "fleet_health has not beaten: {beat}");
    }
}

#[cfg(test)]
mod supervision_tests {
    use super::{paced, supervise};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    fn beat(task: &str) -> i64 {
        mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT.with_label_values(&[task]).get()
    }

    /// The alert for a stalled loop looks at the beat only, so a loop with a pass a day has to
    /// beat in between.
    #[tokio::test(start_paused = true)]
    async fn a_slow_loop_beats_while_it_waits() {
        let passes = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let p = passes.clone();
        let day = Duration::from_secs(24 * 3600);
        let due = tokio::time::interval_at(tokio::time::Instant::now() + day, day);
        let running = tokio::spawn(paced("slow", due, cancel.clone(), move || {
            p.fetch_add(1, Ordering::SeqCst);
            std::future::ready(())
        }));

        for _ in 0..3 {
            mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT.with_label_values(&["slow"]).set(0);
            tokio::time::sleep(Duration::from_secs(61)).await;
            assert!(beat("slow") > 0, "a beat every minute");
        }
        assert_eq!(passes.load(Ordering::SeqCst), 0, "not due yet");
        tokio::time::sleep(day * 2).await;
        assert_eq!(passes.load(Ordering::SeqCst), 2);

        cancel.cancel();
        running.await.expect("ends with the server");
    }

    /// A pass that asks Stripe or other servers about many things, one after the other, takes
    /// longer than the alert allows. One that never ends must still raise it.
    #[tokio::test(start_paused = true)]
    async fn a_long_pass_beats_for_half_an_hour() {
        let cancel = CancellationToken::new();
        let due = tokio::time::interval(Duration::from_secs(24 * 3600));
        let running = tokio::spawn(paced("long", due, cancel.clone(), std::future::pending::<()>));
        let beats_within_two_minutes = async || {
            mm_core::metrics_global::BACKGROUND_TASK_HEARTBEAT.with_label_values(&["long"]).set(0);
            tokio::time::sleep(Duration::from_secs(120)).await;
            beat("long") > 0
        };
        for minute in (0..28).step_by(2) {
            assert!(beats_within_two_minutes().await, "after {minute} minutes");
        }
        tokio::time::sleep(Duration::from_secs(4 * 60)).await;
        assert!(!beats_within_two_minutes().await, "a pass that hangs");
        running.abort();
    }

    /// The sweep of lapsed cancellations first changes rows and then tells the rest of the
    /// server about them.
    #[tokio::test(start_paused = true)]
    async fn a_pass_that_is_under_way_is_finished() {
        let finished = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let f = finished.clone();
        let due = tokio::time::interval(Duration::from_secs(300));
        let running = tokio::spawn(paced("under_way", due, cancel.clone(), move || {
            let f = f.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                f.fetch_add(1, Ordering::SeqCst);
            }
        }));
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
        running.await.expect("ends with the server");
        assert_eq!(finished.load(Ordering::SeqCst), 1);
    }

    /// A panicking loop must be restarted, not silently lost.
    ///
    /// Before this, the three background loops were bare `tokio::spawn`s whose
    /// JoinHandles were dropped: a panic killed the loop permanently with no log
    /// and no metric, while the server kept reporting healthy.
    #[tokio::test(start_paused = true)]
    async fn panicking_task_is_restarted() {
        let runs = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();

        let r = runs.clone();
        let handle = supervise("panicky", cancel.clone(), move || {
            let r = r.clone();
            async move {
                let n = r.fetch_add(1, Ordering::SeqCst);
                if n < 3 {
                    panic!("boom #{n}");
                }
                // 4th run: survive until cancelled.
                std::future::pending::<()>().await;
            }
        });

        // start_paused auto-advances time, so the 1s/2s/4s backoffs cost no wall time.
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            while runs.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
                tokio::time::advance(std::time::Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("supervisor should have restarted the panicking task");

        assert!(
            runs.load(Ordering::SeqCst) >= 4,
            "expected the task to be restarted after each panic"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    }

    /// Cancellation must stop the supervisor rather than restart-looping forever.
    #[tokio::test(start_paused = true)]
    async fn cancellation_stops_the_supervisor() {
        let cancel = CancellationToken::new();
        let handle = supervise("stopper", cancel.clone(), || async {
            std::future::pending::<()>().await;
        });

        cancel.cancel();

        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), handle).await;
        assert!(
            joined.is_ok(),
            "supervisor should exit promptly once cancelled"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a client nothing sold earlier could be stopped at Stripe; without a key there is
    /// nobody to ask.
    #[test]
    fn stripe_stays_in_reach_while_payments_are_off_if_there_is_a_key() {
        let mut config = mm_core::config::MonetizationConfig::default();
        config.stripe_secret_key = String::new();
        assert!(stripe_client_while_off(&config).is_none());
        config.stripe_secret_key = "sk_test_x".into();
        assert!(stripe_client_while_off(&config).is_some());
    }

    /// THE MOST LIKELY SILENT FAILURE OF THE WHOLE METER. `frozen` is the default
    /// fleet mode, and in `frozen` there are no fleet nodes — every viewer is served
    /// by the origin. A node list built from `pool.nodes()` alone is empty on every
    /// default install, so the meter would run its timer, poll nothing, write nothing,
    /// and report no error at all.
    #[tokio::test]
    async fn the_origin_is_metered_even_with_no_fleet_nodes() {
        let pool = Arc::new(mm_api::switch_pool::SwitchPool::new(Arc::new(
            mm_core::switch_client::SwitchClient::new("http://switch.invalid"),
        )));
        assert_eq!(pool.node_count().await, 0, "no fleet nodes, as in `frozen`");

        let nodes = metered_nodes(&pool).await;

        assert_eq!(nodes.len(), 1, "the origin must still be polled");
        assert_eq!(
            nodes[0].mm_node_id,
            mm_fleet::metering::ORIGIN_NODE_ID,
            "and under the stable origin id — a changed id resets the baseline, which \
             silently discards one interval of the busiest node's egress"
        );
    }

    /// Fleet nodes are metered under their own ids, not folded into the origin's:
    /// `mm_egress_baseline` is keyed by node, and two nodes sharing a key would
    /// subtract one's counter from the other's.
    #[tokio::test]
    async fn fleet_nodes_are_metered_under_their_own_ids() {
        let pool = Arc::new(mm_api::switch_pool::SwitchPool::new(Arc::new(
            mm_core::switch_client::SwitchClient::new("http://origin.invalid"),
        )));
        let node = mm_core::fleet::FleetNode {
            id: mm_core::fleet::NodeId::new("fanout-1"),
            flavor: mm_core::fleet::NodeFlavor::Fanout,
            ownership: mm_core::fleet::Ownership::Rented,
            state: mm_core::fleet::NodeState::Healthy,
            viewer_capacity: 100,
            viewers_current: 0,
            funding: mm_core::fleet::funding::Funding::Wallet,
        };
        pool.upsert(
            &node,
            Arc::new(mm_core::switch_client::SwitchClient::new(
                "http://fanout-1.invalid",
            )),
        )
        .await;

        let ids: Vec<String> = metered_nodes(&pool)
            .await
            .into_iter()
            .map(|n| n.mm_node_id)
            .collect();
        assert_eq!(ids, vec![mm_fleet::metering::ORIGIN_NODE_ID.to_string(), "fanout-1".to_string()]);
    }
}
