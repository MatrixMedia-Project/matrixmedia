//! Stripe webhook claim, retry and replay safety.
//!
//! An event that fails on an error that can pass answers 503 and leaves no
//! `mm_webhook_log` row, so Stripe's redelivery runs it; a failure that
//! cannot pass is recorded and answers 200. Two deliveries of one event in
//! flight run the handler once. With a Stripe client, subscription and
//! invoice events sync the row from Stripe's current subscription, not from
//! a stale payload, and a replayed donation checkout runs its side effects
//! once. Signed webhooks against a real AppState + Postgres and a stub
//! Stripe API; skipped without `MM_DATABASE_URL` like the other DB tests.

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
    start_with_homeserver(stripe, DEAD).await
}

/// `start`, with the homeserver at `homeserver_url`.
async fn start_with_homeserver(
    stripe: Option<&StubStripeApi>,
    homeserver_url: &str,
) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    ensure_migrations(&pool).await;
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let mut config = Config::default();
    config.matrix.homeserver_url = homeserver_url.into();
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

    let hs_client = HomeserverClient::new(
        homeserver_url.into(),
        String::new(),
        "@bot:example.org".into(),
    );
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
    rooms: [String; 2],
}

fn fixture(tag: &str) -> Fixture {
    let n = Uuid::new_v4().simple().to_string();
    Fixture {
        creator: format!("@wr_creator_{tag}_{n}:s"),
        subscriber: format!("@wr_viewer_{tag}_{n}:s"),
        rooms: [format!("!wr_{tag}_a_{n}:s"), format!("!wr_{tag}_b_{n}:s")],
    }
}

/// Drops the fixture's subscriptions, tiers, donations and overlay events, and
/// the `mm_webhook_log` rows of `events`.
async fn cleanup(pool: &PgPool, f: &Fixture, events: &[&str]) {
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
    sqlx::query("DELETE FROM mm_donations WHERE recipient_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup donations");
    sqlx::query("DELETE FROM mm_overlay_events WHERE creator_user_id = $1")
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("cleanup overlay events");
    sqlx::query("DELETE FROM mm_webhook_log WHERE stripe_event_id = ANY($1)")
        .bind(events)
        .execute(pool)
        .await
        .expect("cleanup webhook log");
}

/// A paid tier whose permissions include `can_watch_recordings` and `can_join_live`,
/// scoped to `room` (or creator-wide when `None`).
async fn paid_tier(pool: &PgPool, creator: &str, room: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, 1, 'Supporter', 500, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(creator)
    .bind(room)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("create paid tier")
}

/// A subscription row in `status`, keyed to Stripe by `stripe_id`.
async fn subscription(
    pool: &PgPool,
    f: &Fixture,
    room: Option<&str>,
    tier_id: Uuid,
    status: &str,
    stripe_id: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end)
         VALUES ($1, $2, $3, $4, $5, $6, now() + interval '30 days')
         RETURNING id",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(room)
    .bind(tier_id)
    .bind(status)
    .bind(stripe_id)
    .fetch_one(pool)
    .await
    .expect("create subscription")
}

