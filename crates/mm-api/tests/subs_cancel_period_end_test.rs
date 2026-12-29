//! A subscriber's cancel (`DELETE /subscriptions/{id}`).
//!
//! An `active` subscription keeps its access to the end of the period
//! already paid: Stripe is told to cancel at period end and the row records
//! the pending cancel; a second cancel changes nothing. An `active` one that
//! Stripe has already ended (404, or `canceled`) ends at once locally. A
//! `past_due` one ends at once, at Stripe and locally, and an `incomplete`
//! one (never paid) ends at once after its checkout is closed at Stripe (a
//! session Stripe no longer has counts as closed). When Stripe fails, the
//! answer is 402 and the row is unchanged. A real AppState + Postgres and a
//! stub Stripe API; skipped without `MM_DATABASE_URL` like the other DB
//! tests.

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
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::metrics::Metrics;
use mm_core::permissions::TierPermissions;
use mm_db::PgDatabase;
use mm_db::test_support::require_or_try_pool;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;
use stub_stripe_api::StubStripeApi;

const WEBHOOK_SECRET: &str = "whsec_test_0123456789abcdef0123456789abcdef";
const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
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
    config.monetization.webhook_signing_secret = WEBHOOK_SECRET.into();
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
        payment_registry: None,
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
        subscriber_notifier: None,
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
        creator: format!("@cp_creator_{tag}_{n}:s"),
        subscriber: format!("@cp_viewer_{tag}_{n}:s"),
        room: format!("!cp_{tag}_{n}:s"),
    }
}

/// Drops the fixture's subscriptions and tiers.
async fn cleanup(pool: &PgPool, f: &Fixture) {
    sqlx::query("DELETE FROM mm_subscriptions WHERE creator_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup subs");
    sqlx::query("DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup tiers");
}

/// A paid tier whose permissions include `can_watch_recordings` and
/// `can_join_live`, scoped to the fixture's room.
async fn paid_tier(pool: &PgPool, f: &Fixture) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, 1, 'Supporter', 500, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.room)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("create paid tier")
}

/// A row in `status` in the fixture's room, keyed to Stripe by `stripe_id`,
/// tagged `is_mock` or not, with its period ending in 20 days.
async fn subscription(
    pool: &PgPool,
    f: &Fixture,
    tier_id: Uuid,
    status: &str,
    stripe_id: &str,
    is_mock: bool,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, is_mock)
         VALUES ($1, $2, $3, $4, $5, $6, now() + interval '20 days', $7)
         RETURNING id",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier_id)
    .bind(status)
    .bind(stripe_id)
    .bind(is_mock)
    .fetch_one(pool)
    .await
    .expect("create subscription")
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    status: String,
    cancel_at_period_end: bool,
    cancelled_at: Option<chrono::DateTime<chrono::Utc>>,
}

