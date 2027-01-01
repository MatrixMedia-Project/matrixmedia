mod access;
pub mod account_notices;
pub mod ad_affinity;
pub mod admin;
pub mod admin_accounts;
pub mod admin_settings;
pub mod admin_broadcast_servers;
pub mod admin_fleet_leases;
pub mod admin_fleet_providers;
pub mod broadcast_servers;
pub mod ads;
pub mod ads_media;
pub mod analytics;
pub mod announcements;
pub mod appservice;
pub mod auth_signup;
pub mod client;
pub mod closed_accounts;
pub mod client_ip;
pub mod creator;
pub mod credit_gate;
pub mod discovery;
pub mod error;
pub mod event_namespaces;
pub mod catalogue;
pub mod directory_announce;
pub mod federation_catalog;
pub mod feed;
pub mod follow_rooms;
pub mod fleet_boot_report;
pub mod fleet_census;
pub mod honeypot;
pub mod internal;
pub mod recording_files;
pub mod recording_links;
mod ingest_recording;
mod recording_format;
mod recording_restart;
mod recording_start;
pub mod reserved_names;
pub mod legal;
mod late_announcement;
mod lightning_rate;
pub mod return_pages;
pub mod room_marker;
pub mod rooms;
pub mod settings_checks;
pub mod settings_service;
mod google_play;
mod guards;
pub mod membership;
pub mod metrics;
pub mod middleware;
pub mod moderation;
pub mod readyz;
pub mod monetization;
pub mod overlay;
pub mod badges;
mod tier_requests;
mod web_page;
mod creator_page;
pub mod password_sign_in;
pub mod support;
pub mod badge_image;
pub mod badge_media;
pub mod subs_reconcile;
pub mod caption_tracker;
pub mod mail;
pub mod mp4_tracker;
pub mod openapi;
pub mod pool_sync;
pub mod rate_limit;
pub mod reports;
pub mod seats;
pub mod signup_terms;
pub mod state;
pub mod ladder_actuator;
pub mod matrix_writes;
pub mod stream_lifecycle;
pub mod stream_pause;
pub mod stripe_accounts;
pub mod switch_pool;
pub mod switch_proxy;
pub mod tv;
pub mod viewer_access;
pub mod channels;
mod takedown;
mod tip_rail;
pub mod wellknown;
pub mod widget;

use axum::Router;
use tower_http::services::ServeDir;

use state::SharedState;