/// The gate's answer for `(subscriber, room)`, through the cache, as handlers read it.
async fn perms(s: &Server, f: &Fixture, room: &str) -> TierPermissions {
    tier_gate::effective_permissions(&s.state, &f.subscriber, &f.creator, room)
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

/// POST a Stripe event under a fresh event id and expect 200. Returns the id.
async fn send_webhook(s: &Server, event_type: &str, object: Value) -> String {
    let event_id = new_event_id();
    let status = send_event(s, &event_id, event_type, object).await;
    assert_eq!(status, StatusCode::OK, "webhook accepted");
    event_id
}

fn new_event_id() -> String {
    format!("evt_test_{}", Uuid::new_v4().simple())
}

fn new_sub_id() -> String {
    format!("sub_test_{}", Uuid::new_v4().simple())
}

fn new_price_id() -> String {
    format!("price_test_{}", Uuid::new_v4().simple())
}

/// How many `mm_webhook_log` rows record `event_id`.
async fn log_rows(pool: &PgPool, event_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_webhook_log WHERE stripe_event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("count webhook log rows")
}

/// How many times the stub was asked for subscription `id`.
fn stub_gets(stub: &StubStripeApi, id: &str) -> usize {
    let path = format!("/v1/subscriptions/{id}");
    stub.requests()
        .iter()
        .filter(|(method, p, _)| method == "GET" && *p == path)
        .count()
}

struct SubRow {
    status: String,
    cancel_at_period_end: bool,
    current_period_end: chrono::DateTime<chrono::Utc>,
    last_invoice_id: Option<String>,
}

async fn sub_row(pool: &PgPool, stripe_id: &str) -> SubRow {
    let (status, cancel_at_period_end, current_period_end, last_invoice_id) =
        sqlx::query_as::<_, (String, bool, chrono::DateTime<chrono::Utc>, Option<String>)>(
            "SELECT status, cancel_at_period_end, current_period_end, last_invoice_id
             FROM mm_subscriptions WHERE stripe_subscription_id = $1",
        )
        .bind(stripe_id)
        .fetch_one(pool)
        .await
        .expect("subscription row");
    SubRow {
        status,
        cancel_at_period_end,
        current_period_end,
        last_invoice_id,
    }
}

/// A `customer.subscription.updated` object (the fields async-stripe requires).
fn subscription_updated(stripe_sub_id: &str, cancel_at_period_end: bool) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": stripe_sub_id,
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
        "status": "active",
    })
}

fn invoice(stripe_sub_id: &str, invoice_id: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": invoice_id,
        "object": "invoice",
        "amount_due": 500,
        "amount_paid": 500,
        "currency": "usd",
        "customer": "cus_test",
        "hosted_invoice_url": "https://invoice.stripe.com/i/test",
        "livemode": false,
        "status": "paid",
        "subscription": stripe_sub_id,
        "created": now,
    })
}

/// The `checkout.session.completed` object of a paid one-off (donation) checkout.
fn donation_checkout_completed(session_id: &str, payment_intent_id: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": session_id,
        "object": "checkout.session",
        "mode": "payment",
        "url": null,
        "status": "complete",
        "payment_status": "paid",
        "payment_intent": payment_intent_id,
        "subscription": null,
        "created": now,
        "expires_at": now + 1800,
        "livemode": false,
        "payment_method_types": ["card"],
        "currency": "usd",
        "metadata": {},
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

/// A tagged donation of `amount_cents` for checkout `session`, in `status`.
async fn donation(pool: &PgPool, f: &Fixture, session: &str, amount_cents: i64, status: &str) {
    sqlx::query(
        "INSERT INTO mm_donations
            (stream_id, donor_user_id, recipient_user_id, amount_cents, currency,
             tier, pin_duration_secs, stripe_session_id, status, idempotency_key)
         VALUES ($1, $2, $3, $4, 'usd', 'blue', 0, $5, $6, $7)",
    )
    .bind(format!("wr_stream_{}", Uuid::new_v4().simple()))
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(amount_cents)
    .bind(session)
    .bind(status)
    .bind(format!("wr_idem_{}", Uuid::new_v4().simple()))
    .execute(pool)
    .await
    .expect("insert donation");
}

/// The donation's `(status, stripe_payment_intent_id)`.
async fn donation_row(pool: &PgPool, session: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status, stripe_payment_intent_id FROM mm_donations WHERE stripe_session_id = $1",
    )
    .bind(session)
    .fetch_one(pool)
    .await
    .expect("donation row")
}