async fn row(pool: &PgPool, id: Uuid) -> Row {
    sqlx::query_as(
        "SELECT status, cancel_at_period_end, cancelled_at FROM mm_subscriptions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("subscription row")
}

/// The gate's answer for the fixture's subscriber in its room, through the
/// cache, as handlers read it.
async fn perms(s: &Server, f: &Fixture) -> TierPermissions {
    tier_gate::effective_permissions(&s.state, &f.subscriber, &f.creator, &f.room)
        .await
        .ok()
        .expect("effective_permissions")
}

fn assert_paid(p: &TierPermissions, when: &str) {
    assert!(p.can_watch_recordings, "{when}: can_watch_recordings");
    assert!(p.can_join_live, "{when}: can_join_live");
}

fn assert_unpaid(p: &TierPermissions, when: &str) {
    assert!(!p.can_watch_recordings, "{when}: can_watch_recordings");
    assert!(!p.can_join_live, "{when}: can_join_live");
}

/// The subscriber's `DELETE /subscriptions/{id}`: its status and body.
async fn cancel(s: &Server, f: &Fixture, id: Uuid) -> (StatusCode, Value) {
    let (token, _) = mm_core::auth::issue_session_token(&f.subscriber, JWT_KEY).unwrap();
    let res = reqwest::Client::new()
        .delete(format!("{}/_mm/client/v1/subscriptions/{id}", s.base))
        .bearer_auth(token)
        .send()
        .await
        .expect("cancel request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// A Stripe-shaped id unique to this run: `<prefix>_<uuid>`.
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn period_end() -> i64 {
    chrono::Utc::now().timestamp() + 20 * 86400
}

/// How many `method` requests the stub saw for subscription `id`.
fn stub_calls(stub: &StubStripeApi, method: &str, id: &str) -> usize {
    let path = format!("/v1/subscriptions/{id}");
    stub.requests()
        .iter()
        .filter(|(m, p, _)| m == method && *p == path)
        .count()
}

#[tokio::test]
async fn cancel_sets_pending_at_stripe_and_keeps_access() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("pending");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_c = new_id("sub_test");
    stub.put_subscription(&sub_c, "active", false, period_end(), &new_id("price_test"));
    let id = subscription(&s.pool, &f, tier, "active", &sub_c, false).await;
    assert_paid(&perms(&s, &f).await, "while subscribed");

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "cancel accepted: {body}");
    let path = format!("/v1/subscriptions/{sub_c}");
    assert!(
        stub.requests().iter().any(|(m, p, form)| m == "POST"
            && *p == path
            && form.contains("cancel_at_period_end=true")),
        "Stripe was told to cancel at period end: {:?}",
        stub.requests()
    );
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "active", "the paid period goes on");
    assert!(after.cancel_at_period_end, "the cancel is pending");
    assert_eq!(after.cancelled_at, None);
    assert_paid(&perms(&s, &f).await, "right after the cancel");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn second_cancel_is_a_no_op() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("twice");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_c = new_id("sub_test");
    stub.put_subscription(&sub_c, "active", false, period_end(), &new_id("price_test"));
    let id = subscription(&s.pool, &f, tier, "active", &sub_c, false).await;

    let (first, body) = cancel(&s, &f, id).await;
    assert_eq!(first, StatusCode::NO_CONTENT, "first cancel: {body}");
    let (second, body) = cancel(&s, &f, id).await;
    assert_eq!(second, StatusCode::NO_CONTENT, "second cancel: {body}");

    assert_eq!(
        stub_calls(&stub, "POST", &sub_c),
        1,
        "Stripe was told once: {:?}",
        stub.requests()
    );
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "active");
    assert!(after.cancel_at_period_end);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_changes_nothing_when_stripe_fails() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("fails");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_c = new_id("sub_test");
    stub.put_subscription(&sub_c, "active", false, period_end(), &new_id("price_test"));
    let id = subscription(&s.pool, &f, tier, "active", &sub_c, false).await;

    // The read of Stripe's state fails, then the update fails.
    for method in ["GET", "POST"] {
        stub.fail_next_on(method, 1);

        let (code, body) = cancel(&s, &f, id).await;

        assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{method} fails: {body}");
        assert_eq!(body["error"], "MM_PAYMENT_FAILED", "{method} fails: {body}");
        let after = row(&s.pool, id).await;
        assert_eq!(after.status, "active", "{method} fails");
        assert!(
            !after.cancel_at_period_end,
            "{method} fails: no pending cancel recorded"
        );
        assert_eq!(after.cancelled_at, None, "{method} fails");
    }
    assert_eq!(
        stub_calls(&stub, "POST", &sub_c),
        1,
        "the update was tried once, after the read passed: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_active_row_already_canceled_at_stripe_ends_it_locally() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("ended_at_stripe");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_e = new_id("sub_test");
    stub.put_subscription(
        &sub_e,
        "canceled",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "active", &sub_e, false).await;
    assert_paid(&perms(&s, &f).await, "while the row says active");

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "cancelled", "Stripe already ended it");
    assert!(after.cancelled_at.is_some());
    assert!(!after.cancel_at_period_end);
    assert_eq!(
        stub_calls(&stub, "POST", &sub_e),
        0,
        "nothing to update at Stripe: {:?}",
        stub.requests()
    );
    assert_unpaid(&perms(&s, &f).await, "right after the cancel");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_active_row_stripe_no_longer_has_ends_it_locally() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("gone");
    let tier = paid_tier(&s.pool, &f).await;
    // The stub has no such subscription: every call for it is a 404.
    let sub_g = new_id("sub_test");
    let id = subscription(&s.pool, &f, tier, "active", &sub_g, false).await;
    assert_paid(&perms(&s, &f).await, "while the row says active");

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "cancelled", "Stripe no longer has it");
    assert!(after.cancelled_at.is_some());
    assert_eq!(
        stub_calls(&stub, "POST", &sub_g),
        0,
        "nothing to update at Stripe: {:?}",
        stub.requests()
    );
    assert_unpaid(&perms(&s, &f).await, "right after the cancel");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_past_due_ends_at_once_and_at_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("past_due");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_p = new_id("sub_test");
    stub.put_subscription(
        &sub_p,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &sub_p, false).await;

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(row(&s.pool, id).await.status, "cancelled");
    assert_eq!(
        stub.subscription_status(&sub_p),
        "canceled",
        "billing stopped at Stripe"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_incomplete_ends_at_once() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("incomplete");
    let tier = paid_tier(&s.pool, &f).await;
    // A session Stripe does not have (404): nothing is left to pay.
    let session = new_id("cs_test");
    let id = subscription(&s.pool, &f, tier, "incomplete", &session, false).await;

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(row(&s.pool, id).await.status, "cancelled");
    let asked: Vec<(String, String)> = stub
        .requests()
        .into_iter()
        .map(|(m, p, _)| (m, p))
        .collect();
    assert_eq!(
        asked,
        [(
            "POST".to_string(),
            format!("/v1/checkout/sessions/{session}/expire")
        )],
        "only the checkout is closed at Stripe"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_mock_row_sets_pending_locally() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("mock");
    let tier = paid_tier(&s.pool, &f).await;
    let id = subscription(&s.pool, &f, tier, "active", &new_id("mock"), true).await;

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "active");
    assert!(after.cancel_at_period_end);
    assert_eq!(after.cancelled_at, None);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_past_due_already_canceled_at_stripe_skips_the_delete() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("gone_at_stripe");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_x = new_id("sub_test");
    stub.put_subscription(
        &sub_x,
        "canceled",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &sub_x, false).await;

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(row(&s.pool, id).await.status, "cancelled");
    assert_eq!(stub_calls(&stub, "GET", &sub_x), 1, "Stripe was asked");
    assert_eq!(
        stub_calls(&stub, "DELETE", &sub_x),
        0,
        "nothing left to cancel at Stripe: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_past_due_changes_nothing_when_the_stripe_delete_fails() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("delete_fails");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_y = new_id("sub_test");
    stub.put_subscription(
        &sub_y,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &sub_y, false).await;
    stub.fail_next_on("DELETE", 1);

    let (code, body) = cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"], "MM_PAYMENT_FAILED", "{body}");
    assert_eq!(
        stub_calls(&stub, "DELETE", &sub_y),
        1,
        "the cancel was tried"
    );
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "past_due", "the row is unchanged");
    assert_eq!(after.cancelled_at, None);
    assert_eq!(stub.subscription_status(&sub_y), "past_due");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn another_user_cannot_end_a_lapsed_pending_cancel() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("stranger");
    let tier = paid_tier(&s.pool, &f).await;
    // The subscriber's pending cancel, whose period ended a minute ago.
    let id = subscription(&s.pool, &f, tier, "active", &new_id("sub_test"), false).await;
    sqlx::query(
        "UPDATE mm_subscriptions
         SET cancel_at_period_end = true, current_period_end = now() - interval '1 minute'
         WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();
    let stranger = format!("@cp_stranger_{}:s", Uuid::new_v4().simple());
    let (token, _) = mm_core::auth::issue_session_token(&stranger, JWT_KEY).unwrap();
    let url = format!("{}/_mm/client/v1/subscriptions/{id}", s.base);
    let client = reqwest::Client::new();

    // The ownership refusal is `MM_FORBIDDEN`, which the API answers with
    // HTTP 401 (`error.rs` maps `ErrorCode::Forbidden` there).
    for (route, req) in [
        ("cancel", client.delete(&url)),
        ("resume", client.post(format!("{url}/resume"))),
    ] {
        let res = req.bearer_auth(&token).send().await.expect("request");
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{route} by another user: {body}"
        );
        assert_eq!(body["error"], "MM_FORBIDDEN", "{route}: {body}");
        assert_eq!(body["message"], "Not your subscription", "{route}: {body}");
    }

    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "active", "only the owner's request ends it");
    assert!(after.cancel_at_period_end);
    assert_eq!(after.cancelled_at, None);
    cleanup(&s.pool, &f).await;
}

