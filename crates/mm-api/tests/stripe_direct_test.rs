//! Stripe direct charges: charge mode, per-account rows, tier prices.
//!
//! Signed webhooks and API calls against a real AppState + Postgres and a
//! stub Stripe API; skipped without `MM_DATABASE_URL` like the other DB tests.
//! The harness (`start`, `fixture`, `cleanup`, `send_event`) is shared by the
//! tests below; each test uses fresh ids and removes only its own rows.
#![allow(dead_code)]

#[path = "support/stub_stripe_api.rs"]
mod stub_stripe_api;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use hmac::{Hmac, Mac};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::account_notices::SubscriberNotifier;
use mm_api::middleware::{AuthConfig, tier_gate};
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_api::stripe_accounts;
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::metrics::Metrics;
use mm_core::permissions::TierPermissions;
use mm_db::PgDatabase;
use mm_db::test_support::require_or_try_pool;
use mm_fleet::credit_notices::{CreditNotifier, RecordingNotifier};
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_payment::provider::ChargeMode;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;
use stub_stripe_api::StubStripeApi;

const CONNECT_WEBHOOK_SECRET: &str = "whsec_connect_0123456789abcdef0123456789abcdef";
const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const WEBHOOK_SECRET: &str = "whsec_test_0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

/// Every test in this binary holds this for its whole body. The migration
/// runner re-applies DDL, and DDL racing queries on the same tables in one
/// binary is the known 40P01 deadlock; serialising the file rules it out.
fn file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn ensure_migrations(pool: &PgPool) {
    static APPLIED: OnceLock<Mutex<bool>> = OnceLock::new();
    let mut applied = APPLIED.get_or_init(|| Mutex::new(false)).lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool).await.expect("migrations");
        *applied = true;
    }
}

struct Server {
    base: String,
    state: SharedState,
    pool: PgPool,
}

/// A real AppState with monetization on. With `stripe`, its Stripe client
/// talks to that stub; without, the state has no Stripe client.
async fn start(stripe: Option<&StubStripeApi>) -> Option<Server> {
    start_with(stripe, None).await
}

/// `start`, with `notifier` as the state's subscriber notifier.
async fn start_with(
    stripe: Option<&StubStripeApi>,
    notifier: Option<SubscriberNotifier>,
) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    ensure_migrations(&pool).await;
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let mut config = Config::default();
    config.matrix.homeserver_url = DEAD.into();
    config.sfu.livekit_url = Some(DEAD.into());
    // The settings service imports its base config into the shared database and overlays
    // whatever rows are already there, so the first test binary to boot decides every
    // later one's config. Boot it with the plain config the other AppState tests use (so
    // nothing monetized is imported for them), and give the state its own handle, so a
    // stored `monetization.enabled = false` cannot switch these routes off.
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");
    config.monetization.enabled = true;
    config.monetization.subscriptions_enabled = true;
    config.monetization.donations_enabled = true;
    config.monetization.webhook_signing_secret = WEBHOOK_SECRET.into();
    config.monetization.connect_webhook_signing_secret = CONNECT_WEBHOOK_SECRET.into();
    config.server.public_url = Some("https://mm.example".into());

    let hs_client = HomeserverClient::new(DEAD.into(), String::new(), "@bot:example.org".into());
    let db_pool = db.pool().clone();
    let state: SharedState = Arc::new(AppState {
        sfu: Box::new(CircuitBreakerAdapter::new(LiveKitAdapter::new(
            DEAD.into(),
            "key".into(),
            "secret".into(),
            None,
        ))),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(db),
        token_cache: TokenCache::default(),
        config_handle: ConfigHandle::new(config),
        settings,
        metrics: Metrics::new(),
        started_at: std::time::Instant::now(),
        payments_on: true,
        stripe_client: stripe.map(|s| stripe::Client::from_url(s.base().as_str(), "sk_test_stub")),
        // With a stub, a real StripeProvider points at it (as startup builds it from
        // `stripe_api_base`), so onboarding and checkout reach the stub.
        payment_registry: stripe.map(|s| {
            let mut registry = mm_payment::PaymentProviderRegistry::new();
            registry.register(Arc::new(mm_payment::stripe::StripeProvider::with_api_base(
                s.base().as_str(),
                "sk_test_stub",
                WEBHOOK_SECRET,
            )));
            Arc::new(registry)
        }),
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new(),
        lightning_rate: mm_payment::rate::LightningRate::without_page(),
        entitlement_service: None,
        redis: None,
        ad_engine: None,
        switch_pool: None,
        broadcast_servers: Arc::new(mm_api::broadcast_servers::SnapshotCell::new()),
        ad_switches: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        signup_limiter: mm_api::rate_limit::LiveQuotaLimiter::new(5),
        signup_avail_limiter: mm_api::rate_limit::SignupRateLimiter::new(60),
        synapse_admin: Arc::new(mm_core::synapse_admin::SynapseAdminClient::new(
            DEAD,
            String::new(),
        )),
        db_pool,
        announcement_cache: Arc::new(moka::future::Cache::builder().max_capacity(1).build()),
        feed_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(60),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        stream_edit_limiter: mm_api::rate_limit::SignupRateLimiter::per_minute(
            mm_api::rate_limit::STREAM_EDITS_PER_MINUTE,
        ),
        // Built as startup.rs builds it: the 60 s TTL is what makes a stale entry visible.
        permissions_cache: Arc::new(tier_gate::new_permissions_cache()),
        trending_engine: None,
        subscriber_notifier: notifier,
        media_storage: std::sync::Arc::new(mm_core::media::LocalStorage::new(
            std::env::temp_dir().join("mm-test-media"),
        )),
    });

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: String::new(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = mm_api::client_router(state.clone()).layer(axum::Extension(auth));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(Server {
        base: format!("http://{addr}"),
        state,
        pool,
    })
}

/// Fresh ids per test, so tests sharing the database never see each other's rows.
struct Fixture {
    creator: String,
    subscriber: String,
    room: String,
}

fn fixture(tag: &str) -> Fixture {
    let n = Uuid::new_v4().simple().to_string();
    Fixture {
        creator: format!("@sd_creator_{tag}_{n}:s"),
        subscriber: format!("@sd_viewer_{tag}_{n}:s"),
        room: format!("!sd_{tag}_{n}:s"),
    }
}

/// Drops the fixture's creator profile, subscriptions, donations and tiers
/// (a tier's `mm_tier_prices` rows go with it), and the `mm_webhook_log` rows
/// of `events`.
async fn cleanup(pool: &PgPool, f: &Fixture, events: &[&str]) {
    for sql in [
        "DELETE FROM mm_subscriptions WHERE creator_user_id = $1",
        "DELETE FROM mm_donations WHERE recipient_user_id = $1",
        "DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1",
        "DELETE FROM mm_creator_profiles WHERE user_id = $1",
    ] {
        sqlx::query(sql)
            .bind(&f.creator)
            .execute(pool)
            .await
            .expect("cleanup fixture rows");
    }
    sqlx::query("DELETE FROM mm_webhook_log WHERE stripe_event_id = ANY($1)")
        .bind(events)
        .execute(pool)
        .await
        .expect("cleanup webhook log");
}

/// A creator profile for the fixture. `account` is the current account and
/// `mode` its stored mode (`None` = NULL, as before direct charges);
/// `pending` the account being connected in its place.
async fn creator_profile(
    pool: &PgPool,
    f: &Fixture,
    account: Option<&str>,
    mode: Option<&str>,
    pending: Option<(&str, &str)>,
) {
    sqlx::query(
        "INSERT INTO mm_creator_profiles
            (user_id, display_name, stripe_account_id, stripe_connect_mode,
             stripe_account_pending_id, stripe_pending_mode, onboarding_complete)
         VALUES ($1, 'Creator', $2, $3, $4, $5, $2 IS NOT NULL)",
    )
    .bind(&f.creator)
    .bind(account)
    .bind(mode)
    .bind(pending.map(|p| p.0))
    .bind(pending.map(|p| p.1))
    .execute(pool)
    .await
    .expect("create creator profile");
}

/// A paid tier in the fixture's room, with `price` as its legacy
/// `stripe_price_id` when given.
async fn tier_with_price(pool: &PgPool, f: &Fixture, price: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active, stripe_price_id)
         VALUES ($1, $2, 1, 'Supporter', 500, 'usd', '[]'::jsonb, $3, true, $4)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.room)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .bind(price)
    .fetch_one(pool)
    .await
    .expect("create tier")
}

/// POST a Stripe event with id `event_id` to the platform webhook, signed the
/// way Stripe signs it, and return the status it answered.
async fn send_event(s: &Server, event_id: &str, event_type: &str, object: Value) -> StatusCode {
    post_event(
        s,
        "/stripe",
        WEBHOOK_SECRET,
        None,
        event_id,
        event_type,
        object,
    )
    .await
}

/// POST a connected account's event (top-level `account`) to the Connect
/// webhook, signed with the Connect secret.
async fn send_connect_event(
    s: &Server,
    account: &str,
    event_id: &str,
    event_type: &str,
    object: Value,
) -> StatusCode {
    post_event(
        s,
        "/stripe/connect",
        CONNECT_WEBHOOK_SECRET,
        Some(account),
        event_id,
        event_type,
        object,
    )
    .await
}

/// POST an event to `/_mm/webhooks{path}`, signed with `secret`, carrying
/// `account` as the event's connected account when given.
async fn post_event(
    s: &Server,
    path: &str,
    secret: &str,
    account: Option<&str>,
    event_id: &str,
    event_type: &str,
    object: Value,
) -> StatusCode {
    let now = chrono::Utc::now().timestamp();
    let mut event = json!({
        "id": event_id,
        "object": "event",
        "api_version": "2024-11-20.acacia",
        "created": now,
        "data": { "object": object },
        "livemode": false,
        "pending_webhooks": 0,
        "request": { "id": null, "idempotency_key": null },
        "type": event_type,
    });
    if let Some(account) = account {
        event["account"] = json!(account);
    }
    let payload = event.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{now}.{payload}").as_bytes());
    let signature = format!("t={now},v1={}", hex::encode(mac.finalize().into_bytes()));

    reqwest::Client::new()
        .post(format!("{}/_mm/webhooks{path}", s.base))
        .header("Content-Type", "application/json")
        .header("Stripe-Signature", signature)
        .body(payload)
        .send()
        .await
        .expect("webhook request")
        .status()
}

/// A Stripe-shaped id unique to this run: `<prefix>_<uuid>`.
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

#[tokio::test]
async fn migration_backfills_destination_and_tier_prices() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("mig");
    let account = new_id("acct_t1");
    let price = new_id("price_t1");
    creator_profile(&s.pool, &f, Some(&account), None, None).await;
    let tier = tier_with_price(&s.pool, &f, Some(&price)).await;

    // The runner applies a migration once and `start` already ran it, so run the
    // file again over the rows a pre-direct database holds. It must be re-runnable.
    let sql = include_str!("../../mm-db/migrations/V081__stripe_direct_charges.sql");
    for _ in 0..2 {
        sqlx::raw_sql(sql)
            .execute(&s.pool)
            .await
            .expect("V081 re-runs cleanly");
    }

    let mode: Option<String> = sqlx::query_scalar(
        "SELECT stripe_connect_mode FROM mm_creator_profiles WHERE user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(&s.pool)
    .await
    .expect("mode");
    assert_eq!(mode.as_deref(), Some("destination"));
    let prices: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT stripe_account_id, stripe_price_id FROM mm_tier_prices WHERE tier_id = $1",
    )
    .bind(tier)
    .fetch_all(&s.pool)
    .await
    .expect("tier prices");
    assert_eq!(prices, vec![(None, price)]);
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn creator_by_account_finds_pending_account() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("pend");
    let old = new_id("acct_old");
    let new = new_id("acct_new");
    creator_profile(
        &s.pool,
        &f,
        Some(&old),
        Some("direct"),
        Some((&new, "direct")),
    )
    .await;

    let by_new = stripe_accounts::creator_by_account(&s.pool, &new)
        .await
        .expect("query")
        .expect("pending account is found");
    assert_eq!(by_new.user_id, f.creator);
    assert_eq!(by_new.pending_account_id.as_deref(), Some(new.as_str()));
    assert_eq!(by_new.pending_mode, Some(ChargeMode::Direct));
    assert_eq!(by_new.account_id.as_deref(), Some(old.as_str()));

    let by_old = stripe_accounts::creator_by_account(&s.pool, &old)
        .await
        .unwrap()
        .expect("current account is found");
    assert_eq!(by_old.user_id, f.creator);
    assert!(
        stripe_accounts::creator_by_account(&s.pool, "acct_nobody_here")
            .await
            .unwrap()
            .is_none()
    );

    let acct = stripe_accounts::creator_payment_account(&s.pool, &f.creator)
        .await
        .unwrap()
        .expect("profile");
    assert_eq!(acct.mode, ChargeMode::Direct);
    assert!(!acct.deauthorized);
    cleanup(&s.pool, &f, &[]).await;
}

/// A NULL stored mode on a connected account reads as Destination.
#[tokio::test]
async fn null_mode_with_an_account_reads_as_destination() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("nullmode");
    creator_profile(&s.pool, &f, Some(&new_id("acct_legacy")), None, None).await;
    let acct = stripe_accounts::creator_payment_account(&s.pool, &f.creator)
        .await
        .unwrap()
        .expect("profile");
    assert_eq!(acct.mode, ChargeMode::Destination);
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn stripe_client_for_and_server_charge_mode() {
    let _file = file_lock().lock().await;
    let none = start(None).await;
    let Some(s) = none else {
        return;
    };
    assert!(stripe_accounts::stripe_client_for(&s.state, None).is_none());
    assert!(stripe_accounts::stripe_client_for(&s.state, Some("acct_x")).is_none());
    assert_eq!(
        stripe_accounts::server_charge_mode(&s.state),
        ChargeMode::Direct
    );

    let stub = StubStripeApi::start().await;
    let s = start(Some(&stub)).await.expect("db available");
    assert!(stripe_accounts::stripe_client_for(&s.state, None).is_some());
    assert!(stripe_accounts::stripe_client_for(&s.state, Some("acct_x")).is_some());
}

// ---------------------------------------------------------------------------
// Onboarding by mode, re-onboard, staged reconnect
// ---------------------------------------------------------------------------