/// Build the client/widget API router (`/_mm/client/v1/` + `/_mm/widget/v1/`).
///
/// All routes receive the shared application state via `axum::extract::State`.
///
/// Monetization routes are always mounted; the handlers check
/// `config.monetization.enabled` and return 501 when the feature is off,
/// which is clearer than a generic 404 for a known API surface.
pub fn client_router(state: SharedState) -> Router {
    Router::new()
        .nest("/_mm/client/v1", client::routes(state.clone()))
        .nest("/_mm/widget/v1", widget::routes(state.clone()))
        // The S1 viewer proxy (FR-346). Deliberately NOT under /_mm/switch: that
        // prefix is routed straight to mm-switch at the edge, and colliding with it
        // would make the proxy reachable only by accident of rule ordering.
        // Clients never hardcode this — they concatenate onto the `switch_url` the
        // join response gives them.
        .nest("/_mm/fleet/v1", switch_proxy::routes(state.clone()))
        .nest("/_mm/appservice", appservice::routes(state.clone()))
        // Matrix AS spec mandates Synapse pushes to `{url}/_matrix/app/v1/transactions/{id}`.
        // We mount the same routes at the spec path so the operator can leave
        // `url: http://mm-core:6167` in the AS registration. The original
        // `/_mm/appservice` mount stays for backward compatibility.
        .nest("/_matrix/app/v1", appservice::routes(state.clone()))
        // Matrix's own calls to report a channel or a person, which the proxy hands over.
        .nest("/_matrix/client/v3", reports::matrix_routes(state.clone()))
        // Monetization: authenticated endpoints under /_mm/client/v1/,
        // unauthenticated webhook under /_mm/webhooks/.
        // Handlers guard on monetization.enabled (returns 501 when off).
        .nest("/_mm/client/v1", monetization::routes(state.clone()))
        .nest("/_mm/webhooks", monetization::webhook_routes(state.clone()))
        // Sandbox settle: test-only, authenticated (row owner or Synapse
        // admin), mock-tagged rows only. Mounted under /_mm/client/v1
        // because that is the only client prefix the edge forwards;
        // separation from real payment paths comes from auth + the
        // mock-only guards in the handler, not from the URL prefix.
        .nest("/_mm/client/v1", monetization::mock_routes(state.clone()))
        // A test machine's GPU check (spec §6.3). Public by necessity: the machine is at a
        // cloud provider. One-time token, 4 KiB body, rate-limited (fleet_boot_report).
        .nest(
            "/_mm/webhooks",
            fleet_boot_report::routes(state.db_pool.clone()),
        )
        // Unauthenticated pages Stripe sends the browser back to (Checkout,
        // Connect onboarding).
        .merge(return_pages::router(state.config_handle.clone()))
        // Operator's terms links; public.
        .nest("/_mm/client/v1", legal::routes(state.config_handle.clone()))
        // Phase 7c: Discovery & Recommendations
        .nest("/_mm/client/v1", discovery::routes(state.clone()))
        // Phase 9: Advertising
        .nest("/_mm/client/v1", ads::routes(state.clone()))
        // Creator-owned ad media: upload and conversion status.
        .nest(
            "/_mm/client/v1",
            ads_media::creator_routes(ads_media::pool_of(&state), state.config_handle.clone()),
        )
        // Phase 12: Creator self-service
        .nest("/_mm/client/v1", creator::routes(state.clone()))
        // Phase 12: Creator analytics (per-room earnings/streams/donors)
        .nest("/_mm/client/v1", analytics::routes(state.clone()))
        // Phase 12: Room-level controls (stream perms + enable-mm)
        .nest("/_mm/client/v1", rooms::routes(state.clone()))
        // Phase 13: Account signup (unauthenticated registration endpoints)
        .nest("/mm/v1", auth_signup::routes(state.clone()))
        .nest("/mm/v1", signup_terms::routes(state.config_handle.clone()))
        // Phase 14: Server announcements (unauthenticated public GET)
        .nest("/mm/v1", announcements::routes(state.clone()))
        // Phase 15: Newsfeed (authenticated; dark-launch gated)
        .nest("/_mm/client/v1", feed::routes(state.clone()))
        // Twitch P0 #5: OBS overlay tokens + token-authed SSE stream.
        .nest("/_mm/client/v1", overlay::routes(state.clone()))
        // Twitch P0 #6: chat badges (derived) + tier-badge opt-out.
        .nest("/_mm/client/v1", badges::routes(state.clone()))
        // The web page a person names for themselves, on whatever site it is.
        .nest("/_mm/client/v1", web_page::routes(state.clone()))
        // The page of a creator that anybody can open, signing in there, and supporting them.
        .nest("/_mm/client/v1", creator_page::routes(state.clone()))
        .nest("/_mm/client/v1", password_sign_in::routes(state.clone()))
        .nest("/_mm/client/v1", support::routes(state.clone()))
        .nest("/_mm/client/v1", tier_requests::routes(state.clone()))
        // A broadcast on a person's TV.
        .nest("/_mm/client/v1", tv::routes(state.clone()))
        // Tier badge images: the creator's upload, and the public GET the apps load (they
        // accept a badge image only from this server's host, so it lives under the client
        // prefix every edge already routes to mm-core).
        .nest(
            "/_mm/client/v1",
            badge_media::routes(badge_media::BadgeMedia::from_state(&state)),
        )
        // Federated catalogue sync (F3; allow-list gated inside)
        .nest("/_mm/federation/v1", federation_catalog::routes(state.clone()))
        // E3: content moderation — reporter endpoint (authenticated client)
        .nest("/_mm/client/v1", moderation::client_routes(state.clone()))
        // Alertmanager and LiveKit webhook receivers. Not routed by the deploy
        // templates' proxy; each handler authenticates every request itself (see
        // `internal`).
        .nest(
            "/_mm/internal",
            internal::routes(state.config_handle.clone())
                .merge(internal::ingest_routes(state.clone())),
        )
        // Admin routes also accessible on client port (for dev test client)
        .nest("/_mm/admin/v1", admin::routes(state.clone()))
        // Ad media: upload intake, conversion status/retry, re-render (the worker does the encoding).
        .nest(
            "/_mm/admin/v1",
            ads_media::admin_routes(ads_media::pool_of(&state), state.config_handle.clone()),
        )
        // E3: content moderation — operator queue/actions/audit (admin-gated)
        .nest("/_mm/admin/v1", moderation::admin_routes(state))
}