/// Cancels the fixture's `past_due` row while, inside the window the slow
/// Stripe call opens, `meanwhile` changes the row by SQL (as a webhook
/// would). Returns the cancel's status and body.
async fn cancel_while_changed(
    s: &Server,
    f: &Fixture,
    stub: &StubStripeApi,
    id: Uuid,
    meanwhile: &str,
) -> (StatusCode, Value) {
    // The retrieve before the Stripe cancel answers after 500 ms.
    stub.delay_next(500);
    let change = async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        sqlx::query(meanwhile)
            .bind(id)
            .execute(&s.pool)
            .await
            .expect("change the row meanwhile");
    };
    let (answer, ()) = tokio::join!(cancel(s, f, id), change);
    answer
}

#[tokio::test]
async fn cancel_past_due_that_was_settled_meanwhile_answers_400_and_keeps_it_active() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("settled_meanwhile");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_s = new_id("sub_test");
    stub.put_subscription(
        &sub_s,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &sub_s, false).await;

    let (code, body) = cancel_while_changed(
        &s,
        &f,
        &stub,
        id,
        "UPDATE mm_subscriptions SET status = 'active' WHERE id = $1",
    )
    .await;

    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "active", "the settled row is not cancelled");
    assert_eq!(after.cancelled_at, None);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_past_due_that_was_cancelled_meanwhile_answers_204_and_keeps_cancelled_at() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("cancelled_meanwhile");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_s = new_id("sub_test");
    stub.put_subscription(
        &sub_s,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &sub_s, false).await;

    let (code, body) = cancel_while_changed(
        &s,
        &f,
        &stub,
        id,
        "UPDATE mm_subscriptions
         SET status = 'cancelled', cancelled_at = '2026-01-01T00:00:00Z'
         WHERE id = $1",
    )
    .await;

    assert_eq!(code, StatusCode::NO_CONTENT, "already ended: {body}");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "cancelled");
    let ended: chrono::DateTime<chrono::Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    assert_eq!(
        after.cancelled_at,
        Some(ended),
        "the first end's time is kept"
    );
    cleanup(&s.pool, &f).await;
}