#[tokio::test]
async fn failed_event_answers_503_and_is_processed_on_redelivery() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("retry");
    let room = f.rooms[0].as_str();
    let tier = paid_tier(&s.pool, &f.creator, Some(room)).await;
    let sub_x = new_sub_id();
    // A past_due row past its grace: no access, and the gate caches that.
    let id = subscription(&s.pool, &f, Some(room), tier, "past_due", &sub_x).await;
    sqlx::query(
        "UPDATE mm_subscriptions
            SET current_period_end = now() - interval '10 days',
                past_due_since = now() - interval '10 days'
          WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();
    assert_unpaid(&perms(&s, &f, room).await, "past_due beyond grace");

    // Stripe says the subscription is active again, with a new period end.
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());
    stub.fail_next(1);

    let event = new_event_id();
    let object = subscription_updated(&sub_x, false);
    let status = send_event(&s, &event, "customer.subscription.updated", object.clone()).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a Stripe 500 is retried"
    );
    assert_eq!(
        log_rows(&s.pool, &event).await,
        0,
        "a failed event is not recorded"
    );
    assert_eq!(
        sub_row(&s.pool, &sub_x).await.status,
        "past_due",
        "nothing synced yet"
    );

    let status = send_event(&s, &event, "customer.subscription.updated", object).await;
    assert_eq!(status, StatusCode::OK, "the redelivery is processed");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    let row = sub_row(&s.pool, &sub_x).await;
    assert_eq!(row.status, "active");
    assert_eq!(
        row.current_period_end.timestamp(),
        period_end,
        "period end from Stripe"
    );
    assert_paid(
        &perms(&s, &f, room).await,
        "after the redelivery synced the row",
    );
    assert_eq!(
        stub_gets(&stub, &sub_x),
        2,
        "one failed and one good retrieve"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn permanent_failure_answers_200_and_is_recorded() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("permanent");
    let sub_x = new_sub_id();

    // An invoice where a subscription belongs: retrying cannot fix that.
    let event = new_event_id();
    let inv = format!("in_test_{}", Uuid::new_v4().simple());
    let status = send_event(
        &s,
        &event,
        "customer.subscription.updated",
        invoice(&sub_x, &inv),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a permanent failure is not retried");
    assert_eq!(
        log_rows(&s.pool, &event).await,
        1,
        "a permanent failure is recorded"
    );
    assert!(stub.requests().is_empty(), "nothing asked of Stripe");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn duplicate_after_success_is_skipped() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dup");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    subscription(&s.pool, &f, None, tier, "active", &sub_x).await;
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());

    let event = new_event_id();
    let object = subscription_updated(&sub_x, false);
    let first = send_event(&s, &event, "customer.subscription.updated", object.clone()).await;
    assert_eq!(first, StatusCode::OK);
    let again = send_event(&s, &event, "customer.subscription.updated", object).await;
    assert_eq!(again, StatusCode::OK, "a processed event answers 200 again");
    assert_eq!(stub_gets(&stub, &sub_x), 1, "the handler ran once");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn concurrent_duplicate_runs_the_handler_once() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("concurrent");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    subscription(&s.pool, &f, None, tier, "active", &sub_x).await;
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());
    // The first delivery's Stripe call takes 500 ms: the second arrives
    // while the first still holds the claim.
    stub.delay_next(500);

    let event = new_event_id();
    let object = subscription_updated(&sub_x, false);
    let (a, b) = tokio::join!(
        send_event(&s, &event, "customer.subscription.updated", object.clone()),
        send_event(&s, &event, "customer.subscription.updated", object.clone()),
    );
    let mut statuses = [a.as_u16(), b.as_u16()];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [200, 503],
        "one ran, the duplicate in flight was told to retry"
    );
    assert_eq!(stub_gets(&stub, &sub_x), 1, "the handler ran once");
    assert_eq!(log_rows(&s.pool, &event).await, 1);

    let third = send_event(&s, &event, "customer.subscription.updated", object).await;
    assert_eq!(
        third,
        StatusCode::OK,
        "the retry of the duplicate finds it processed"
    );
    assert_eq!(stub_gets(&stub, &sub_x), 1, "and does not run it again");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn stale_subscription_updated_syncs_from_stripe_not_payload() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("stale_upd");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    subscription(&s.pool, &f, None, tier, "active", &sub_x).await;
    // The subscriber resumed: Stripe no longer has a pending cancel …
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());

    // … but the event from before the resume arrives now.
    let event = send_webhook(
        &s,
        "customer.subscription.updated",
        subscription_updated(&sub_x, true),
    )
    .await;
    let row = sub_row(&s.pool, &sub_x).await;
    assert!(
        !row.cancel_at_period_end,
        "the row mirrors Stripe, not the stale payload"
    );
    assert_eq!(row.status, "active");
    assert_eq!(row.current_period_end.timestamp(), period_end);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn stale_payment_failed_after_paid_keeps_the_row_active() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("stale_fail");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    let id = subscription(&s.pool, &f, None, tier, "active", &sub_x).await;
    // The later invoice.paid already landed and recorded its receipt.
    let paid_invoice = format!("in_test_paid_{}", Uuid::new_v4().simple());
    sqlx::query("UPDATE mm_subscriptions SET last_invoice_id = $2 WHERE id = $1")
        .bind(id)
        .bind(&paid_invoice)
        .execute(&s.pool)
        .await
        .unwrap();
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());

    // The earlier failure arrives late.
    let failed_invoice = format!("in_test_failed_{}", Uuid::new_v4().simple());
    let event = send_webhook(
        &s,
        "invoice.payment_failed",
        invoice(&sub_x, &failed_invoice),
    )
    .await;
    let row = sub_row(&s.pool, &sub_x).await;
    assert_eq!(
        row.status, "active",
        "Stripe says active, so the row stays active"
    );
    assert_eq!(
        row.last_invoice_id.as_deref(),
        Some(paid_invoice.as_str()),
        "the stale failed invoice is not recorded"
    );
    assert_eq!(stub_gets(&stub, &sub_x), 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn unknown_subscription_at_stripe_is_permanent() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("unknown");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    // A local row Stripe does not know.
    let sub_q = new_sub_id();
    subscription(&s.pool, &f, None, tier, "active", &sub_q).await;

    let event = new_event_id();
    let status = send_event(
        &s,
        &event,
        "customer.subscription.updated",
        subscription_updated(&sub_q, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "Stripe's 404 is not retried");
    assert_eq!(
        log_rows(&s.pool, &event).await,
        1,
        "and the event is recorded"
    );
    assert_eq!(stub_gets(&stub, &sub_q), 1, "Stripe was asked");
    assert!(
        !sub_row(&s.pool, &sub_q).await.cancel_at_period_end,
        "nothing synced from the payload"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn donation_side_effects_run_once_per_session() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("donation");
    let session = format!("cs_test_{}", Uuid::new_v4().simple());
    let amount_cents: i64 = 700;
    donation(&s.pool, &f, &session, amount_cents, "pending").await;

    let before = s.state.metrics.donations_amount_cents_total.get();
    let pi = format!("pi_test_{}", Uuid::new_v4().simple());
    // The same checkout under two event ids (Stripe can send an event twice,
    // and a recorded failure can be resent by hand).
    let first = send_webhook(
        &s,
        "checkout.session.completed",
        donation_checkout_completed(&session, &pi),
    )
    .await;
    let second = send_webhook(
        &s,
        "checkout.session.completed",
        donation_checkout_completed(&session, &pi),
    )
    .await;

    // The side effects run in a spawned task; the tip alert comes after the metric.
    wait_for_tip_alerts(&s.pool, &f, 1).await;
    let grew = s.state.metrics.donations_amount_cents_total.get() - before;
    assert_eq!(grew, amount_cents as u64, "the side effects ran once");
    let (status, intent) = donation_row(&s.pool, &session).await;
    assert_eq!(status, "succeeded");
    assert_eq!(intent.as_deref(), Some(pi.as_str()));
    cleanup(&s.pool, &f, &[&first, &second]).await;
}

/// A homeserver that accepts connections and never answers. The accepted
/// sockets are kept alive for as long as the returned guard is.
struct HangingHomeserver {
    url: String,
    _accept: tokio::task::JoinHandle<()>,
}

impl Drop for HangingHomeserver {
    fn drop(&mut self) {
        self._accept.abort();
    }
}

async fn hanging_homeserver() -> HangingHomeserver {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accept = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    HangingHomeserver {
        url,
        _accept: accept,
    }
}

/// A room and a live stream in it for the fixture's creator, so a donation
/// to that stream reaches the Matrix send. Returns the stream id.
async fn stream_in_room(pool: &PgPool, f: &Fixture) -> String {
    let room_id: i64 =
        sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
            .bind(&f.rooms[0])
            .fetch_one(pool)
            .await
            .expect("create room");
    let stream_id = format!("wr_stream_{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO mm_streams (id, room_id, host_user_id) VALUES ($1, $2, $3)")
        .bind(&stream_id)
        .bind(room_id)
        .bind(&f.creator)
        .execute(pool)
        .await
        .expect("create stream");
    stream_id
}

async fn drop_stream_and_room(pool: &PgPool, f: &Fixture, stream_id: &str) {
    sqlx::query("DELETE FROM mm_streams WHERE id = $1")
        .bind(stream_id)
        .execute(pool)
        .await
        .expect("drop stream");
    sqlx::query("DELETE FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&f.rooms[0])
        .execute(pool)
        .await
        .expect("drop room");
}

/// Overlay tip alerts queued for the fixture's creator.
async fn tip_alerts(pool: &PgPool, f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_overlay_events WHERE creator_user_id = $1")
        .bind(&f.creator)
        .fetch_one(pool)
        .await
        .expect("count overlay events")
}

/// Wait until the creator has `want` tip alerts (the side effects run in a
/// spawned task, after the webhook has answered).
async fn wait_for_tip_alerts(pool: &PgPool, f: &Fixture, want: i64) {
    for _ in 0..100 {
        if tip_alerts(pool, f).await >= want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no {want} tip alert(s) queued after 5 s");
}

#[tokio::test]
async fn a_slow_homeserver_does_not_cut_the_donation_event() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let hs = hanging_homeserver().await;
    let Some(s) = start_with_homeserver(Some(&stub), &hs.url).await else {
        return;
    };
    let f = fixture("slow_hs");
    let stream_id = stream_in_room(&s.pool, &f).await;
    let session = format!("cs_test_{}", Uuid::new_v4().simple());
    donation(&s.pool, &f, &session, 700, "pending").await;
    sqlx::query("UPDATE mm_donations SET stream_id = $1 WHERE stripe_session_id = $2")
        .bind(&stream_id)
        .bind(&session)
        .execute(&s.pool)
        .await
        .expect("point donation at the stream");

    let pi = format!("pi_test_{}", Uuid::new_v4().simple());
    let event = new_event_id();
    let started = std::time::Instant::now();
    let status = send_event(
        &s,
        &event,
        "checkout.session.completed",
        donation_checkout_completed(&session, &pi),
    )
    .await;
    let took = started.elapsed();

    // The Matrix send hangs, and the webhook's own limit is 30 s: the answer
    // must not wait for it.
    assert_eq!(status, StatusCode::OK, "no 503: the claim stays committed");
    assert!(
        took < std::time::Duration::from_secs(5),
        "answered in {took:?}"
    );
    let (donation_status, _) = donation_row(&s.pool, &session).await;
    assert_eq!(donation_status, "succeeded");
    assert_eq!(log_rows(&s.pool, &event).await, 1, "claim committed");
    // The side effects before the Matrix send still ran.
    wait_for_tip_alerts(&s.pool, &f, 1).await;

    cleanup(&s.pool, &f, &[&event]).await;
    drop_stream_and_room(&s.pool, &f, &stream_id).await;
}

/// Pins "side effects once" at the donation, not at the webhook claim: the
/// same event id twice (the claim answers the second), then the same checkout
/// under a fresh event id (the claim lets it in, and only `pending` ->
/// `succeeded` hands out the row). All three deliveries answer 200, and the
/// overlay queue and the metric move once.
#[tokio::test]
async fn a_replayed_donation_event_does_not_repeat_side_effects() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("replay_fx");
    let session = format!("cs_test_{}", Uuid::new_v4().simple());
    let amount_cents: i64 = 700;
    donation(&s.pool, &f, &session, amount_cents, "pending").await;
    let before = s.state.metrics.donations_amount_cents_total.get();

    let pi = format!("pi_test_{}", Uuid::new_v4().simple());
    let first = new_event_id();
    let object = donation_checkout_completed(&session, &pi);
    for _ in 0..2 {
        let status = send_event(&s, &first, "checkout.session.completed", object.clone()).await;
        assert_eq!(status, StatusCode::OK);
    }
    let other = send_webhook(&s, "checkout.session.completed", object).await;

    wait_for_tip_alerts(&s.pool, &f, 1).await;
    // Give a (wrong) second spawned run time to show up.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(tip_alerts(&s.pool, &f).await, 1, "one tip alert");
    assert_eq!(
        s.state.metrics.donations_amount_cents_total.get() - before,
        amount_cents as u64,
        "the metric moved once"
    );
    cleanup(&s.pool, &f, &[&first, &other]).await;
}

#[tokio::test]
async fn replayed_checkout_does_not_revive_a_refunded_donation() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("refunded");
    let session = format!("cs_test_{}", Uuid::new_v4().simple());
    donation(&s.pool, &f, &session, 700, "refunded").await;

    let before = s.state.metrics.donations_amount_cents_total.get();
    let pi = format!("pi_test_{}", Uuid::new_v4().simple());
    let event = send_webhook(
        &s,
        "checkout.session.completed",
        donation_checkout_completed(&session, &pi),
    )
    .await;

    let (status, _) = donation_row(&s.pool, &session).await;
    assert_eq!(
        status, "refunded",
        "a replay does not revive a refunded donation"
    );
    assert_eq!(
        s.state.metrics.donations_amount_cents_total.get(),
        before,
        "and runs no side effects"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn invoice_paid_with_stripe_revives_a_past_due_row() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("paid_sync");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    subscription(&s.pool, &f, None, tier, "past_due", &sub_x).await;
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "active", false, period_end, &new_price_id());

    let in_p = format!("in_test_{}", Uuid::new_v4().simple());
    let event = send_webhook(&s, "invoice.paid", invoice(&sub_x, &in_p)).await;
    let row = sub_row(&s.pool, &sub_x).await;
    assert_eq!(row.status, "active");
    assert_eq!(
        row.last_invoice_id.as_deref(),
        Some(in_p.as_str()),
        "the receipt is recorded"
    );
    assert_eq!(
        row.current_period_end.timestamp(),
        period_end,
        "synced from Stripe"
    );
    assert_eq!(stub_gets(&stub, &sub_x), 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn invoice_payment_failed_with_stripe_past_due_records_it() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("failed_sync");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let sub_x = new_sub_id();
    subscription(&s.pool, &f, None, tier, "active", &sub_x).await;
    let period_end = chrono::Utc::now().timestamp() + 20 * 86400;
    stub.put_subscription(&sub_x, "past_due", false, period_end, &new_price_id());

    let in_f = format!("in_test_{}", Uuid::new_v4().simple());
    let event = send_webhook(&s, "invoice.payment_failed", invoice(&sub_x, &in_f)).await;
    let row = sub_row(&s.pool, &sub_x).await;
    assert_eq!(row.status, "past_due");
    assert_eq!(
        row.last_invoice_id.as_deref(),
        Some(in_f.as_str()),
        "the failed invoice is recorded"
    );
    assert_eq!(
        row.current_period_end.timestamp(),
        period_end,
        "synced from Stripe"
    );
    assert_eq!(stub_gets(&stub, &sub_x), 1);
    cleanup(&s.pool, &f, &[&event]).await;
}
