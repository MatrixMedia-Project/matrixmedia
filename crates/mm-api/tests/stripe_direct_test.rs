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
    let signup_pool = db.pool().clone();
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
        pg_pool: Some(pool.clone()),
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
        signup_pool,
        announcement_cache: Arc::new(moka::future::Cache::builder().max_capacity(1).build()),
        feed_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(60),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        // Built as startup.rs builds it: the 60 s TTL is what makes a stale entry visible.
        permissions_cache: Arc::new(tier_gate::new_permissions_cache()),
        trending_engine: None,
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

/// POST a Stripe event with id `event_id` to the webhook, signed the way
/// Stripe signs it, and return the status it answered.
async fn send_event(s: &Server, event_id: &str, event_type: &str, object: Value) -> StatusCode {
    let now = chrono::Utc::now().timestamp();
    let payload = json!({
        "id": event_id,
        "object": "event",
        "api_version": "2024-11-20.acacia",
        "created": now,
        "data": { "object": object },
        "livemode": false,
        "pending_webhooks": 0,
        "request": { "id": null, "idempotency_key": null },
        "type": event_type,
    })
    .to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(format!("{now}.{payload}").as_bytes());
    let signature = format!("t={now},v1={}", hex::encode(mac.finalize().into_bytes()));

    reqwest::Client::new()
        .post(format!("{}/_mm/webhooks/stripe", s.base))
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

// ---- Task 3: checkout in direct mode ------------------------------------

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
    assert_eq!(
        send_event(&s, &event, "customer.subscription.updated", object.clone()).await,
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
        send_event(&s, &event2, "customer.subscription.updated", object).await,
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