/// Marks the row a pending cancel whose period ended an hour ago.
async fn lapse(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE mm_subscriptions
         SET cancel_at_period_end = true, current_period_end = now() - interval '1 hour'
         WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("lapse the row");
}

async fn period_end_of(pool: &PgPool, id: Uuid) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar("SELECT current_period_end FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("period end")
}

/// The subscriber's `GET /subscriptions` body.
async fn list(s: &Server, subscriber: &str) -> Value {
    let (token, _) = mm_core::auth::issue_session_token(subscriber, JWT_KEY).unwrap();
    let res = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/subscriptions", s.base))
        .bearer_auth(token)
        .send()
        .await
        .expect("list request");
    assert_eq!(res.status(), StatusCode::OK, "list answered");
    res.json().await.expect("list body")
}

#[tokio::test]
async fn the_sweep_ends_every_lapsed_pending_cancel() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let (f1, f2, f3) = (fixture("sweep1"), fixture("sweep2"), fixture("sweep3"));
    let (t1, t2, t3) = (
        paid_tier(&s.pool, &f1).await,
        paid_tier(&s.pool, &f2).await,
        paid_tier(&s.pool, &f3).await,
    );
    let mock = subscription(&s.pool, &f1, t1, "active", &new_id("mock"), true).await;
    let real = subscription(&s.pool, &f2, t2, "active", &new_id("sub_test"), false).await;
    let not_due = subscription(&s.pool, &f3, t3, "active", &new_id("mock"), true).await;
    lapse(&s.pool, mock).await;
    lapse(&s.pool, real).await;
    // Pending, but its period still has 20 days to run.
    sqlx::query("UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE id = $1")
        .bind(not_due)
        .execute(&s.pool)
        .await
        .unwrap();

    // Scoped to one subscriber: only that subscriber's row ends.
    let ended =
        mm_api::monetization::end_lapsed_cancellations(&s.state, &s.pool, Some(&f1.subscriber))
            .await
            .expect("scoped sweep");
    assert_eq!(ended, 1, "only the named subscriber's row");
    assert_eq!(row(&s.pool, mock).await.status, "cancelled");
    assert_eq!(
        row(&s.pool, real).await.status,
        "active",
        "others wait for the full sweep"
    );

    // The full sweep takes the rest. Other tests' rows may be lapsed too, so
    // the count is a floor; the rows' states are the exact check.
    let ended = mm_api::monetization::end_lapsed_cancellations(&s.state, &s.pool, None)
        .await
        .expect("sweep");
    assert!(ended >= 1, "the real row ended: {ended}");
    for (id, name) in [(mock, "mock"), (real, "real")] {
        let r = row(&s.pool, id).await;
        assert_eq!(r.status, "cancelled", "{name} row");
        assert_eq!(
            r.cancelled_at,
            Some(period_end_of(&s.pool, id).await),
            "{name}: cancelled as of its period end"
        );
    }
    let r = row(&s.pool, not_due).await;
    assert_eq!(
        r.status, "active",
        "a pending cancel not yet due is left alone"
    );
    assert!(r.cancel_at_period_end);
    assert_eq!(r.cancelled_at, None);
    for f in [&f1, &f2, &f3] {
        cleanup(&s.pool, f).await;
    }
}