fn token(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

/// Set `monetization.stripe_connect_mode` the way the live setting lands: in the
/// config `server_charge_mode` reads.
fn set_connect_mode(s: &Server, mode: &str) {
    let mut cfg = (*s.state.config()).clone();
    cfg.monetization.stripe_connect_mode = mode.into();
    s.state.config_handle.store(cfg);
}

/// POST /creator/onboard as the fixture's creator.
async fn onboard(s: &Server, f: &Fixture, body: Value) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/creator/onboard", s.base))
        .bearer_auth(token(&f.creator))
        .json(&body)
        .send()
        .await
        .expect("onboard request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

fn account_posts(stub: &StubStripeApi) -> Vec<String> {
    stub.requests()
        .into_iter()
        .filter(|(m, p, _)| m == "POST" && p == "/v1/accounts")
        .map(|(_, _, form)| form)
        .collect()
}

fn form_has(form: &str, key: &str, value: &str) -> bool {
    url::form_urlencoded::parse(form.as_bytes()).any(|(k, v)| k == key && v == value)
}

async fn profile_cols(
    pool: &PgPool,
    f: &Fixture,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    bool,
) {
    sqlx::query_as(
        "SELECT stripe_account_id, stripe_connect_mode, stripe_account_pending_id,
                stripe_pending_mode, onboarding_complete, stripe_deauthorized_at IS NOT NULL
           FROM mm_creator_profiles WHERE user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(pool)
    .await
    .expect("profile columns")
}

fn url_of(body: &Value) -> String {
    body["onboarding_url"]
        .as_str()
        .unwrap_or_else(|| panic!("onboarding_url in {body}"))
        .to_string()
}

fn account_object(id: &str, charges_enabled: bool) -> Value {
    json!({
        "id": id,
        "object": "account",
        "charges_enabled": charges_enabled,
        "details_submitted": charges_enabled,
        "payouts_enabled": charges_enabled,
        "livemode": false,
        "metadata": {},
    })
}

#[tokio::test]
async fn onboard_direct_creates_standard_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("odirect");
    set_connect_mode(&s, "direct");

    let (status, body) = onboard(&s, &f, json!({ "display_name": "Direct Creator" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let posts = account_posts(&stub);
    assert_eq!(posts.len(), 1, "one account created: {posts:?}");
    assert!(form_has(&posts[0], "type", "standard"), "{}", posts[0]);
    let (account, mode, pending, _, complete, _) = profile_cols(&s.pool, &f).await;
    let account = account.expect("account saved");
    assert!(account.starts_with("acct_stub"), "{account}");
    assert_eq!(mode.as_deref(), Some("direct"));
    assert!(pending.is_none());
    assert!(!complete);
    assert!(url_of(&body).contains(&account), "{body}");
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn onboard_destination_creates_express_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("odest");
    set_connect_mode(&s, "destination");
    assert_eq!(
        stripe_accounts::server_charge_mode(&s.state),
        ChargeMode::Destination
    );

    let (status, body) = onboard(&s, &f, json!({ "display_name": "Dest Creator" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let posts = account_posts(&stub);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(form_has(&posts[0], "type", "express"), "{}", posts[0]);
    let (account, mode, ..) = profile_cols(&s.pool, &f).await;
    assert!(account.is_some());
    assert_eq!(mode.as_deref(), Some("destination"));
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn re_onboard_reuses_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse");
    set_connect_mode(&s, "direct");

    let (_, first) = onboard(&s, &f, json!({ "display_name": "Reuse" })).await;
    let (status, second) = onboard(&s, &f, json!({ "display_name": "Reuse" })).await;
    assert_eq!(status, StatusCode::OK, "{second}");

    assert_eq!(account_posts(&stub).len(), 1, "no second account");
    let (account, ..) = profile_cols(&s.pool, &f).await;
    let account = account.unwrap();
    assert!(url_of(&first).contains(&account), "{first}");
    assert!(url_of(&second).contains(&account), "{second}");
    cleanup(&s.pool, &f, &[]).await;
}

/// An Express creator (onboarded before direct charges) with money flowing.
async fn express_creator(s: &Server, f: &Fixture, account: &str) {
    creator_profile(&s.pool, f, Some(account), Some("destination"), None).await;
}

#[tokio::test]
async fn reconnect_creates_pending_and_keeps_current() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("recon");
    set_connect_mode(&s, "direct");
    let old = new_id("acct_old");
    express_creator(&s, &f, &old).await;

    let (status, body) = onboard(
        &s,
        &f,
        json!({ "display_name": "Recon", "reconnect": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let posts = account_posts(&stub);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(form_has(&posts[0], "type", "standard"), "{}", posts[0]);
    let (account, mode, pending, pending_mode, complete, _) = profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(old.as_str()), "current unchanged");
    assert_eq!(mode.as_deref(), Some("destination"));
    let pending = pending.expect("pending account");
    assert!(pending.starts_with("acct_stub"), "{pending}");
    assert_eq!(pending_mode.as_deref(), Some("direct"));
    assert!(complete, "the old account keeps taking money");
    assert!(url_of(&body).contains(&pending), "{body}");
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn abandoned_reconnect_keeps_taking_tips() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("abandon");
    set_connect_mode(&s, "direct");
    let old = new_id("acct_old");
    express_creator(&s, &f, &old).await;
    let (_, first) = onboard(
        &s,
        &f,
        json!({ "display_name": "Abandon", "reconnect": true }),
    )
    .await;
    // No account.updated ever arrives for the new account.

    let acct = stripe_accounts::creator_payment_account(&s.pool, &f.creator)
        .await
        .unwrap()
        .expect("profile");
    assert_eq!(acct.account_id.as_deref(), Some(old.as_str()));
    assert_eq!(acct.mode, ChargeMode::Destination);
    assert!(acct.onboarding_complete);
    let pending = acct.pending_account_id.clone().expect("pending");

    // A tip still goes through on the old account.
    let host = mm_core::types::UserId(f.creator.clone());
    let room = s
        .state
        .db
        .get_or_create_room(&mm_core::types::RoomId(f.room.clone()))
        .await
        .expect("room");
    let stream = s
        .state
        .db
        .create_stream(room.id, &host, Some("Tips"), "audio", None, None, "core")
        .await
        .expect("stream");
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/donations", s.base))
        .bearer_auth(token(&f.subscriber))
        .json(&json!({
            "stream_id": stream.id,
            "amount_cents": 500,
            "payment_provider": "stripe",
        }))
        .send()
        .await
        .expect("donation request");
    let status = res.status();
    let donation: Value = res.json().await.unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{donation}");

    // A plain re-onboard hands out the pending account's link, creating nothing.
    let (status, again) = onboard(&s, &f, json!({ "display_name": "Abandon" })).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert!(url_of(&again).contains(&pending), "{again}");
    assert!(url_of(&first).contains(&pending), "{first}");
    assert_eq!(account_posts(&stub).len(), 1);
    sqlx::query("DELETE FROM mm_streams WHERE id = $1")
        .bind(&stream.id)
        .execute(&s.pool)
        .await
        .ok();
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn account_updated_promotes_pending() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("promote");
    let old = new_id("acct_old");
    let new = new_id("acct_new");
    creator_profile(
        &s.pool,
        &f,
        Some(&old),
        Some("destination"),
        Some((&new, "direct")),
    )
    .await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_deauthorized_at = now() WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .unwrap();
    let evt = new_id("evt_promote");

    // Not yet able to charge: nothing moves.
    let status = send_event(&s, &evt, "account.updated", account_object(&new, false)).await;
    assert_eq!(status, StatusCode::OK);
    let (account, _, pending, ..) = profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(old.as_str()));
    assert_eq!(pending.as_deref(), Some(new.as_str()));

    let evt2 = new_id("evt_promote2");
    let status = send_event(&s, &evt2, "account.updated", account_object(&new, true)).await;
    assert_eq!(status, StatusCode::OK);
    let (account, mode, pending, pending_mode, complete, deauthorized) =
        profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(new.as_str()));
    assert_eq!(mode.as_deref(), Some("direct"));
    assert!(pending.is_none());
    assert!(pending_mode.is_none());
    assert!(complete);
    assert!(!deauthorized);
    cleanup(&s.pool, &f, &[&evt, &evt2]).await;
}

#[tokio::test]
async fn account_updated_clears_onboarding_when_charges_disabled() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("disable");
    let account = new_id("acct_cur");
    creator_profile(&s.pool, &f, Some(&account), Some("direct"), None).await;
    let evt = new_id("evt_disable");

    let status = send_event(&s, &evt, "account.updated", account_object(&account, false)).await;
    assert_eq!(status, StatusCode::OK);
    let (current, _, _, _, complete, _) = profile_cols(&s.pool, &f).await;
    assert_eq!(current.as_deref(), Some(account.as_str()));
    assert!(!complete, "charges disabled clears onboarding_complete");

    let evt2 = new_id("evt_reenable");
    send_event(&s, &evt2, "account.updated", account_object(&account, true)).await;
    let (.., complete, _) = profile_cols(&s.pool, &f).await;
    assert!(complete, "and charges enabled sets it again");
    cleanup(&s.pool, &f, &[&evt, &evt2]).await;
}

#[tokio::test]
async fn deauthorized_creator_onboard_creates_new_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("deauth");
    set_connect_mode(&s, "direct");
    let old = new_id("acct_old");
    creator_profile(&s.pool, &f, Some(&old), Some("direct"), None).await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_deauthorized_at = now() WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .unwrap();

    let (status, body) = onboard(&s, &f, json!({ "display_name": "Deauth" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(account_posts(&stub).len(), 1);
    let (account, mode, pending, _, _, deauthorized) = profile_cols(&s.pool, &f).await;
    let account = account.unwrap();
    assert_ne!(account, old);
    assert!(account.starts_with("acct_stub"));
    assert_eq!(mode.as_deref(), Some("direct"));
    assert!(pending.is_none());
    assert!(!deauthorized, "stripe_deauthorized_at cleared");
    assert!(url_of(&body).contains(&account), "{body}");
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn deauthorized_creator_with_a_pending_account_finishes_that_one() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("deauthpend");
    set_connect_mode(&s, "direct");
    let (old, pending) = (new_id("acct_old"), new_id("acct_new"));
    creator_profile(
        &s.pool,
        &f,
        Some(&old),
        Some("destination"),
        Some((&pending, "direct")),
    )
    .await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_deauthorized_at = now() WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .unwrap();

    let (status, body) = onboard(&s, &f, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert!(account_posts(&stub).is_empty(), "no third account");
    assert!(
        url_of(&body).contains(&pending),
        "a link for the pending account: {body}"
    );
    let (account, _, still_pending, ..) = profile_cols(&s.pool, &f).await;
    assert_eq!(
        account.as_deref(),
        Some(old.as_str()),
        "promoted only once it can charge"
    );
    assert_eq!(still_pending.as_deref(), Some(pending.as_str()));
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn onboard_without_display_name_keeps_the_stored_name() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("keepname");
    set_connect_mode(&s, "direct");
    creator_profile(&s.pool, &f, Some(&new_id("acct_old")), Some("direct"), None).await;
    sqlx::query(
        "UPDATE mm_creator_profiles SET display_name = 'X', stripe_deauthorized_at = now()
          WHERE user_id = $1",
    )
    .bind(&f.creator)
    .execute(&s.pool)
    .await
    .unwrap();

    let (status, body) = onboard(&s, &f, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let name: String =
        sqlx::query_scalar("SELECT display_name FROM mm_creator_profiles WHERE user_id = $1")
            .bind(&f.creator)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(name, "X");
    cleanup(&s.pool, &f, &[]).await;
}

// ---- Checkout in direct mode ---------------------------------------------

async fn post_as(s: &Server, user: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1{path}", s.base))
        .bearer_auth(token(user))
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// An active audio stream hosted by the fixture's creator.
async fn host_stream(s: &Server, f: &Fixture) -> String {
    let host = mm_core::types::UserId(f.creator.clone());
    let room = s
        .state
        .db
        .get_or_create_room(&mm_core::types::RoomId(f.room.clone()))
        .await
        .expect("room");
    s.state
        .db
        .create_stream(room.id, &host, Some("Tips"), "audio", None, None, "core")
        .await
        .expect("stream")
        .id
        .to_string()
}

async fn drop_stream(s: &Server, id: &str) {
    sqlx::query("DELETE FROM mm_streams WHERE id::text = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .ok();
}

/// A direct creator on a fresh account id.
async fn direct_creator(s: &Server, f: &Fixture) -> String {
    let acct = new_id("acct_d");
    creator_profile(&s.pool, f, Some(&acct), Some("direct"), None).await;
    acct
}

fn session_posts(stub: &StubStripeApi) -> Vec<(Option<String>, String)> {
    let forms: Vec<String> = stub
        .requests()
        .into_iter()
        .filter(|(m, p, _)| m == "POST" && p == "/v1/checkout/sessions")
        .map(|(_, _, form)| form)
        .collect();
    let accounts: Vec<Option<String>> = stub
        .requests_with_account()
        .into_iter()
        .filter(|(m, p, _)| m == "POST" && p == "/v1/checkout/sessions")
        .map(|(_, _, a)| a)
        .collect();
    accounts.into_iter().zip(forms).collect()
}

fn price_posts(stub: &StubStripeApi) -> Vec<Option<String>> {
    stub.requests_with_account()
        .into_iter()
        .filter(|(m, p, _)| m == "POST" && p == "/v1/prices")
        .map(|(_, _, a)| a)
        .collect()
}

fn form_keys(form: &str) -> Vec<String> {
    url::form_urlencoded::parse(form.as_bytes())
        .map(|(k, _)| k.into_owned())
        .collect()
}

#[tokio::test]
async fn direct_tip_checkout_on_creator_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dtip");
    let acct = direct_creator(&s, &f).await;
    let stream = host_stream(&s, &f).await;

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/donations",
        json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "stripe" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sessions = session_posts(&stub);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].0.as_deref(), Some(acct.as_str()));
    let keys = form_keys(&sessions[0].1);
    assert!(
        !keys
            .iter()
            .any(|k| k.contains("transfer_data") || k.contains("on_behalf_of")),
        "{keys:?}"
    );
    assert!(
        !keys.iter().any(|k| k.contains("application_fee")),
        "{keys:?}"
    );
    assert!(
        !keys.iter().any(|k| k.contains("automatic_tax")),
        "{keys:?}"
    );
    // The operator's own account saw no checkout session.
    assert!(
        !stub
            .requests_with_account()
            .iter()
            .any(|(_, p, a)| p == "/v1/checkout/sessions" && a.is_none())
    );
    let row: Option<String> = sqlx::query_scalar(
        "SELECT stripe_account_id FROM mm_donations WHERE recipient_user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(&s.pool)
    .await
    .expect("donation row");
    assert_eq!(row.as_deref(), Some(acct.as_str()));
    drop_stream(&s, &stream).await;
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn destination_tip_keeps_platform_session_and_null_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dtipx");
    let acct = new_id("acct_x");
    express_creator(&s, &f, &acct).await;
    let stream = host_stream(&s, &f).await;
    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/donations",
        json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "stripe" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sessions = session_posts(&stub);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].0, None);
    assert!(form_has(
        &sessions[0].1,
        "payment_intent_data[transfer_data][destination]",
        &acct
    ));
    let row: Option<String> = sqlx::query_scalar(
        "SELECT stripe_account_id FROM mm_donations WHERE recipient_user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(&s.pool)
    .await
    .expect("donation row");
    assert_eq!(row, None);
    drop_stream(&s, &stream).await;
    cleanup(&s.pool, &f, &[]).await;
}

async fn tier_prices(pool: &PgPool, tier: Uuid) -> Vec<(Option<String>, String)> {
    sqlx::query_as(
        "SELECT stripe_account_id, stripe_price_id FROM mm_tier_prices
          WHERE tier_id = $1 ORDER BY stripe_account_id NULLS FIRST",
    )
    .bind(tier)
    .fetch_all(pool)
    .await
    .expect("tier prices")
}

#[tokio::test]
async fn direct_subscribe_creates_price_on_creator_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dsub");
    let acct = direct_creator(&s, &f).await;

    let (status, body) = post_as(
        &s,
        &f.creator,
        "/creator/tiers",
        json!({ "name": "Gold", "tier_level": 1, "price_cents": 500, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tier: Uuid = body["id"].as_str().expect("tier id").parse().unwrap();
    assert_eq!(price_posts(&stub), vec![Some(acct.clone())]);
    let prices = tier_prices(&s.pool, tier).await;
    assert_eq!(prices.len(), 1, "{prices:?}");
    assert_eq!(prices[0].0.as_deref(), Some(acct.as_str()));
    let price = prices[0].1.clone();
    assert!(price.starts_with("price_stub"), "{price}");

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": tier, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Subscribing creates no second price: the stored one is real.
    assert_eq!(price_posts(&stub).len(), 1);
    let sessions = session_posts(&stub);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].0.as_deref(), Some(acct.as_str()));
    assert!(form_has(&sessions[0].1, "line_items[0][price]", &price));
    let keys = form_keys(&sessions[0].1);
    assert!(
        !keys
            .iter()
            .any(|k| k.contains("transfer_data") || k.contains("on_behalf_of")),
        "{keys:?}"
    );
    let row: Option<String> = sqlx::query_scalar(
        "SELECT stripe_account_id FROM mm_subscriptions WHERE creator_user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(&s.pool)
    .await
    .expect("subscription row");
    assert_eq!(row.as_deref(), Some(acct.as_str()));

    // No object landed on the platform account.
    assert!(
        stub.requests_with_account()
            .iter()
            .all(|(_, _, a)| a.as_deref() == Some(acct.as_str())),
        "{:?}",
        stub.requests_with_account()
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn synthetic_price_is_replaced_before_direct_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dsyn");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_with_price(&s.pool, &f, None).await;
    let synthetic = format!("price_{}", tier.simple());
    sqlx::query(
        "INSERT INTO mm_tier_prices (tier_id, stripe_account_id, stripe_price_id)
         VALUES ($1, NULL, $2) ON CONFLICT DO NOTHING",
    )
    .bind(tier)
    .bind(&synthetic)
    .execute(&s.pool)
    .await
    .expect("synthetic row");

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": tier, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(price_posts(&stub), vec![Some(acct.clone())]);
    let sessions = session_posts(&stub);
    assert_eq!(sessions.len(), 1);
    assert!(
        !sessions[0].1.contains(&synthetic),
        "synthetic id reached Stripe: {}",
        sessions[0].1
    );
    let prices = tier_prices(&s.pool, tier).await;
    assert!(
        prices
            .iter()
            .any(|(a, p)| a.as_deref() == Some(acct.as_str()) && p.starts_with("price_stub"))
    );
    // The platform's placeholder is untouched.
    assert!(prices.iter().any(|(a, p)| a.is_none() && *p == synthetic));
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn adopted_tier_gets_price_on_first_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dado");
    let acct = direct_creator(&s, &f).await;
    let platform: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES (NULL, $3, 5, $1, 700, 'usd', '[]'::jsonb, $2, true)
         RETURNING id",
    )
    .bind(format!("sd_platform_{}", f.creator))
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .bind(&f.room)
    .fetch_one(&s.pool)
    .await
    .expect("platform tier");

    let (status, body) = post_as(
        &s,
        &f.creator,
        &format!("/creator/me/tiers/adopt/{platform}"),
        json!({ "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let adopted: Uuid = body["id"].as_str().expect("adopted id").parse().unwrap();
    assert!(price_posts(&stub).is_empty(), "adopt creates no price");

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": adopted }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(price_posts(&stub), vec![Some(acct.clone())]);
    let prices = tier_prices(&s.pool, adopted).await;
    assert_eq!(prices.len(), 1);
    assert_eq!(prices[0].0.as_deref(), Some(acct.as_str()));
    cleanup(&s.pool, &f, &[]).await;
    sqlx::query("DELETE FROM mm_subscription_tiers WHERE id = $1")
        .bind(platform)
        .execute(&s.pool)
        .await
        .ok();
}

#[tokio::test]
async fn direct_tier_create_fails_when_price_fails() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dfail");
    direct_creator(&s, &f).await;
    stub.fail_next_on("POST", 1);
    let (status, body) = post_as(
        &s,
        &f.creator,
        "/creator/tiers",
        json!({ "name": "Gold", "tier_level": 1, "price_cents": 500, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert!(
        body.to_string()
            .contains("Could not create the tier price on your Stripe account"),
        "{body}"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mm_tier_prices p
           JOIN mm_subscription_tiers t ON t.id = p.tier_id
          WHERE t.creator_user_id = $1",
    )
    .bind(&f.creator)
    .fetch_one(&s.pool)
    .await
    .expect("count");
    assert_eq!(rows, 0);
    // The refused tier is withdrawn, so the creator can retry the same level.
    let tiers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mm_subscription_tiers WHERE creator_user_id = $1")
            .bind(&f.creator)
            .fetch_one(&s.pool)
            .await
            .expect("count");
    assert_eq!(tiers, 0);
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn tax_only_for_subscriptions_when_active() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dtax");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_with_price(&s.pool, &f, None).await;
    let stream = host_stream(&s, &f).await;

    for (round, (status_s, behavior, expect_tax)) in [
        ("active", Some("exclusive"), true),
        ("pending", None, false),
        ("active", Some("inferred_by_currency"), false),
    ]
    .into_iter()
    .enumerate()
    {
        stub.set_tax_settings(Some(&acct), status_s, behavior);
        sqlx::query("DELETE FROM mm_subscriptions WHERE creator_user_id = $1")
            .bind(&f.creator)
            .execute(&s.pool)
            .await
            .unwrap();
        let (st, body) = post_as(
            &s,
            &f.subscriber,
            "/subscriptions",
            json!({ "tier_id": tier, "room_id": f.room }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let (st, body) = post_as(
            &s,
            &f.subscriber,
            "/donations",
            json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "stripe" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let sessions = session_posts(&stub);
        assert_eq!(sessions.len(), 2 * (round + 1));
        let sub_form = &sessions[2 * round].1;
        let tip_form = &sessions[2 * round + 1].1;
        assert_eq!(
            form_has(sub_form, "automatic_tax[enabled]", "true"),
            expect_tax,
            "round {round}: {sub_form}"
        );
        assert!(!tip_form.contains("automatic_tax"), "{tip_form}");
    }
    drop_stream(&s, &stream).await;
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn subscribe_answers_without_tax_when_the_tax_read_stalls() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dtaxslow");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    // The price is already there, so the tax read is the next Stripe call.
    put_tier_price(&s.pool, tier, Some(&acct), &new_id("price_real")).await;
    stub.set_tax_settings(Some(&acct), "active", Some("exclusive"));
    stub.delay_next(8_000);

    let started = std::time::Instant::now();
    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": tier, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(6),
        "subscribe waited {:?} for Stripe",
        started.elapsed()
    );
    let sessions = session_posts(&stub);
    assert_eq!(sessions.len(), 1);
    assert!(
        !sessions[0].1.contains("automatic_tax"),
        "{}",
        sessions[0].1
    );
    cleanup(&s.pool, &f, &[]).await;
}

// ---------------------------------------------------------------------------
// Subscription lifecycle on the row's own account
// ---------------------------------------------------------------------------

/// A tier at `tier_level` in the fixture's room (no legacy price).
async fn tier_at(pool: &PgPool, f: &Fixture, level: i32, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, $3, $4, 500, 'usd', '[]'::jsonb, $5, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.room)
    .bind(level)
    .bind(name)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("create tier")
}

async fn put_tier_price(pool: &PgPool, tier: Uuid, account: Option<&str>, price: &str) {
    sqlx::query(
        "INSERT INTO mm_tier_prices (tier_id, stripe_account_id, stripe_price_id)
         VALUES ($1, $2, $3)",
    )
    .bind(tier)
    .bind(account)
    .bind(price)
    .execute(pool)
    .await
    .expect("tier price");
}

/// An active subscription row of the fixture's subscriber on `account`.
async fn sub_row_on(
    pool: &PgPool,
    f: &Fixture,
    tier: Uuid,
    stripe_sub: &str,
    account: Option<&str>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, stripe_account_id)
         VALUES ($1, $2, $3, $4, 'active', $5, now() + interval '20 days', $6)
         RETURNING id",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier)
    .bind(stripe_sub)
    .bind(account)
    .fetch_one(pool)
    .await
    .expect("subscription row")
}

async fn cancel_sub(s: &Server, user: &str, id: Uuid) -> StatusCode {
    reqwest::Client::new()
        .delete(format!("{}/_mm/client/v1/subscriptions/{id}", s.base))
        .bearer_auth(token(user))
        .send()
        .await
        .expect("cancel request")
        .status()
}

/// The requests the stub saw about subscription `sub`, as (method, account).
fn sub_requests(stub: &StubStripeApi, sub: &str) -> Vec<(String, Option<String>)> {
    let path = format!("/v1/subscriptions/{sub}");
    stub.requests_with_account()
        .into_iter()
        .filter(|(_, p, _)| *p == path)
        .map(|(m, _, a)| (m, a))
        .collect()
}

fn period_end() -> i64 {
    chrono::Utc::now().timestamp() + 20 * 86_400
}

#[tokio::test]
async fn direct_cancel_uses_creator_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dcancel");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, Some(&acct)).await;
    stub.put_subscription_in(Some(&acct), &sub, "active", false, period_end(), "price_x");

    assert_eq!(
        cancel_sub(&s, &f.subscriber, id).await,
        StatusCode::NO_CONTENT
    );
    let seen = sub_requests(&stub, &sub);
    let a = Some(acct.clone());
    assert_eq!(
        seen,
        vec![("GET".to_string(), a.clone()), ("POST".to_string(), a)]
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn destination_row_after_setting_flip_uses_platform() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dflip");
    let acct = new_id("acct_x");
    express_creator(&s, &f, &acct).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, None).await;
    stub.put_subscription(&sub, "active", false, period_end(), "price_x");
    set_connect_mode(&s, "direct");

    assert_eq!(
        cancel_sub(&s, &f.subscriber, id).await,
        StatusCode::NO_CONTENT
    );
    let seen = sub_requests(&stub, &sub);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|(_, a)| a.is_none()), "{seen:?}");
    cleanup(&s.pool, &f, &[]).await;
}

async fn change_tier(s: &Server, user: &str, id: Uuid, tier: Uuid) -> (StatusCode, Value) {
    post_as(
        s,
        user,
        &format!("/subscriptions/{id}/change-tier"),
        json!({ "tier_id": tier }),
    )
    .await
}

#[tokio::test]
async fn direct_change_tier_creates_target_price_on_row_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dchg");
    let acct = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    put_tier_price(&s.pool, t1, Some(&acct), "price_old").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, Some(&acct)).await;
    stub.put_subscription_in(
        Some(&acct),
        &sub,
        "active",
        false,
        period_end(),
        "price_old",
    );

    let (status, body) = change_tier(&s, &f.subscriber, id, t2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(price_posts(&stub), vec![Some(acct.clone())]);
    let prices = tier_prices(&s.pool, t2).await;
    assert_eq!(prices.len(), 1, "{prices:?}");
    assert_eq!(prices[0].0.as_deref(), Some(acct.as_str()));
    let updates: Vec<String> = stub
        .requests()
        .into_iter()
        .filter(|(m, p, _)| m == "POST" && *p == format!("/v1/subscriptions/{sub}"))
        .map(|(_, _, form)| form)
        .collect();
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert!(
        form_has(&updates[0], "items[0][price]", &prices[0].1),
        "{}",
        updates[0]
    );
    assert!(
        sub_requests(&stub, &sub)
            .iter()
            .all(|(_, a)| a.as_deref() == Some(acct.as_str()))
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn old_account_sub_can_change_tier_after_reconnect() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dold");
    // The creator reconnected: their current account is acct_new, but the
    // subscription was made on the platform (destination) account.
    let acct_new = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, None).await;
    stub.put_subscription(&sub, "active", false, period_end(), "price_old");

    let (status, body) = change_tier(&s, &f.subscriber, id, t2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(price_posts(&stub), vec![None]);
    let prices = tier_prices(&s.pool, t2).await;
    assert_eq!(prices.len(), 1, "{prices:?}");
    assert_eq!(prices[0].0, None, "price must not be on {acct_new}");
    assert!(
        sub_requests(&stub, &sub).iter().all(|(_, a)| a.is_none()),
        "{:?}",
        sub_requests(&stub, &sub)
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn reconcile_checks_direct_rows_on_their_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("drec");
    let acct = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    put_tier_price(&s.pool, t1, Some(&acct), "price_direct").await;
    put_tier_price(&s.pool, t2, None, "price_platform").await;
    let end = period_end();
    let direct_sub = new_id("sub");
    let direct_id = sub_row_on(&s.pool, &f, t1, &direct_sub, Some(&acct)).await;
    let dest_sub = new_id("sub");
    let dest_f = Fixture {
        subscriber: format!("{}_b", f.subscriber),
        ..fixture("drec")
    };
    let dest_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end)
         VALUES ($1, $2, $3, $4, 'active', $5, to_timestamp($6))
         RETURNING id",
    )
    .bind(&dest_f.subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(t2)
    .bind(&dest_sub)
    .bind(end as f64)
    .fetch_one(&s.pool)
    .await
    .expect("destination row");
    sqlx::query("UPDATE mm_subscriptions SET current_period_end = to_timestamp($2) WHERE id = $1")
        .bind(direct_id)
        .bind(end as f64)
        .execute(&s.pool)
        .await
        .unwrap();
    stub.put_subscription_in(
        Some(&acct),
        &direct_sub,
        "active",
        false,
        end,
        "price_direct",
    );
    stub.put_subscription(&dest_sub, "active", false, end, "price_platform");

    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    let mismatches: Value =
        sqlx::query_scalar("SELECT mismatches FROM mm_subscription_reconcile_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&s.pool)
            .await
            .expect("run row");
    let mine: Vec<&Value> = mismatches
        .as_array()
        .expect("array")
        .iter()
        .filter(|m| {
            let id = m["subscription_id"].as_str().unwrap_or_default();
            id == direct_id.to_string() || id == dest_id.to_string()
        })
        .collect();
    assert!(mine.is_empty(), "{mine:?}");
    assert_eq!(
        sub_requests(&stub, &direct_sub),
        vec![("GET".to_string(), Some(acct.clone()))]
    );
    assert_eq!(
        sub_requests(&stub, &dest_sub),
        vec![("GET".to_string(), None)]
    );
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn reconcile_checks_cancelled_rows_from_the_last_35_days() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("rcan");
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let recent_sub = new_id("sub");
    let old_sub = new_id("sub");
    let mut ids = Vec::new();
    for (n, (stripe_sub, days)) in [(&recent_sub, 10), (&old_sub, 40)].into_iter().enumerate() {
        ids.push(
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO mm_subscriptions
                    (subscriber_user_id, creator_user_id, room_id, tier_id, status,
                     stripe_subscription_id, current_period_end, cancelled_at)
                 VALUES ($1, $2, $3, $4, 'cancelled', $5, now() - ($6 || ' days')::interval,
                         now() - ($6 || ' days')::interval)
                 RETURNING id",
            )
            .bind(format!("{}_{n}", f.subscriber))
            .bind(&f.creator)
            .bind(&f.room)
            .bind(t1)
            .bind(stripe_sub)
            .bind(days.to_string())
            .fetch_one(&s.pool)
            .await
            .expect("cancelled row"),
        );
    }
    // Stripe still bills both; only the recent one is looked at.
    stub.put_subscription(&recent_sub, "active", false, period_end(), "price_x");
    stub.put_subscription(&old_sub, "active", false, period_end(), "price_x");

    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    // The shared test database holds other tests' rows, so the run's total
    // `checked` is not ours to assert: the stub's request log and the run's
    // mismatches for these two rows are.
    let mismatches: Value =
        sqlx::query_scalar("SELECT mismatches FROM mm_subscription_reconcile_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&s.pool)
            .await
            .expect("run row");
    let mine: Vec<(String, String)> = mismatches
        .as_array()
        .expect("array")
        .iter()
        .filter(|m| {
            let id = m["subscription_id"].as_str().unwrap_or_default();
            ids.iter().any(|i| i.to_string() == id)
        })
        .map(|m| {
            (
                m["subscription_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                m["field"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert_eq!(
        sub_requests(&stub, &recent_sub),
        vec![("GET".to_string(), None)],
        "the 10-day-old cancelled row is checked"
    );
    assert!(
        sub_requests(&stub, &old_sub).is_empty(),
        "the 40-day-old one is not"
    );
    assert_eq!(
        mine,
        vec![(ids[0].to_string(), "status".to_string())],
        "Stripe still bills the checked row"
    );
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    cleanup(&s.pool, &f, &[]).await;
}

/// A row of `subscriber` to the fixture's creator in `status` on `account`,
/// last changed (and, when `cancelled`, ended) `days_ago` days ago.
#[allow(clippy::too_many_arguments)]
async fn reconcile_row(
    pool: &PgPool,
    f: &Fixture,
    subscriber: &str,
    tier: Uuid,
    status: &str,
    stripe_sub: &str,
    account: Option<&str>,
    days_ago: i32,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, stripe_account_id,
             cancelled_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, now() + interval '20 days', $7,
                 CASE WHEN $5 = 'cancelled' THEN now() - make_interval(days => $8) END,
                 now() - make_interval(days => $8))
         RETURNING id",
    )
    .bind(subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier)
    .bind(status)
    .bind(stripe_sub)
    .bind(account)
    .bind(days_ago)
    .fetch_one(pool)
    .await
    .expect("reconcile row")
}

/// One reconcile pass; the (subscription id, field) of its mismatches about
/// `ids`. The run row is removed.
async fn reconcile_mismatches(s: &Server, ids: &[Uuid]) -> Vec<(Uuid, String)> {
    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    let mismatches: Value =
        sqlx::query_scalar("SELECT mismatches FROM mm_subscription_reconcile_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&s.pool)
            .await
            .expect("run row");
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    mismatches
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|m| {
            let id = Uuid::parse_str(m["subscription_id"].as_str()?).ok()?;
            ids.contains(&id)
                .then(|| (id, m["field"].as_str().unwrap_or_default().to_string()))
        })
        .collect()
}

#[tokio::test]
async fn reconcile_counts_a_cancelled_subscription_stripe_no_longer_has_as_ended() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("rgone");
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    // Stripe knows neither subscription (404 `resource_missing`).
    let (cancelled_sub, active_sub) = (new_id("sub"), new_id("sub"));
    let cancelled = reconcile_row(
        &s.pool,
        &f,
        &format!("{}_a", f.subscriber),
        tier,
        "cancelled",
        &cancelled_sub,
        None,
        5,
    )
    .await;
    let active = reconcile_row(
        &s.pool,
        &f,
        &format!("{}_b", f.subscriber),
        tier,
        "active",
        &active_sub,
        None,
        5,
    )
    .await;

    let mine = reconcile_mismatches(&s, &[cancelled, active]).await;

    assert_eq!(
        sub_requests(&stub, &cancelled_sub),
        vec![("GET".to_string(), None)],
        "the cancelled row is checked"
    );
    assert_eq!(
        mine,
        vec![(active, "retrieve".to_string())],
        "gone at Stripe is the end state for a cancelled row; a live row \
         Stripe cannot find is still reported"
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn reconcile_skips_cancelled_rows_on_a_disconnected_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("rdeauth");
    let acct = direct_creator(&s, &f).await;
    // The creator disconnected the account after the row had ended, so the
    // row never got the disconnect notice that live rows get.
    sqlx::query("UPDATE mm_creator_profiles SET stripe_deauthorized_at = now() WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .expect("deauthorize the account");
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = reconcile_row(
        &s.pool,
        &f,
        &f.subscriber,
        tier,
        "cancelled",
        &sub,
        Some(&acct),
        5,
    )
    .await;
    // Were it asked, the stub would answer "still billing".
    stub.put_subscription_in(Some(&acct), &sub, "active", false, period_end(), "price_x");

    let mine = reconcile_mismatches(&s, &[id]).await;

    assert!(
        sub_requests(&stub, &sub).is_empty(),
        "no call on an account that no longer lets us in: {:?}",
        sub_requests(&stub, &sub)
    );
    assert!(mine.is_empty(), "{mine:?}");
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn reconcile_checks_live_rows_before_cancelled_ones() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("rorder");
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    // The cancelled row changed long before the active one: by age alone it
    // would come first, and a full run would cut the active one.
    let (cancelled_sub, active_sub) = (new_id("sub"), new_id("sub"));
    reconcile_row(
        &s.pool,
        &f,
        &format!("{}_a", f.subscriber),
        tier,
        "cancelled",
        &cancelled_sub,
        None,
        20,
    )
    .await;
    reconcile_row(
        &s.pool,
        &f,
        &format!("{}_b", f.subscriber),
        tier,
        "active",
        &active_sub,
        None,
        1,
    )
    .await;
    stub.put_subscription(&cancelled_sub, "canceled", false, period_end(), "price_x");
    stub.put_subscription(&active_sub, "active", false, period_end(), "price_x");

    reconcile_mismatches(&s, &[]).await;

    let order: Vec<String> = stub
        .requests()
        .into_iter()
        .filter_map(|(_, p, _)| p.strip_prefix("/v1/subscriptions/").map(str::to_string))
        .filter(|sub| *sub == cancelled_sub || *sub == active_sub)
        .collect();
    assert_eq!(order, vec![active_sub, cancelled_sub]);
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn sync_maps_price_through_tier_prices() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dsync");
    let acct = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    put_tier_price(&s.pool, t1, Some(&acct), "price_t1_d").await;
    put_tier_price(&s.pool, t2, Some(&acct), "price_t2_d").await;
    let sub = new_id("sub");
    sub_row_on(&s.pool, &f, t1, &sub, Some(&acct)).await;
    stub.put_subscription_in(
        Some(&acct),
        &sub,
        "active",
        false,
        period_end(),
        "price_t2_d",
    );
    let tier_of = || async {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT tier_id FROM mm_subscriptions WHERE stripe_subscription_id = $1",
        )
        .bind(&sub)
        .fetch_one(&s.pool)
        .await
        .expect("row")
    };
    let event = new_id("evt");
    let object = json!({
        "id": sub, "object": "subscription", "status": "active",
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "billing_cycle_anchor": 1_700_000_000, "cancel_at_period_end": false,
        "created": 1_700_000_000, "currency": "usd", "current_period_start": 1_700_000_000,
        "current_period_end": period_end(), "customer": "cus_x",
        "items": { "object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items" },
        "livemode": false, "metadata": {}, "start_date": 1_700_000_000,
    });
    // A direct row's events come from its account, on the Connect endpoint.
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &event,
            "customer.subscription.updated",
            object.clone()
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(tier_of().await, t2);
    assert!(
        sub_requests(&stub, &sub)
            .iter()
            .all(|(_, a)| a.as_deref() == Some(acct.as_str()))
    );

    // A price no tier owns on this account (an orphan duplicate) leaves the
    // tier as it is.
    stub.put_subscription_in(
        Some(&acct),
        &sub,
        "active",
        false,
        period_end(),
        "price_orphan",
    );
    let event2 = new_id("evt");
    assert_eq!(
        send_connect_event(&s, &acct, &event2, "customer.subscription.updated", object).await,
        StatusCode::OK
    );
    assert_eq!(tier_of().await, t2);
    cleanup(&s.pool, &f, &[&event, &event2]).await;
}

#[tokio::test]
async fn reconcile_reports_an_orphan_price_on_a_direct_row() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dorph");
    let acct = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    put_tier_price(&s.pool, t1, Some(&acct), "price_known").await;
    let end = period_end();
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, Some(&acct)).await;
    sqlx::query("UPDATE mm_subscriptions SET current_period_end = to_timestamp($2) WHERE id = $1")
        .bind(id)
        .bind(end as f64)
        .execute(&s.pool)
        .await
        .unwrap();
    // The creator swapped the price in their own dashboard to one no tier owns.
    stub.put_subscription_in(Some(&acct), &sub, "active", false, end, "price_orphan");

    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    let mismatches: Value =
        sqlx::query_scalar("SELECT mismatches FROM mm_subscription_reconcile_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&s.pool)
            .await
            .expect("run row");
    let mine: Vec<&Value> = mismatches
        .as_array()
        .expect("array")
        .iter()
        .filter(|m| m["subscription_id"].as_str() == Some(id.to_string().as_str()))
        .collect();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(mine[0]["field"], "price");
    assert_eq!(mine[0]["local"], "price_known");
    assert_eq!(mine[0]["stripe"], "price_orphan");
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    cleanup(&s.pool, &f, &[]).await;
}

/// The placeholder price a tier had before a real one replaced it.
fn synthetic_price(tier: Uuid) -> String {
    format!("price_{}", tier.simple())
}

/// A destination creator (Express account) for the fixture.
async fn destination_creator(s: &Server, f: &Fixture) {
    creator_profile(
        &s.pool,
        f,
        Some(&new_id("acct_e")),
        Some("destination"),
        None,
    )
    .await;
}

#[tokio::test]
async fn sync_maps_a_replaced_synthetic_price_to_its_tier() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dsynth");
    destination_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    // Both tiers' placeholders were since replaced by real platform prices.
    put_tier_price(&s.pool, t1, None, &new_id("price_real")).await;
    put_tier_price(&s.pool, t2, None, &new_id("price_real")).await;
    let other = fixture("dsynth_other");
    destination_creator(&s, &other).await;
    let foreign = tier_at(&s.pool, &other, 3, "Elsewhere").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, None).await;
    let tier_of = || async {
        sqlx::query_scalar::<_, Uuid>("SELECT tier_id FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .fetch_one(&s.pool)
            .await
            .expect("row")
    };
    let mut events = Vec::new();
    let mut sync = |price: String| {
        stub.put_subscription(&sub, "active", false, period_end(), &price);
        let event = new_id("evt_synth");
        events.push(event.clone());
        let s = &s;
        let sub = sub.clone();
        async move {
            send_event(
                s,
                &event,
                "customer.subscription.updated",
                subscription_object(&sub, "active", false),
            )
            .await
        }
    };

    // A subscription still carrying the old placeholder of another of the
    // creator's tiers follows that tier.
    assert_eq!(sync(synthetic_price(t2)).await, StatusCode::OK);
    assert_eq!(tier_of().await, t2);
    // Another creator's tier is never taken from a placeholder.
    assert_eq!(sync(synthetic_price(foreign)).await, StatusCode::OK);
    assert_eq!(tier_of().await, t2);

    let events: Vec<&str> = events.iter().map(String::as_str).collect();
    cleanup(&s.pool, &f, &events).await;
    cleanup(&s.pool, &other, &[]).await;
}

#[tokio::test]
async fn reconcile_accepts_the_replaced_synthetic_price_of_the_row_tier() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dsynthrec");
    destination_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    put_tier_price(&s.pool, t1, None, &new_id("price_real")).await;
    let end = period_end();
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, None).await;
    // Oldest first, so this run checks it whatever else the database holds.
    sqlx::query(
        "UPDATE mm_subscriptions
            SET current_period_end = to_timestamp($2), updated_at = '2000-01-01'
          WHERE id = $1",
    )
    .bind(id)
    .bind(end as f64)
    .execute(&s.pool)
    .await
    .unwrap();
    // Subscribed while the tier still had its placeholder price.
    stub.put_subscription(&sub, "active", false, end, &synthetic_price(t1));

    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    let mismatches: Value =
        sqlx::query_scalar("SELECT mismatches FROM mm_subscription_reconcile_runs WHERE id = $1")
            .bind(run)
            .fetch_one(&s.pool)
            .await
            .expect("run row");
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    assert_eq!(sub_requests(&stub, &sub).len(), 1, "the row was checked");
    let mine: Vec<&Value> = mismatches
        .as_array()
        .expect("array")
        .iter()
        .filter(|m| m["subscription_id"].as_str() == Some(id.to_string().as_str()))
        .collect();
    assert!(mine.is_empty(), "{mine:?}");
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn concurrent_first_price_creates_share_one_idempotency_key() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("didem");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;

    // Both calls look up the stored row before either has written it.
    let ensure =
        || stripe_accounts::ensure_tier_price_for(&s.state, tier, "Gold", 500, "usd", Some(&acct));
    let (a, b) = tokio::join!(ensure(), ensure());
    let (a, b) = (a.ok().expect("first"), b.ok().expect("second"));
    assert_eq!(a, b, "one Price for one tier on one account");

    let keys: Vec<String> = stub
        .idempotency_keys()
        .into_iter()
        .filter(|(p, _)| p == "/v1/prices")
        .map(|(_, k)| k)
        .collect();
    assert!(!keys.is_empty(), "price create carried no key");
    assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
    assert_eq!(
        keys[0],
        format!("mm-tier-price-{tier}-{acct}-500-usd-month")
    );
    assert_eq!(tier_prices(&s.pool, tier).await.len(), 1);
    cleanup(&s.pool, &f, &[]).await;
}

// ---------------------------------------------------------------------------
// The Connect endpoint and the account binding
// ---------------------------------------------------------------------------

/// A log writer that keeps everything written to it.
#[derive(Clone)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Everything this test binary logs once the first test asks for it. The
/// subscriber is process-wide, so a test looks for its own ids.
fn captured_logs() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Capture(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
        buf
    })
    .clone()
}

/// Some logged line holds every one of `parts`.
fn logged(parts: &[&str]) -> bool {
    let logs = captured_logs();
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    text.lines()
        .any(|line| parts.iter().all(|part| line.contains(part)))
}

const NOT_OWNER: &str = "Stripe event account does not own the row";

async fn log_rows(pool: &PgPool, event_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_webhook_log WHERE stripe_event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("webhook log count")
}

/// A completed subscription-mode Checkout Session for Stripe subscription
/// `sub`, created now, carrying `metadata`.
fn subscription_checkout(session: &str, sub: &str, metadata: Value) -> Value {
    let created = chrono::Utc::now().timestamp();
    json!({
        "id": session,
        "object": "checkout.session",
        "mode": "subscription",
        "url": null,
        "status": "complete",
        "payment_status": "paid",
        "payment_intent": null,
        "subscription": sub,
        "created": created,
        "expires_at": created + 1800,
        "livemode": false,
        "payment_method_types": ["card"],
        "currency": "usd",
        "metadata": metadata,
        "success_url": "https://example.org/ok",
        "cancel_url": "https://example.org/cancel",
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "custom_fields": [],
        "custom_text": {
            "after_submit": null,
            "shipping_address": null,
            "submit": null,
            "terms_of_service_acceptance": null
        },
        "shipping_options": [],
    })
}

/// A completed one-off (tip) Checkout Session.
fn tip_checkout(session: &str) -> Value {
    let mut object = subscription_checkout(session, "", json!({}));
    object["mode"] = json!("payment");
    object["subscription"] = Value::Null;
    object["payment_intent"] = json!(new_id("pi"));
    object
}

/// A subscription object in `status` (the fields async-stripe requires).
fn subscription_object(sub: &str, status: &str, cancel_at_period_end: bool) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": sub,
        "object": "subscription",
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "billing_cycle_anchor": now - 3600,
        "cancel_at_period_end": cancel_at_period_end,
        "created": now - 3600,
        "currency": "usd",
        "current_period_start": now - 3600,
        "current_period_end": now + 86400,
        "customer": "cus_test",
        "items": { "object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items" },
        "livemode": false,
        "metadata": {},
        "start_date": now - 3600,
        "status": status,
    })
}

fn invoice_object(sub: &str, invoice: &str) -> Value {
    json!({
        "id": invoice,
        "object": "invoice",
        "amount_due": 500,
        "amount_paid": 500,
        "currency": "usd",
        "customer": "cus_test",
        "hosted_invoice_url": invoice_url(invoice),
        "livemode": false,
        "status": "paid",
        "subscription": sub,
        "created": chrono::Utc::now().timestamp(),
    })
}

/// The hosted page of `invoice`, distinct per invoice.
fn invoice_url(invoice: &str) -> String {
    format!("https://invoice.stripe.com/i/{invoice}")
}

/// The receipt row `id` recorded: (`last_invoice_id`, `last_invoice_url`).
async fn receipt(pool: &PgPool, id: Uuid) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT last_invoice_id, last_invoice_url FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("subscription receipt")
}

/// A fully refunded charge that paid `invoice`.
fn refunded_charge(invoice: &str) -> Value {
    json!({
        "id": new_id("ch_test"),
        "object": "charge",
        "amount": 500,
        "amount_captured": 500,
        "amount_refunded": 500,
        "currency": "usd",
        "customer": "cus_test",
        "invoice": invoice,
        "livemode": false,
        "paid": true,
        "refunded": true,
        "status": "succeeded",
        "balance_transaction": "txn_test",
        "billing_details": { "address": { "city": null, "country": null, "line1": null, "line2": null, "postal_code": null, "state": null }, "email": null, "name": null, "phone": null },
        "calculated_statement_descriptor": null,
        "captured": true,
        "description": null,
        "disputed": false,
        "failure_code": null,
        "failure_message": null,
        "fraud_details": {},
        "metadata": {},
        "outcome": null,
        "payment_intent": null,
        "payment_method": "pm_test",
        "payment_method_details": { "type": "card", "card": { "brand": "visa", "last4": "4242", "exp_month": 12, "exp_year": 2030, "country": "US", "funding": "credit" } },
        "receipt_url": null,
        "source": null,
        "statement_descriptor": null,
        "statement_descriptor_suffix": null,
        "created": chrono::Utc::now().timestamp(),
    })
}

/// The `application` object of `account.application.deauthorized`.
fn application_object() -> Value {
    json!({ "id": "ca_test_matrixmedia", "object": "application", "name": "MatrixMedia" })
}

/// A subscription row of `subscriber` to the fixture's creator, in `status`,
/// on `account`, whose period ends at `period_end` (RFC 3339).
#[allow(clippy::too_many_arguments)]
async fn sub_row(
    pool: &PgPool,
    f: &Fixture,
    subscriber: &str,
    tier: Uuid,
    status: &str,
    stripe_sub: &str,
    account: Option<&str>,
    period_end: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, stripe_account_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz, $8)
         RETURNING id",
    )
    .bind(subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier)
    .bind(status)
    .bind(stripe_sub)
    .bind(period_end)
    .bind(account)
    .fetch_one(pool)
    .await
    .expect("subscription row")
}

/// The fixture subscriber's row waiting for checkout `session` on `account`.
async fn incomplete_row(
    pool: &PgPool,
    f: &Fixture,
    tier: Uuid,
    session: &str,
    account: Option<&str>,
) -> Uuid {
    let end = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    sub_row(
        pool,
        f,
        &f.subscriber,
        tier,
        "incomplete",
        session,
        account,
        &end,
    )
    .await
}

/// (status, stripe_subscription_id, cancel_at_period_end, last_invoice_id)
async fn row_state(pool: &PgPool, id: Uuid) -> (String, Option<String>, bool, Option<String>) {
    sqlx::query_as(
        "SELECT status, stripe_subscription_id, cancel_at_period_end, last_invoice_id
           FROM mm_subscriptions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("subscription row state")
}

async fn notice_sent(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT disconnect_notice_sent_at IS NOT NULL FROM mm_subscriptions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("notice column")
}

/// A pending tip of the fixture's subscriber for checkout `session` on `account`.
async fn tip_row(pool: &PgPool, f: &Fixture, session: &str, account: Option<&str>) {
    sqlx::query(
        "INSERT INTO mm_donations
            (stream_id, donor_user_id, recipient_user_id, amount_cents, currency,
             tier, pin_duration_secs, stripe_session_id, status, idempotency_key,
             stripe_account_id)
         VALUES ($1, $2, $3, 500, 'usd', 'blue', 0, $4, 'pending', $5, $6)",
    )
    .bind(new_id("sd_stream"))
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(session)
    .bind(new_id("sd_idem"))
    .bind(account)
    .execute(pool)
    .await
    .expect("tip row");
}

async fn tip_status(pool: &PgPool, session: &str) -> String {
    sqlx::query_scalar("SELECT status FROM mm_donations WHERE stripe_session_id = $1")
        .bind(session)
        .fetch_one(pool)
        .await
        .expect("tip status")
}

/// The disconnect notice, spelled out here so the test pins the exact copy.
fn disconnect_text(creator: &str, ends_on: &str) -> String {
    format!(
        "{creator} disconnected their payments from MatrixMedia. Your subscription access ends \
         on {ends_on}. Stripe keeps billing you on {creator}'s account until you cancel it \
         there: use the link in your Stripe receipt, or ask {creator}."
    )
}

#[tokio::test]
async fn connect_event_with_bad_signature_is_400() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cbad");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let session = new_id("cs_bad");
    let id = incomplete_row(&s.pool, &f, tier, &session, Some(&acct)).await;
    let event = new_id("evt_cbad");

    // Signed with the platform secret, which the Connect endpoint does not take.
    let status = post_event(
        &s,
        "/stripe/connect",
        WEBHOOK_SECRET,
        Some(&acct),
        &event,
        "checkout.session.completed",
        subscription_checkout(&session, &new_id("sub"), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(row_state(&s.pool, id).await.0, "incomplete");
    assert_eq!(log_rows(&s.pool, &event).await, 0);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn connect_endpoint_without_its_secret_is_500() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let mut cfg = (*s.state.config()).clone();
    cfg.monetization.connect_webhook_signing_secret = "whsec_short".into();
    s.state.config_handle.store(cfg);
    let event = new_id("evt_cshort");

    let status = post_event(
        &s,
        "/stripe/connect",
        "whsec_short",
        Some("acct_any"),
        &event,
        "account.updated",
        account_object("acct_any", true),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(log_rows(&s.pool, &event).await, 0);
}

#[tokio::test]
async fn connect_checkout_completed_activates_direct_sub() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cact");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let session = new_id("cs_act");
    let sub = new_id("sub");
    let id = incomplete_row(&s.pool, &f, tier, &session, Some(&acct)).await;
    let event = new_id("evt_cact");

    let metadata = json!({ "subscription_id": id.to_string(), "tier_id": tier.to_string() });
    let status = send_connect_event(
        &s,
        &acct,
        &event,
        "checkout.session.completed",
        subscription_checkout(&session, &sub, metadata),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, stripe_id, ..) = row_state(&s.pool, id).await;
    assert_eq!(status, "active");
    assert_eq!(stripe_id.as_deref(), Some(sub.as_str()));
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn activation_by_metadata_keeps_the_row_tier_for_another_creators_tier() {
    let _file = file_lock().lock().await;
    captured_logs();
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cacttier");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let other = fixture("cacttier_other");
    let foreign = tier_at(&s.pool, &other, 5, "Not theirs").await;
    // The row waits for a newer checkout; this older session names it by id.
    let id = incomplete_row(&s.pool, &f, tier, &new_id("cs_newer"), Some(&acct)).await;
    let (session, sub, event) = (new_id("cs_older"), new_id("sub"), new_id("evt_cacttier"));

    // A creator controls the metadata on sessions of their own account.
    let metadata = json!({ "subscription_id": id.to_string(), "tier_id": foreign.to_string() });
    let status = send_connect_event(
        &s,
        &acct,
        &event,
        "checkout.session.completed",
        subscription_checkout(&session, &sub, metadata),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, stripe_id, ..) = row_state(&s.pool, id).await;
    assert_eq!(status, "active", "the payment still counts");
    assert_eq!(stripe_id.as_deref(), Some(sub.as_str()));
    let tier_now: Uuid = sqlx::query_scalar("SELECT tier_id FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(tier_now, tier, "never another creator's tier");
    assert!(logged(&[&id.to_string(), "not the row's creator's"]));
    cleanup(&s.pool, &f, &[&event]).await;
    cleanup(&s.pool, &other, &[]).await;
}

#[tokio::test]
async fn connect_event_from_other_account_changes_nothing() {
    let _file = file_lock().lock().await;
    let _logs = captured_logs();
    let Some(s) = start(None).await else {
        return;
    };
    let victim = fixture("cvictim");
    let acct_victim = direct_creator(&s, &victim).await;
    let tier = tier_at(&s.pool, &victim, 1, "Gold").await;
    let victim_session = new_id("cs_victim");
    let id = incomplete_row(&s.pool, &victim, tier, &victim_session, Some(&acct_victim)).await;

    // A creator with a full Stripe dashboard completes a checkout on their own
    // account whose metadata names the victim's row.
    let acct_attacker = new_id("acct_attacker");
    let event = new_id("evt_forged");
    let forged = subscription_checkout(
        &new_id("cs_attacker"),
        &new_id("sub_attacker"),
        json!({ "subscription_id": id.to_string(), "tier_id": tier.to_string() }),
    );
    let status = send_connect_event(
        &s,
        &acct_attacker,
        &event,
        "checkout.session.completed",
        forged,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "a permanent no-op");
    let (status, stripe_id, ..) = row_state(&s.pool, id).await;
    assert_eq!(status, "incomplete");
    assert_eq!(stripe_id.as_deref(), Some(victim_session.as_str()));
    assert_eq!(log_rows(&s.pool, &event).await, 1, "recorded as handled");
    assert!(
        logged(&["WARN", NOT_OWNER, &event, &acct_attacker, &id.to_string()]),
        "WARN with the event, its account and the row"
    );
    cleanup(&s.pool, &victim, &[&event]).await;
}

#[tokio::test]
async fn platform_event_cannot_touch_direct_row() {
    let _file = file_lock().lock().await;
    let _logs = captured_logs();
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cplat");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, Some(&acct)).await;
    let event = new_id("evt_cplat");

    let status = send_event(
        &s,
        &event,
        "customer.subscription.deleted",
        subscription_object(&sub, "canceled", false),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(row_state(&s.pool, id).await.0, "active");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    assert!(logged(&["WARN", NOT_OWNER, &event, &id.to_string()]));
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn foreign_account_events_neither_write_nor_call_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("cforeign");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, Some(&acct)).await;
    let receipt = new_id("in");
    sqlx::query("UPDATE mm_subscriptions SET last_invoice_id = $2 WHERE id = $1")
        .bind(id)
        .bind(&receipt)
        .execute(&s.pool)
        .await
        .unwrap();
    stub.put_subscription_in(Some(&acct), &sub, "past_due", true, period_end(), "price_x");
    let before = row_state(&s.pool, id).await;

    let attacker = new_id("acct_other");
    let mut events = Vec::new();
    for (event_type, object) in [
        (
            "customer.subscription.updated",
            subscription_object(&sub, "past_due", true),
        ),
        ("invoice.paid", invoice_object(&sub, &new_id("in"))),
        (
            "invoice.payment_failed",
            invoice_object(&sub, &new_id("in")),
        ),
        ("charge.refunded", refunded_charge(&receipt)),
        (
            "customer.subscription.deleted",
            subscription_object(&sub, "canceled", false),
        ),
    ] {
        let event = new_id("evt_foreign");
        let status = send_connect_event(&s, &attacker, &event, event_type, object).await;
        assert_eq!(status, StatusCode::OK, "{event_type}");
        assert_eq!(log_rows(&s.pool, &event).await, 1, "{event_type} recorded");
        assert_eq!(
            row_state(&s.pool, id).await,
            before,
            "{event_type} changed the row"
        );
        events.push(event);
    }
    assert!(
        stub.requests().is_empty(),
        "no Stripe call for a row the event's account does not own: {:?}",
        stub.requests_with_account()
    );
    let events: Vec<&str> = events.iter().map(String::as_str).collect();
    cleanup(&s.pool, &f, &events).await;
}

#[tokio::test]
async fn connect_tip_checkout_binds_to_the_donation_account() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("ctipbind");
    let acct = direct_creator(&s, &f).await;
    let session = new_id("cs_tip");
    tip_row(&s.pool, &f, &session, Some(&acct)).await;

    let platform = new_id("evt_tip_platform");
    assert_eq!(
        send_event(
            &s,
            &platform,
            "checkout.session.completed",
            tip_checkout(&session)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(tip_status(&s.pool, &session).await, "pending");
    let other = new_id("evt_tip_other");
    assert_eq!(
        send_connect_event(
            &s,
            &new_id("acct_other"),
            &other,
            "checkout.session.completed",
            tip_checkout(&session)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(tip_status(&s.pool, &session).await, "pending");

    let own = new_id("evt_tip_own");
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &own,
            "checkout.session.completed",
            tip_checkout(&session)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(tip_status(&s.pool, &session).await, "succeeded");
    cleanup(&s.pool, &f, &[&platform, &other, &own]).await;
}

#[tokio::test]
async fn connect_refund_revokes_direct_sub() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("crefund");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, Some(&acct)).await;
    let invoice = new_id("in");
    stub.put_subscription_in(Some(&acct), &sub, "active", false, period_end(), "price_x");
    stub.put_invoice_in(Some(&acct), &invoice, &sub);
    let event = new_id("evt_crefund");

    let status = send_connect_event(
        &s,
        &acct,
        &event,
        "charge.refunded",
        refunded_charge(&invoice),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(row_state(&s.pool, id).await.0, "cancelled");
    let on_acct = Some(acct.clone());
    assert!(
        sub_requests(&stub, &sub).contains(&("DELETE".to_string(), on_acct.clone())),
        "{:?}",
        sub_requests(&stub, &sub)
    );
    assert!(
        stub.requests_with_account()
            .iter()
            .all(|(_, _, a)| *a == on_acct),
        "every call on the creator's account: {:?}",
        stub.requests_with_account()
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn connect_account_updated_promotes_pending_account() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cpromote");
    let old = new_id("acct_old");
    let new = new_id("acct_new");
    creator_profile(
        &s.pool,
        &f,
        Some(&old),
        Some("destination"),
        Some((&new, "direct")),
    )
    .await;
    let event = new_id("evt_cpromote");

    let status = send_connect_event(
        &s,
        &new,
        &event,
        "account.updated",
        account_object(&new, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (account, mode, pending, ..) = profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(new.as_str()));
    assert_eq!(mode.as_deref(), Some("direct"));
    assert!(pending.is_none());
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn connect_account_updated_needs_an_owned_matching_account() {
    let _file = file_lock().lock().await;
    let _logs = captured_logs();
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cacctupd");
    let acct = direct_creator(&s, &f).await;

    // Another account's event about this creator's account.
    let mismatch = new_id("evt_acct_mismatch");
    let other = new_id("acct_other");
    let status = send_connect_event(
        &s,
        &other,
        &mismatch,
        "account.updated",
        account_object(&acct, false),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(profile_cols(&s.pool, &f).await.4, "still onboarded");
    assert!(logged(&["WARN", NOT_OWNER, &mismatch, &other]));

    // An account no creator has.
    let unknown = new_id("acct_unknown");
    let orphan = new_id("evt_acct_orphan");
    let status = send_connect_event(
        &s,
        &unknown,
        &orphan,
        "account.updated",
        account_object(&unknown, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(log_rows(&s.pool, &orphan).await, 1);
    assert!(logged(&["WARN", NOT_OWNER, &orphan, &unknown]));
    cleanup(&s.pool, &f, &[&mismatch, &orphan]).await;
}

#[tokio::test]
async fn deauthorized_marks_creator_and_dms_each_subscriber_once() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("cdeauth");
    let acct = direct_creator(&s, &f).await;
    sqlx::query("UPDATE mm_creator_profiles SET display_name = 'Ada' WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .unwrap();
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let (sub_a, sub_b) = (format!("{}_a", f.subscriber), format!("{}_b", f.subscriber));
    let a = sub_row(
        &s.pool,
        &f,
        &sub_a,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        "2027-01-15T23:30:00Z",
    )
    .await;
    let b = sub_row(
        &s.pool,
        &f,
        &sub_b,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        "2027-03-01T00:10:00Z",
    )
    .await;
    // Not told: an ended subscription on the account, and one on the platform.
    let ended = sub_row(
        &s.pool,
        &f,
        &format!("{}_c", f.subscriber),
        tier,
        "cancelled",
        &new_id("sub"),
        Some(&acct),
        "2027-01-20T00:00:00Z",
    )
    .await;
    let platform = sub_row(
        &s.pool,
        &f,
        &format!("{}_d", f.subscriber),
        tier,
        "active",
        &new_id("sub"),
        None,
        "2027-01-20T00:00:00Z",
    )
    .await;

    let first = new_id("evt_deauth");
    let second = new_id("evt_deauth");
    for event in [&first, &second] {
        let status = send_connect_event(
            &s,
            &acct,
            event,
            "account.application.deauthorized",
            application_object(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let mut sent = notifier.sent.lock().unwrap().clone();
    sent.sort();
    assert_eq!(
        sent,
        vec![
            (sub_a.clone(), disconnect_text("Ada", "2027-01-15")),
            (sub_b.clone(), disconnect_text("Ada", "2027-03-01")),
        ],
        "one notice per subscription, across both deliveries"
    );
    let (account, .., complete, deauthorized) = profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(acct.as_str()));
    assert!(!complete, "no longer onboarded");
    assert!(deauthorized, "stripe_deauthorized_at set");
    assert!(notice_sent(&s.pool, a).await);
    assert!(notice_sent(&s.pool, b).await);
    assert!(!notice_sent(&s.pool, ended).await);
    assert!(!notice_sent(&s.pool, platform).await);
    cleanup(&s.pool, &f, &[&first, &second]).await;
}

/// Refuses every message to one user while that user is set.
#[derive(Default)]
struct RefusingNotifier {
    refuse: std::sync::Mutex<Option<String>>,
    sent: std::sync::Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl CreditNotifier for RefusingNotifier {
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String> {
        if self.refuse.lock().unwrap().as_deref() == Some(user_id) {
            return Err("homeserver refused".to_string());
        }
        self.sent
            .lock()
            .unwrap()
            .push((user_id.to_string(), text.to_string()));
        Ok(())
    }
}

#[tokio::test]
async fn deauthorized_dm_failure_is_retried_without_resending() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RefusingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("cdeauthretry");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let (sub_a, sub_b) = (format!("{}_a", f.subscriber), format!("{}_b", f.subscriber));
    let a = sub_row(
        &s.pool,
        &f,
        &sub_a,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        "2027-01-15T00:00:00Z",
    )
    .await;
    let b = sub_row(
        &s.pool,
        &f,
        &sub_b,
        tier,
        "past_due",
        &new_id("sub"),
        Some(&acct),
        "2027-01-16T00:00:00Z",
    )
    .await;
    *notifier.refuse.lock().unwrap() = Some(sub_b.clone());
    let event = new_id("evt_deauth_retry");
    let deliver = || {
        send_connect_event(
            &s,
            &acct,
            &event,
            "account.application.deauthorized",
            application_object(),
        )
    };

    assert_eq!(
        deliver().await,
        StatusCode::SERVICE_UNAVAILABLE,
        "a notice left unsent is retried"
    );
    assert_eq!(log_rows(&s.pool, &event).await, 0);
    assert!(notice_sent(&s.pool, a).await, "the sent notice is marked");
    assert!(!notice_sent(&s.pool, b).await);

    *notifier.refuse.lock().unwrap() = None;
    assert_eq!(deliver().await, StatusCode::OK, "Stripe's redelivery");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    let recipients: Vec<String> = notifier
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(user, _)| user.clone())
        .collect();
    assert_eq!(
        recipients,
        vec![sub_a, sub_b],
        "the first notice is not sent again"
    );
    assert!(notice_sent(&s.pool, b).await);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_notice_waits_for_a_row_another_writer_holds() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("cdeauthheld");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let (sub_a, sub_b) = (format!("{}_a", f.subscriber), format!("{}_b", f.subscriber));
    let a = sub_row(
        &s.pool,
        &f,
        &sub_a,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        "2027-01-15T00:00:00Z",
    )
    .await;
    let b = sub_row(
        &s.pool,
        &f,
        &sub_b,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        "2027-01-16T00:00:00Z",
    )
    .await;
    let event = new_id("evt_deauth_held");
    let deliver = || {
        send_connect_event(
            &s,
            &acct,
            &event,
            "account.application.deauthorized",
            application_object(),
        )
    };

    // Another writer (a sync, a cancel) holds B's row while the event runs. It
    // has its own connection: the test pool's two are the server's.
    let url = std::env::var("MM_DATABASE_URL").expect("database url");
    let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect(&url)
        .await
        .expect("other writer's connection");
    let mut other = sqlx::Connection::begin(&mut conn)
        .await
        .expect("other writer");
    sqlx::query("SELECT id FROM mm_subscriptions WHERE id = $1 FOR UPDATE")
        .bind(b)
        .execute(&mut *other)
        .await
        .expect("lock B");
    assert_eq!(
        deliver().await,
        StatusCode::SERVICE_UNAVAILABLE,
        "a held row is retried, not dropped"
    );
    assert_eq!(log_rows(&s.pool, &event).await, 0);
    assert!(notice_sent(&s.pool, a).await);
    assert!(!notice_sent(&s.pool, b).await);
    other.rollback().await.expect("release B");

    assert_eq!(deliver().await, StatusCode::OK, "Stripe's redelivery");
    assert!(notice_sent(&s.pool, b).await);
    let recipients: Vec<String> = notifier
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(user, _)| user.clone())
        .collect();
    assert_eq!(recipients, vec![sub_a, sub_b], "one notice each");
    cleanup(&s.pool, &f, &[&event]).await;
}

/// Takes `delay` to accept each message, like a slow homeserver.
struct SlowNotifier {
    delay: std::time::Duration,
    sent: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CreditNotifier for SlowNotifier {
    async fn send(&self, user_id: &str, _text: &str) -> Result<(), String> {
        tokio::time::sleep(self.delay).await;
        self.sent.lock().unwrap().push(user_id.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn deauthorized_notices_stop_starting_at_the_send_budget() {
    let _file = file_lock().lock().await;
    let slow = Arc::new(SlowNotifier {
        delay: std::time::Duration::from_millis(300),
        sent: std::sync::Mutex::new(Vec::new()),
    });
    // One message fits in the budget; the next is cut off at its end, and the
    // rest are not started.
    let notices = SubscriberNotifier {
        sender: slow.clone(),
        send_budget: std::time::Duration::from_millis(500),
    };
    let Some(s) = start_with(None, Some(notices)).await else {
        return;
    };
    let f = fixture("cdeauthbudget");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let mut rows = Vec::new();
    for n in 0..4 {
        let subscriber = format!("{}_{n}", f.subscriber);
        let id = sub_row(
            &s.pool,
            &f,
            &subscriber,
            tier,
            "active",
            &new_id("sub"),
            Some(&acct),
            "2027-01-15T00:00:00Z",
        )
        .await;
        rows.push((subscriber, id));
    }
    let event = new_id("evt_deauth_budget");
    let deliver = || {
        send_connect_event(
            &s,
            &acct,
            &event,
            "account.application.deauthorized",
            application_object(),
        )
    };
    let marked = || async {
        let mut n = 0;
        for (_, id) in &rows {
            n += usize::from(notice_sent(&s.pool, *id).await);
        }
        n
    };

    assert_eq!(
        deliver().await,
        StatusCode::SERVICE_UNAVAILABLE,
        "out of budget: the rest is left for the retry"
    );
    let first = slow.sent.lock().unwrap().len();
    assert!(
        (1..rows.len()).contains(&first),
        "stopped early: {first} sent"
    );
    assert_eq!(marked().await, first, "only what was sent is marked");
    assert_eq!(log_rows(&s.pool, &event).await, 0);

    // Stripe redelivers until every notice is out.
    let mut deliveries = 1;
    while deliver().await != StatusCode::OK {
        deliveries += 1;
        assert!(deliveries <= rows.len(), "the redeliveries make progress");
    }
    let mut sent = slow.sent.lock().unwrap().clone();
    sent.sort();
    let mut expected: Vec<String> = rows.iter().map(|(user, _)| user.clone()).collect();
    expected.sort();
    assert_eq!(sent, expected, "each subscriber exactly once");
    assert_eq!(marked().await, rows.len());
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

/// Never answers for `hang` while it is set, like a homeserver that hangs;
/// every other message is accepted at once.
#[derive(Default)]
struct HangingNotifier {
    hang: std::sync::Mutex<Option<String>>,
    sent: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CreditNotifier for HangingNotifier {
    async fn send(&self, user_id: &str, _text: &str) -> Result<(), String> {
        if self.hang.lock().unwrap().as_deref() == Some(user_id) {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
        }
        self.sent.lock().unwrap().push(user_id.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn a_hung_disconnect_notice_is_cut_off_at_the_send_budget() {
    let _file = file_lock().lock().await;
    let hanging = Arc::new(HangingNotifier::default());
    let notices = SubscriberNotifier {
        sender: hanging.clone(),
        send_budget: std::time::Duration::from_secs(1),
    };
    let Some(s) = start_with(None, Some(notices)).await else {
        return;
    };
    let f = fixture("cdeauthhang");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let (sub_a, sub_b) = (format!("{}_a", f.subscriber), format!("{}_b", f.subscriber));
    let end = "2027-01-15T00:00:00Z";
    let a = sub_row(
        &s.pool,
        &f,
        &sub_a,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        end,
    )
    .await;
    let b = sub_row(
        &s.pool,
        &f,
        &sub_b,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        end,
    )
    .await;
    *hanging.hang.lock().unwrap() = Some(sub_a.clone());
    let event = new_id("evt_deauth_hang");
    let deliver = || {
        send_connect_event(
            &s,
            &acct,
            &event,
            "account.application.deauthorized",
            application_object(),
        )
    };

    let started = std::time::Instant::now();
    assert_eq!(deliver().await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the hung send held the delivery for {:?}",
        started.elapsed()
    );
    assert!(!notice_sent(&s.pool, a).await, "left for the retry");
    assert!(
        !notice_sent(&s.pool, b).await,
        "not started past the budget"
    );

    // The homeserver answers again: the redelivery sends both, once each.
    *hanging.hang.lock().unwrap() = None;
    assert_eq!(deliver().await, StatusCode::OK);
    let mut sent = hanging.sent.lock().unwrap().clone();
    sent.sort();
    assert_eq!(sent, vec![sub_a, sub_b]);
    assert!(notice_sent(&s.pool, a).await && notice_sent(&s.pool, b).await);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_without_a_notifier_still_marks_rows() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cdeauthnone");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = sub_row_on(&s.pool, &f, tier, &new_id("sub"), Some(&acct)).await;
    let event = new_id("evt_deauth_none");

    let status = send_connect_event(
        &s,
        &acct,
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(notice_sent(&s.pool, id).await);
    assert!(profile_cols(&s.pool, &f).await.5, "deauthorized");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_on_the_platform_endpoint_is_ignored() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("cdeauthplat");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = sub_row_on(&s.pool, &f, tier, &new_id("sub"), Some(&acct)).await;
    let event = new_id("evt_deauth_platform");

    // Signed with the platform secret, naming the creator's account.
    let status = post_event(
        &s,
        "/stripe",
        WEBHOOK_SECRET,
        Some(&acct),
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    let (.., complete, deauthorized) = profile_cols(&s.pool, &f).await;
    assert!(complete);
    assert!(!deauthorized);
    assert!(!notice_sent(&s.pool, id).await);
    assert!(notifier.sent.lock().unwrap().is_empty());
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_pending_account_leaves_the_current_one_working() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cdeauthpend");
    let current = new_id("acct_cur");
    let pending = new_id("acct_pend");
    creator_profile(
        &s.pool,
        &f,
        Some(&current),
        Some("destination"),
        Some((&pending, "direct")),
    )
    .await;
    let event = new_id("evt_deauth_pending");

    let status = send_connect_event(
        &s,
        &pending,
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (account, _, pending_now, pending_mode, complete, deauthorized) =
        profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(current.as_str()));
    assert!(complete, "the current account still takes payments");
    assert!(!deauthorized);
    assert!(
        pending_now.is_none(),
        "the revoked pending account is dropped"
    );
    assert!(pending_mode.is_none());
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_old_account_still_notifies_its_subscribers() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("cdeauthold");
    // The creator moved to a new account; a subscription stays on the old one.
    let current = direct_creator(&s, &f).await;
    let old = new_id("acct_old");
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = sub_row(
        &s.pool,
        &f,
        &f.subscriber,
        tier,
        "active",
        &new_id("sub"),
        Some(&old),
        "2027-02-02T12:00:00Z",
    )
    .await;
    let event = new_id("evt_deauth_old");

    let status = send_connect_event(
        &s,
        &old,
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        notifier.sent.lock().unwrap().clone(),
        vec![(
            f.subscriber.clone(),
            disconnect_text("Creator", "2027-02-02")
        )]
    );
    assert!(notice_sent(&s.pool, id).await);
    let (account, .., complete, deauthorized) = profile_cols(&s.pool, &f).await;
    assert_eq!(account.as_deref(), Some(current.as_str()));
    assert!(complete, "the current account is untouched");
    assert!(!deauthorized);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn deauthorized_unknown_account_is_a_logged_no_op() {
    let _file = file_lock().lock().await;
    let _logs = captured_logs();
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let unknown = new_id("acct_nobody");
    let event = new_id("evt_deauth_unknown");
    let status = send_connect_event(
        &s,
        &unknown,
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    assert!(notifier.sent.lock().unwrap().is_empty());
    assert!(logged(&["WARN", NOT_OWNER, &event, &unknown]));
    sqlx::query("DELETE FROM mm_webhook_log WHERE stripe_event_id = $1")
        .bind(&event)
        .execute(&s.pool)
        .await
        .ok();
}

#[tokio::test]
async fn deauthorized_creator_refuses_new_tips() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("cdeauthtip");
    let acct = direct_creator(&s, &f).await;
    let stream = host_stream(&s, &f).await;
    let tip = json!({ "stream_id": stream, "amount_cents": 500, "payment_provider": "stripe" });

    let (status, body) = post_as(&s, &f.subscriber, "/donations", tip.clone()).await;
    assert_eq!(status, StatusCode::OK, "tips work before: {body}");
    let event = new_id("evt_deauth_tip");
    let status = send_connect_event(
        &s,
        &acct,
        &event,
        "account.application.deauthorized",
        application_object(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = post_as(&s, &f.subscriber, "/donations", tip).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(
        body.to_string().contains("MM_CREATOR_NOT_ONBOARDED"),
        "{body}"
    );
    drop_stream(&s, &stream).await;
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn late_account_updated_does_not_undo_a_disconnect() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cdeauthlate");
    let acct = direct_creator(&s, &f).await;
    let deauth = new_id("evt_deauth_late");
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &deauth,
            "account.application.deauthorized",
            application_object(),
        )
        .await,
        StatusCode::OK
    );

    // Stripe does not order deliveries: an earlier account.updated arrives now.
    let late = new_id("evt_acct_late");
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &late,
            "account.updated",
            account_object(&acct, true),
        )
        .await,
        StatusCode::OK
    );
    let (.., complete, deauthorized) = profile_cols(&s.pool, &f).await;
    assert!(!complete, "still not onboarded");
    assert!(deauthorized);
    cleanup(&s.pool, &f, &[&deauth, &late]).await;
}

// ---- A disconnected creator's subscriptions --------------------------------

/// Deliver `account.application.deauthorized` for `acct` to the Connect endpoint.
async fn deauthorize(s: &Server, acct: &str) -> String {
    let event = new_id("evt_deauth");
    assert_eq!(
        send_connect_event(
            s,
            acct,
            &event,
            "account.application.deauthorized",
            application_object(),
        )
        .await,
        StatusCode::OK
    );
    event
}

/// The (method, path) of every stub request so far.
fn stub_calls(stub: &StubStripeApi) -> Vec<(String, String)> {
    stub.requests()
        .into_iter()
        .map(|(m, p, _)| (m, p))
        .collect()
}

#[tokio::test]
async fn disconnected_subscription_ends_at_period_end_and_the_subscriber_can_return() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(Some(&stub), Some(SubscriberNotifier::new(notifier.clone()))).await
    else {
        return;
    };
    let f = fixture("dcend");
    let acct = direct_creator(&s, &f).await;
    let t1 = tier_at(&s.pool, &f, 1, "Gold").await;
    let t2 = tier_at(&s.pool, &f, 2, "Platinum").await;
    put_tier_price(&s.pool, t1, Some(&acct), "price_dc_gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, t1, &sub, Some(&acct)).await;
    // Stripe still answers for it, so any call that slipped through would succeed.
    stub.put_subscription_in(
        Some(&acct),
        &sub,
        "active",
        false,
        period_end(),
        "price_dc_gold",
    );

    let mut events = vec![deauthorize(&s, &acct).await];
    assert_eq!(
        notifier.sent.lock().unwrap().len(),
        1,
        "the subscriber is told"
    );
    assert!(notice_sent(&s.pool, id).await);
    let (status, _, pending_cancel, _) = row_state(&s.pool, id).await;
    assert_eq!(status, "active", "access runs to the period end");
    assert!(pending_cancel, "the row ends at its period end");

    // No Stripe call about it from here on: the account is gone for us.
    let before = stub_calls(&stub);
    assert_eq!(
        cancel_sub(&s, &f.subscriber, id).await,
        StatusCode::NO_CONTENT
    );
    let (status, body) = post_as(
        &s,
        &f.subscriber,
        &format!("/subscriptions/{id}/resume"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
    assert_eq!(
        body["message"],
        "This creator's payments are disconnected; the subscription can't be resumed"
    );
    let (status, body) = change_tier(&s, &f.subscriber, id, t2).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
    assert_eq!(
        body["message"],
        "This creator's payments are disconnected; the subscription can't change tier"
    );
    // A late update or renewal from the account changes nothing either.
    let updated = new_id("evt_dc_upd");
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &updated,
            "customer.subscription.updated",
            subscription_object(&sub, "active", false),
        )
        .await,
        StatusCode::OK
    );
    let paid = new_id("evt_dc_paid");
    assert_eq!(
        send_connect_event(
            &s,
            &acct,
            &paid,
            "invoice.paid",
            invoice_object(&sub, &new_id("in"))
        )
        .await,
        StatusCode::OK
    );
    events.extend([updated, paid]);
    let (status, _, pending_cancel, invoice) = row_state(&s.pool, id).await;
    assert_eq!(status, "active");
    assert!(pending_cancel, "still ending at the period end");
    assert_eq!(invoice, None);
    assert_eq!(stub_calls(&stub), before, "no Stripe call at all");
    // The daily reconcile skips it (oldest first, so it would be checked first).
    sqlx::query("UPDATE mm_subscriptions SET updated_at = '2000-01-01' WHERE id = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .unwrap();
    let Ok(run) = mm_api::subs_reconcile::run_once(&s.state).await else {
        panic!("reconcile run failed");
    };
    sqlx::query("DELETE FROM mm_subscription_reconcile_runs WHERE id = $1")
        .bind(run)
        .execute(&s.pool)
        .await
        .ok();
    assert!(
        sub_requests(&stub, &sub).is_empty(),
        "the reconcile made no call about it"
    );

    // The period passes and the creator connects a new account.
    sqlx::query(
        "UPDATE mm_subscriptions SET current_period_end = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();
    let (status, body) = onboard(&s, &f, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (stub_acct, ..) = profile_cols(&s.pool, &f).await;
    assert_ne!(stub_acct.as_deref(), Some(acct.as_str()), "a new account");
    // The stub numbers its accounts from 1 in every test: give this one an id
    // no other test's creator has.
    let new_acct = new_id("acct_d");
    sqlx::query("UPDATE mm_creator_profiles SET stripe_account_id = $2 WHERE user_id = $1")
        .bind(&f.creator)
        .bind(&new_acct)
        .execute(&s.pool)
        .await
        .unwrap();
    let enabled = new_id("evt_dc_acct");
    assert_eq!(
        send_connect_event(
            &s,
            &new_acct,
            &enabled,
            "account.updated",
            account_object(&new_acct, true)
        )
        .await,
        StatusCode::OK
    );
    events.push(enabled);

    // The subscriber subscribes again: the ended row is reused, on the new account.
    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": t1, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subscription_id"], json!(id), "same row");
    let (status, _, pending_cancel, _) = row_state(&s.pool, id).await;
    assert_eq!(status, "incomplete");
    assert!(!pending_cancel);
    assert_eq!(
        row_account(&s.pool, id).await.as_deref(),
        Some(new_acct.as_str())
    );
    assert!(
        !notice_sent(&s.pool, id).await,
        "the new subscription is not a disconnected one"
    );

    let events: Vec<&str> = events.iter().map(String::as_str).collect();
    cleanup(&s.pool, &f, &events).await;
}

#[tokio::test]
async fn deauthorized_tells_no_one_already_cancelling_and_ends_past_due_without_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(Some(&stub), Some(SubscriberNotifier::new(notifier.clone()))).await
    else {
        return;
    };
    let f = fixture("dccanc");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let (sub_a, sub_b) = (format!("{}_a", f.subscriber), format!("{}_b", f.subscriber));
    let end = (chrono::Utc::now() + chrono::Duration::days(20)).to_rfc3339();
    // Already cancelling: its billing stops anyway, so the notice would be wrong.
    let cancelling = sub_row(
        &s.pool,
        &f,
        &sub_a,
        tier,
        "active",
        &new_id("sub"),
        Some(&acct),
        &end,
    )
    .await;
    sqlx::query("UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE id = $1")
        .bind(cancelling)
        .execute(&s.pool)
        .await
        .unwrap();
    let past_due_sub = new_id("sub");
    let past_due = sub_row(
        &s.pool,
        &f,
        &sub_b,
        tier,
        "past_due",
        &past_due_sub,
        Some(&acct),
        &end,
    )
    .await;
    stub.put_subscription_in(
        Some(&acct),
        &past_due_sub,
        "past_due",
        false,
        period_end(),
        "price_x",
    );

    let event = deauthorize(&s, &acct).await;
    let recipients: Vec<String> = notifier
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(u, _)| u.clone())
        .collect();
    assert_eq!(
        recipients,
        vec![sub_b.clone()],
        "only the past_due subscriber is told"
    );
    for id in [cancelling, past_due] {
        assert!(notice_sent(&s.pool, id).await, "both are settled");
        assert!(row_state(&s.pool, id).await.2, "both end at the period end");
    }

    // Cancelling the past_due one ends it here, with no Stripe call.
    assert_eq!(
        cancel_sub(&s, &sub_b, past_due).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(row_state(&s.pool, past_due).await.0, "cancelled");
    assert_eq!(
        cancel_sub(&s, &sub_a, cancelling).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        stub.requests().is_empty(),
        "no Stripe call: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

/// The one subscription `subscriber` has, as `GET /subscriptions` shows it.
async fn listed(s: &Server, subscriber: &str) -> Value {
    let res = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/subscriptions", s.base))
        .bearer_auth(token(subscriber))
        .send()
        .await
        .expect("list request");
    assert_eq!(res.status(), StatusCode::OK, "list answered");
    let body: Value = res.json().await.expect("list body");
    let subs = body["subscriptions"].as_array().expect("subscriptions");
    assert_eq!(subs.len(), 1, "{body}");
    subs[0].clone()
}

/// The disconnect sets the same pending cancel a subscriber's own cancel does.
/// Only `creator_payments_disconnected` tells the two apart, before the app
/// offers a resume that would be refused.
#[tokio::test]
async fn the_list_tells_a_disconnected_creator_from_a_cancel() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let (gone, stays) = (fixture("dclist_gone"), fixture("dclist_stays"));
    let gone_acct = direct_creator(&s, &gone).await;
    let stays_acct = direct_creator(&s, &stays).await;
    for (f, acct) in [(&gone, &gone_acct), (&stays, &stays_acct)] {
        let tier = tier_at(&s.pool, f, 1, "Gold").await;
        sub_row_on(&s.pool, f, tier, &new_id("sub"), Some(acct)).await;
    }
    sqlx::query(
        "UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE creator_user_id = $1",
    )
    .bind(&stays.creator)
    .execute(&s.pool)
    .await
    .unwrap();

    let event = deauthorize(&s, &gone_acct).await;

    for (f, disconnected) in [(&gone, true), (&stays, false)] {
        let sub = listed(&s, &f.subscriber).await;
        assert_eq!(sub["status"], "active", "{sub}");
        assert_eq!(sub["cancel_at_period_end"], true, "{sub}");
        assert_eq!(
            sub["creator_payments_disconnected"],
            json!(disconnected),
            "{sub}"
        );
    }
    cleanup(&s.pool, &gone, &[&event]).await;
    cleanup(&s.pool, &stays, &[]).await;
}

/// Stripe can go on charging after the access ended here, so the list still
/// says it then.
#[tokio::test]
async fn an_ended_subscription_is_still_listed_with_its_disconnected_creator() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("dclist_ended");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = sub_row_on(&s.pool, &f, tier, &new_id("sub"), Some(&acct)).await;
    let event = deauthorize(&s, &acct).await;
    sqlx::query(
        "UPDATE mm_subscriptions SET current_period_end = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();

    let sub = listed(&s, &f.subscriber).await;

    assert_eq!(sub["status"], "cancelled", "{sub}");
    assert_eq!(sub["creator_payments_disconnected"], json!(true), "{sub}");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn the_disconnect_notice_of_a_past_due_subscription_names_the_end_of_its_grace() {
    let _file = file_lock().lock().await;
    let notifier = Arc::new(RecordingNotifier::default());
    let Some(s) = start_with(None, Some(SubscriberNotifier::new(notifier.clone()))).await else {
        return;
    };
    let f = fixture("dcgrace");
    let acct = direct_creator(&s, &f).await;
    sqlx::query("UPDATE mm_creator_profiles SET display_name = 'Ada' WHERE user_id = $1")
        .bind(&f.creator)
        .execute(&s.pool)
        .await
        .unwrap();
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    // A past_due row keeps access for the grace days after its renewal
    // failed, or to its period end if that comes first.
    let past_due = |who: &'static str, failed_ago: &'static str, period_end_in: &'static str| {
        let (pool, f) = (&s.pool, &f);
        let subscriber = format!("{}_{who}", f.subscriber);
        let acct = acct.clone();
        async move {
            let id = sub_row(
                pool,
                f,
                &subscriber,
                tier,
                "past_due",
                &new_id("sub"),
                Some(&acct),
                &(chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339(),
            )
            .await;
            // The trigger sets past_due_since on a status change only, so
            // these pin both ends without touching it.
            sqlx::query(&format!(
                "UPDATE mm_subscriptions
                    SET past_due_since = now() - interval '{failed_ago}',
                        current_period_end = now() + interval '{period_end_in}'
                  WHERE id = $1"
            ))
            .bind(id)
            .execute(pool)
            .await
            .expect("pin the failure and the period end");
            let (since, period_end): (
                chrono::DateTime<chrono::Utc>,
                chrono::DateTime<chrono::Utc>,
            ) = sqlx::query_as(
                "SELECT past_due_since, current_period_end FROM mm_subscriptions WHERE id = $1",
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the row back");
            (subscriber, since, period_end)
        }
    };
    let (grace_first, since, _) = past_due("a", "1 day", "20 days").await;
    let (period_first, _, period_end) = past_due("b", "1 day", "1 hour").await;

    let event = deauthorize(&s, &acct).await;

    let day = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%d").to_string();
    let mut sent = notifier.sent.lock().unwrap().clone();
    sent.sort();
    assert_eq!(
        sent,
        vec![
            (
                grace_first,
                disconnect_text("Ada", &day(since + chrono::Duration::days(3)))
            ),
            (period_first, disconnect_text("Ada", &day(period_end))),
        ],
        "each notice names the day access really ends"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn refund_of_a_subscription_no_row_carries_cancels_only_on_the_platform() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    // The operator's own subscription whose row was since reused for a new
    // checkout: it is still ended at Stripe, so it is not billed again.
    let platform_sub = new_id("sub");
    let platform_invoice = new_id("in");
    stub.put_subscription(&platform_sub, "active", false, period_end(), "price_x");
    stub.put_invoice(&platform_invoice, &platform_sub);
    let platform_event = new_id("evt_norow_platform");
    let status = send_event(
        &s,
        &platform_event,
        "charge.refunded",
        refunded_charge(&platform_invoice),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        sub_requests(&stub, &platform_sub).contains(&("DELETE".to_string(), None)),
        "{:?}",
        sub_requests(&stub, &platform_sub)
    );

    // A creator's own subscription that MatrixMedia never sold: left alone.
    let acct = new_id("acct_d");
    let creator_sub = new_id("sub");
    let creator_invoice = new_id("in");
    stub.put_subscription_in(
        Some(&acct),
        &creator_sub,
        "active",
        false,
        period_end(),
        "price_y",
    );
    stub.put_invoice_in(Some(&acct), &creator_invoice, &creator_sub);
    let connect_event = new_id("evt_norow_connect");
    let status = send_connect_event(
        &s,
        &acct,
        &connect_event,
        "charge.refunded",
        refunded_charge(&creator_invoice),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        sub_requests(&stub, &creator_sub)
            .iter()
            .all(|(method, _)| method == "GET"),
        "{:?}",
        sub_requests(&stub, &creator_sub)
    );
    assert_eq!(stub.subscription_status(&creator_sub), "active");
    sqlx::query("DELETE FROM mm_webhook_log WHERE stripe_event_id = ANY($1)")
        .bind([platform_event.as_str(), connect_event.as_str()])
        .execute(&s.pool)
        .await
        .ok();
}

#[tokio::test]
async fn connect_event_without_an_account_is_refused() {
    let _file = file_lock().lock().await;
    let _logs = captured_logs();
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("cnoacct");
    express_creator(&s, &f, &new_id("acct_x")).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    // A platform (destination) row: the one a missing account would match.
    let session = new_id("cs_noacct");
    let id = incomplete_row(&s.pool, &f, tier, &session, None).await;
    let event = new_id("evt_noacct");

    let status = post_event(
        &s,
        "/stripe/connect",
        CONNECT_WEBHOOK_SECRET,
        None,
        &event,
        "checkout.session.completed",
        subscription_checkout(&session, &new_id("sub"), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(row_state(&s.pool, id).await.0, "incomplete");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    assert!(logged(&["WARN", NOT_OWNER, &event]));
    cleanup(&s.pool, &f, &[&event]).await;
}

// ---------------------------------------------------------------------------
// The account a reused subscription row records
// ---------------------------------------------------------------------------

/// The fixture subscriber's cancelled row on `account`, ready for reuse.
async fn ended_row(pool: &PgPool, f: &Fixture, tier: Uuid, account: Option<&str>) -> Uuid {
    let end = (chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339();
    sub_row(
        pool,
        f,
        &f.subscriber,
        tier,
        "cancelled",
        &new_id("sub"),
        account,
        &end,
    )
    .await
}

async fn row_account(pool: &PgPool, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT stripe_account_id FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("row account")
}

#[tokio::test]
async fn reused_platform_row_takes_the_direct_account() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("creusedir");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = ended_row(&s.pool, &f, tier, None).await;

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": tier, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["subscription_id"],
        json!(id.to_string()),
        "the row is reused"
    );
    assert_eq!(
        row_account(&s.pool, id).await.as_deref(),
        Some(acct.as_str())
    );
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn reused_direct_row_goes_back_to_the_platform() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("creusedest");
    express_creator(&s, &f, &new_id("acct_x")).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let id = ended_row(&s.pool, &f, tier, Some(&new_id("acct_was_direct"))).await;

    let (status, body) = post_as(
        &s,
        &f.subscriber,
        "/subscriptions",
        json!({ "tier_id": tier, "room_id": f.room }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["subscription_id"],
        json!(id.to_string()),
        "the row is reused"
    );
    assert_eq!(row_account(&s.pool, id).await, None);
    cleanup(&s.pool, &f, &[]).await;
}

// ---------------------------------------------------------------------------
// GET /creator/profile: Stripe status
// ---------------------------------------------------------------------------

/// GET /creator/profile as the fixture's creator.
async fn get_profile(s: &Server, f: &Fixture) -> Value {
    let res = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/creator/profile", s.base))
        .bearer_auth(token(&f.creator))
        .send()
        .await
        .expect("profile request");
    assert_eq!(res.status(), StatusCode::OK);
    res.json().await.expect("profile json")
}

fn tax_settings_reads(stub: &StubStripeApi) -> usize {
    stub.requests()
        .into_iter()
        .filter(|(m, p, _)| m == "GET" && p == "/v1/tax/settings")
        .count()
}

#[tokio::test]
async fn profile_reports_stripe_status() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("pstat");
    let acct = direct_creator(&s, &f).await;
    stub.set_tax_settings(Some(&acct), "active", Some("exclusive"));

    let body = get_profile(&s, &f).await;
    assert_eq!(body["server_mode"], json!("direct"));
    assert_eq!(
        body["stripe"],
        json!({
            "connected": true,
            "mode": "direct",
            "charges_enabled": true,
            "tax_collection_active": true,
            "reconnect_pending": false,
            "disconnected": false,
        })
    );
    assert_eq!(tax_settings_reads(&stub), 1, "one tax read per load");

    stub.set_tax_settings(Some(&acct), "pending", None);
    let body = get_profile(&s, &f).await;
    assert_eq!(body["stripe"]["tax_collection_active"], json!(false));
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn profile_stripe_status_for_destination_pending_and_unconnected() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };

    // Destination creator with a reconnect in progress: no Stripe call.
    let f = fixture("pdest");
    creator_profile(
        &s.pool,
        &f,
        Some(&new_id("acct_e")),
        Some("destination"),
        Some((&new_id("acct_new"), "direct")),
    )
    .await;
    let body = get_profile(&s, &f).await;
    assert_eq!(
        body["stripe"],
        json!({
            "connected": true,
            "mode": "destination",
            "charges_enabled": true,
            "tax_collection_active": false,
            "reconnect_pending": true,
            "disconnected": false,
        })
    );
    cleanup(&s.pool, &f, &[]).await;

    // No account at all.
    let f2 = fixture("pnone");
    creator_profile(&s.pool, &f2, None, None, None).await;
    let body = get_profile(&s, &f2).await;
    assert_eq!(
        body["stripe"],
        json!({
            "connected": false,
            "mode": null,
            "charges_enabled": false,
            "tax_collection_active": false,
            "reconnect_pending": false,
            "disconnected": false,
        })
    );
    cleanup(&s.pool, &f2, &[]).await;

    // Deauthorized direct creator: not connected, disconnected, no tax read.
    let f3 = fixture("pdeau");
    let _acct = direct_creator(&s, &f3).await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_deauthorized_at = now() WHERE user_id = $1")
        .bind(&f3.creator)
        .execute(&s.pool)
        .await
        .unwrap();
    let body = get_profile(&s, &f3).await;
    assert_eq!(body["stripe"]["connected"], json!(false));
    assert_eq!(body["stripe"]["mode"], json!(null));
    assert_eq!(body["stripe"]["disconnected"], json!(true));
    assert_eq!(body["stripe"]["tax_collection_active"], json!(false));
    assert_eq!(tax_settings_reads(&stub), 0, "no Stripe call for these");
    cleanup(&s.pool, &f3, &[]).await;
}

#[tokio::test]
async fn profile_answers_when_the_tax_read_stalls() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("pslow");
    let acct = direct_creator(&s, &f).await;
    stub.set_tax_settings(Some(&acct), "active", Some("exclusive"));
    stub.delay_next(8_000);

    let started = std::time::Instant::now();
    let body = get_profile(&s, &f).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(6),
        "profile waited {:?} for Stripe",
        started.elapsed()
    );
    assert_eq!(body["stripe"]["tax_collection_active"], json!(false));
    assert_eq!(body["stripe"]["mode"], json!("direct"));
    cleanup(&s.pool, &f, &[]).await;
}

#[tokio::test]
async fn direct_older_invoice_paid_keeps_the_newer_receipt() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("late_paid");
    let acct = direct_creator(&s, &f).await;
    let tier = tier_at(&s.pool, &f, 1, "Gold").await;
    let sub = new_id("sub");
    let id = sub_row_on(&s.pool, &f, tier, &sub, Some(&acct)).await;
    let in_old = new_id("in_old");
    let in_new = new_id("in_new");
    // The subscription renewed on the creator's account: the new invoice is
    // Stripe's latest.
    stub.put_subscription_in(Some(&acct), &sub, "active", false, period_end(), "price_x");
    stub.set_latest_invoice(&sub, &in_new);

    let newer = new_id("evt_late_new");
    let status = send_connect_event(
        &s,
        &acct,
        &newer,
        "invoice.paid",
        invoice_object(&sub, &in_new),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        receipt(&s.pool, id).await,
        (Some(in_new.clone()), Some(invoice_url(&in_new))),
        "the latest invoice is the receipt"
    );

    // A retry of the previous period's invoice.paid arrives late.
    let older = new_id("evt_late_old");
    let status = send_connect_event(
        &s,
        &acct,
        &older,
        "invoice.paid",
        invoice_object(&sub, &in_old),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "an older invoice is acknowledged");
    assert_eq!(
        log_rows(&s.pool, &older).await,
        1,
        "and recorded as handled"
    );
    assert_eq!(
        receipt(&s.pool, id).await,
        (Some(in_new.clone()), Some(invoice_url(&in_new))),
        "the older invoice does not replace the newer receipt"
    );
    assert!(
        sub_requests(&stub, &sub)
            .iter()
            .all(|(_, account)| account.as_deref() == Some(acct.as_str())),
        "Stripe was asked on the creator's account: {:?}",
        sub_requests(&stub, &sub)
    );

    // The refund of the newest payment still resolves through the receipt.
    let refund = new_id("evt_late_refund");
    let status = send_connect_event(
        &s,
        &acct,
        &refund,
        "charge.refunded",
        refunded_charge(&in_new),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(row_state(&s.pool, id).await.0, "cancelled");
    assert_eq!(stub.subscription_status(&sub), "canceled");
    cleanup(&s.pool, &f, &[&newer, &older, &refund]).await;
}