/// Build the admin API router (`/_mm/admin/v1/`).
///
/// All routes receive the shared application state via `axum::extract::State`.
pub fn admin_router(state: SharedState) -> Router {
    Router::new()
        .nest("/_mm/admin/v1", admin::routes(state.clone()))
        .nest(
            "/_mm/admin/v1",
            ads_media::admin_routes(ads_media::pool_of(&state), state.config_handle.clone()),
        )
        .nest("/_mm/admin/v1", moderation::admin_routes(state.clone()))
        // Dashboard-managed configuration (admin port only)
        .nest("/_mm/admin/v1", admin_settings::routes(state.settings.clone()))
        // Broadcast servers snapshot (admin port only)
        .nest("/_mm/admin/v1", admin_broadcast_servers::routes(state.broadcast_servers.clone()))
        // GPU provider profiles, sealed credentials, bench and requests (admin port only).
        // `db_pool`, not `payments_pool`: the fleet does not depend on monetization.
        .nest(
            "/_mm/admin/v1",
            admin_fleet_providers::routes(state.db_pool.clone(), state.config_handle.clone()),
        )
        // Manual relay leases (admin port only), same pool as the providers routes above.
        .nest(
            "/_mm/admin/v1",
            admin_fleet_leases::routes(state.db_pool.clone()),
        )
        // Streamers' prepaid accounts (admin port only), same pool as the fleet routes above.
        .nest(
            "/_mm/admin/v1",
            admin_accounts::routes(
                state.db_pool.clone(),
                state.config_handle.clone(),
                Some(state.hs_client.clone()),
            ),
        )
}

/// Build a router that serves static widget files from `widget_dir`.
///
/// The files are served at `/_mm/widget/` with `index.html` appended
/// automatically for directory requests.
/// Every route the client port serves, as mm-server mounts it (before the
/// shared middleware): the client API, the operator manifest
/// (`.well-known`), the readiness probe and, when `widget_dir` is set, the
/// built widget files.
pub fn client_port_router(state: SharedState, widget_dir: Option<&str>) -> Router {
    let mut app = client_router(state.clone())
        .merge(wellknown::routes(state.clone()))
        // Unauthenticated K8s readiness probe (DB-backed). Liveness should
        // use a static route instead — see readyz.
        .merge(readyz::routes(state));
    // Optionally serve the built widget static files at /_mm/widget/.
    if let Some(dir) = widget_dir.filter(|d| !d.is_empty()) {
        app = app.merge(widget_static_router(dir));
    }
    app
}

pub fn widget_static_router(widget_dir: &str) -> Router {
    Router::new().nest_service(
        "/_mm/widget",
        ServeDir::new(widget_dir).append_index_html_on_directories(true),
    )
}

/// Build the Prometheus metrics router.
///
/// Exposes a single `GET /metrics` endpoint that returns the text-format
/// metric families from the application's Prometheus registry.
pub fn metrics_router(state: SharedState) -> Router {
    Router::new()
        .route("/metrics", axum::routing::get(metrics::metrics_handler))
        .with_state(state)
}