#[tokio::test]
async fn the_list_shows_a_lapsed_cancel_as_cancelled() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("list");
    let tier = paid_tier(&s.pool, &f).await;
    let id = subscription(&s.pool, &f, tier, "active", &new_id("mock"), true).await;
    lapse(&s.pool, id).await;

    let body = list(&s, &f.subscriber).await;

    let subs = body["subscriptions"].as_array().expect("subscriptions");
    assert_eq!(subs.len(), 1, "{body}");
    assert_eq!(subs[0]["status"], "cancelled", "{body}");
    assert_eq!(
        row(&s.pool, id).await.status,
        "cancelled",
        "the row itself ended"
    );
    cleanup(&s.pool, &f).await;
}

/// The one subscription `subscriber` has, as the list shows it.
async fn listed(s: &Server, subscriber: &str) -> Value {
    let body = list(s, subscriber).await;
    let subs = body["subscriptions"].as_array().expect("subscriptions");
    assert_eq!(subs.len(), 1, "{body}");
    subs[0].clone()
}

/// The point in time that `field` of a listed subscription names.
fn time_of(sub: &Value, field: &str) -> chrono::DateTime<chrono::Utc> {
    sub[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} is a time: {sub}"))
        .parse()
        .unwrap_or_else(|e| panic!("{field} is RFC 3339: {e}: {sub}"))
}

#[tokio::test]
async fn a_past_due_subscription_is_listed_as_ended_when_it_was_cancelled() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("list_past_due");
    let tier = paid_tier(&s.pool, &f).await;
    let stripe_id = new_id("sub_test");
    stub.put_subscription(
        &stripe_id,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    let id = subscription(&s.pool, &f, tier, "past_due", &stripe_id, false).await;
    let (code, body) = cancel(&s, &f, id).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "cancel accepted: {body}");

    let sub = listed(&s, &f.subscriber).await;

    assert_eq!(sub["status"], "cancelled", "{sub}");
    let ended = time_of(&sub, "cancelled_at");
    assert_eq!(Some(ended), row(&s.pool, id).await.cancelled_at);
    assert!(
        ended < time_of(&sub, "current_period_end"),
        "it ended before its period did: {sub}"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn a_lapsed_cancel_is_listed_as_ended_at_its_period_end() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("list_lapsed");
    let tier = paid_tier(&s.pool, &f).await;
    let id = subscription(&s.pool, &f, tier, "active", &new_id("mock"), true).await;
    lapse(&s.pool, id).await;

    let sub = listed(&s, &f.subscriber).await;

    assert_eq!(sub["status"], "cancelled", "{sub}");
    assert_eq!(
        time_of(&sub, "cancelled_at"),
        period_end_of(&s.pool, id).await
    );
    cleanup(&s.pool, &f).await;
}

/// A pending cancel is not an end yet, and a subscriber's own cancel is not
/// a creator's disconnect. Both fields are in the answer all the same, so an
/// app can tell "no" from a server that does not know the field.
#[tokio::test]
async fn a_pending_cancel_is_listed_as_not_ended_and_not_disconnected() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("list_pending");
    let tier = paid_tier(&s.pool, &f).await;
    let id = subscription(&s.pool, &f, tier, "active", &new_id("mock"), true).await;
    let (code, body) = cancel(&s, &f, id).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "cancel accepted: {body}");

    let sub = listed(&s, &f.subscriber).await;

    assert_eq!(sub["status"], "active", "{sub}");
    assert_eq!(sub["cancel_at_period_end"], true, "{sub}");
    assert_eq!(sub.get("cancelled_at"), Some(&Value::Null), "{sub}");
    assert_eq!(
        sub.get("creator_payments_disconnected"),
        Some(&json!(false)),
        "{sub}"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn creator_counts_skip_a_lapsed_cancel() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("counts");
    let tier = paid_tier(&s.pool, &f).await;
    // Not a sandbox row: those are in none of the creator's numbers. This server has no Stripe
    // client, so nothing but the sweep ends it either.
    let id = subscription(&s.pool, &f, tier, "active", &new_id("sub"), false).await;
    let (token, _) = mm_core::auth::issue_session_token(&f.creator, JWT_KEY).unwrap();
    let earnings = || async {
        let res = reqwest::Client::new()
            .get(format!("{}/_mm/client/v1/creator/me/earnings", s.base))
            .bearer_auth(&token)
            .send()
            .await
            .expect("earnings request");
        assert_eq!(res.status(), StatusCode::OK, "earnings answered");
        res.json::<Value>().await.expect("earnings body")
    };

    let before = earnings().await;
    assert_eq!(before["subscribers_active"], 1, "{before}");
    assert_eq!(before["mrr_cents"], 500, "{before}");

    lapse(&s.pool, id).await;
    mm_api::monetization::end_lapsed_cancellations(&s.state, &s.pool, None)
        .await
        .expect("sweep");

    let after = earnings().await;
    assert_eq!(after["subscribers_active"], 0, "{after}");
    assert_eq!(after["mrr_cents"], 0, "{after}");
    cleanup(&s.pool, &f).await;
}

/// POST a signed `customer.subscription.deleted` for `stripe_sub_id`.
async fn send_subscription_deleted(s: &Server, stripe_sub_id: &str) -> StatusCode {
    let now = chrono::Utc::now().timestamp();
    let payload = json!({
        "id": format!("evt_test_{}", Uuid::new_v4().simple()),
        "object": "event",
        "api_version": "2024-11-20.acacia",
        "created": now,
        "data": { "object": {
            "id": stripe_sub_id,
            "object": "subscription",
            "automatic_tax": { "enabled": false, "liability": null, "status": null },
            "billing_cycle_anchor": now - 3600,
            "cancel_at_period_end": true,
            "canceled_at": now,
            "created": now - 3600,
            "currency": "usd",
            "current_period_start": now - 3600,
            "current_period_end": now,
            "customer": "cus_test",
            "items": { "object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items" },
            "livemode": false,
            "metadata": {},
            "start_date": now - 3600,
            "status": "canceled",
        } },
        "livemode": false,
        "pending_webhooks": 0,
        "request": { "id": null, "idempotency_key": null },
        "type": "customer.subscription.deleted",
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

#[tokio::test]
async fn stripe_deleted_after_the_sweep_is_a_no_op() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else {
        return;
    };
    let f = fixture("deleted");
    let tier = paid_tier(&s.pool, &f).await;
    let stripe_id = new_id("sub_test");
    let id = subscription(&s.pool, &f, tier, "active", &stripe_id, false).await;
    lapse(&s.pool, id).await;
    mm_api::monetization::end_lapsed_cancellations(&s.state, &s.pool, Some(&f.subscriber))
        .await
        .expect("sweep");
    let ended = row(&s.pool, id).await;
    assert_eq!(ended.status, "cancelled");
    let at = ended.cancelled_at.expect("cancelled_at set by the sweep");
    assert_eq!(at, period_end_of(&s.pool, id).await);

    let code = send_subscription_deleted(&s, &stripe_id).await;

    assert_eq!(code, StatusCode::OK, "Stripe's event is accepted");
    let after = row(&s.pool, id).await;
    assert_eq!(after.status, "cancelled");
    assert_eq!(
        after.cancelled_at,
        Some(at),
        "cancelled_at stays the period end"
    );
    cleanup(&s.pool, &f).await;
}
