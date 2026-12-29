//! Refunds and disputes of a subscription payment.
//!
//! A dispute, or a full refund, revokes access at once and also ends the
//! subscription at Stripe, so it is not billed again; a partial refund
//! changes nothing. The subscription is found by the refunded invoice the
//! row recorded first (no API call), otherwise by walking charge → invoice
//! → subscription. A Stripe cancel that fails is run again on Stripe's
//! redelivery. That receipt is recorded only from Stripe's latest invoice,
//! so a late or retried older invoice event cannot replace it.
//! Signed webhooks against a real AppState + Postgres and a stub Stripe API;
//! skipped without `MM_DATABASE_URL` like the other DB tests.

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
        creator: format!("@rf_creator_{tag}_{n}:s"),
        subscriber: format!("@rf_viewer_{tag}_{n}:s"),
        room: format!("!rf_{tag}_{n}:s"),
    }
}

/// Drops the fixture's subscriptions and tiers, and the `mm_webhook_log`
/// rows of `events`.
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
    sqlx::query("DELETE FROM mm_webhook_log WHERE stripe_event_id = ANY($1)")
        .bind(events)
        .execute(pool)
        .await
        .expect("cleanup webhook log");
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

/// An `active` row in the fixture's room, keyed to Stripe by `stripe_id`,
/// with the receipt `last_invoice_id` recorded (as `invoice.paid` records it)
/// or none.
async fn subscription(
    pool: &PgPool,
    f: &Fixture,
    tier_id: Uuid,
    stripe_id: &str,
    last_invoice_id: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, last_invoice_id)
         VALUES ($1, $2, $3, $4, 'active', $5, now() + interval '30 days', $6)",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier_id)
    .bind(stripe_id)
    .bind(last_invoice_id)
    .execute(pool)
    .await
    .expect("create subscription");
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

/// A Stripe-shaped id unique to this run: `<prefix>_<uuid>`.
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn period_end() -> i64 {
    chrono::Utc::now().timestamp() + 20 * 86400
}

/// How many `mm_webhook_log` rows record `event_id`.
async fn log_rows(pool: &PgPool, event_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_webhook_log WHERE stripe_event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("count webhook log rows")
}

/// The local row's status.
async fn sub_status(pool: &PgPool, stripe_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE stripe_subscription_id = $1")
        .bind(stripe_id)
        .fetch_one(pool)
        .await
        .expect("subscription row")
}

/// How many times the stub was asked for any invoice.
fn invoice_gets(stub: &StubStripeApi) -> usize {
    stub.requests()
        .iter()
        .filter(|(method, path, _)| method == "GET" && path.starts_with("/v1/invoices/"))
        .count()
}

/// How many `method` requests the stub saw for subscription `id`.
fn stub_calls(stub: &StubStripeApi, method: &str, id: &str) -> usize {
    let path = format!("/v1/subscriptions/{id}");
    stub.requests()
        .iter()
        .filter(|(m, p, _)| m == method && *p == path)
        .count()
}

/// A `charge.refunded` object: the charge that paid `invoice_id`, with
/// `amount_refunded` of its 500 refunded (`refunded` is Stripe's "fully
/// refunded" flag).
fn charge(invoice_id: &str, refunded: bool, amount_refunded: i64) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": new_id("ch_test"),
        "object": "charge",
        "amount": 500,
        "amount_captured": 500,
        "amount_refunded": amount_refunded,
        "currency": "usd",
        "customer": "cus_test",
        "invoice": invoice_id,
        "livemode": false,
        "paid": true,
        "refunded": refunded,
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
        "created": now,
    })
}

/// The hosted page of invoice `invoice_id`, distinct per invoice.
fn invoice_url(invoice_id: &str) -> String {
    format!("https://invoice.stripe.com/i/{invoice_id}")
}

/// An invoice object (`invoice.paid`, `invoice.payment_failed`): invoice
/// `invoice_id` of subscription `sub`, in `status`.
fn invoice(sub: &str, invoice_id: &str, status: &str) -> Value {
    json!({
        "id": invoice_id,
        "object": "invoice",
        "amount_due": 500,
        "amount_paid": if status == "paid" { 500 } else { 0 },
        "currency": "usd",
        "customer": "cus_test",
        "hosted_invoice_url": invoice_url(invoice_id),
        "livemode": false,
        "status": status,
        "subscription": sub,
        "created": chrono::Utc::now().timestamp(),
    })
}

/// The receipt the row recorded: (`last_invoice_id`, `last_invoice_url`).
async fn receipt(pool: &PgPool, stripe_id: &str) -> (Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT last_invoice_id, last_invoice_url FROM mm_subscriptions
         WHERE stripe_subscription_id = $1",
    )
    .bind(stripe_id)
    .fetch_one(pool)
    .await
    .expect("subscription receipt")
}

/// A `charge.dispute.created` object: a dispute of charge `charge_id`.
fn dispute(charge_id: &str) -> Value {
    json!({
        "id": new_id("dp_test"),
        "object": "dispute",
        "amount": 500,
        "balance_transactions": [],
        "charge": charge_id,
        "created": chrono::Utc::now().timestamp(),
        "currency": "usd",
        "evidence": {},
        "evidence_details": {
            "due_by": null,
            "has_evidence": false,
            "past_due": false,
            "submission_count": 0
        },
        "is_charge_refundable": false,
        "livemode": false,
        "metadata": {},
        "payment_intent": null,
        "reason": "fraudulent",
        "status": "needs_response",
    })
}

#[tokio::test]
async fn full_refund_revokes_and_cancels_at_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("full");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_r = new_id("sub_test");
    let in_r = new_id("in_test");
    subscription(&s.pool, &f, tier, &sub_r, Some(&in_r)).await;
    stub.put_subscription(&sub_r, "active", false, period_end(), &new_id("price_test"));
    assert_paid(&perms(&s, &f).await, "while subscribed");

    let event = send_webhook(&s, "charge.refunded", charge(&in_r, true, 500)).await;

    assert_eq!(sub_status(&s.pool, &sub_r).await, "cancelled");
    assert_unpaid(&perms(&s, &f).await, "right after the refund");
    assert_eq!(
        stub.subscription_status(&sub_r),
        "canceled",
        "billing stopped at Stripe"
    );
    assert_eq!(
        invoice_gets(&stub),
        0,
        "the subscription was found by the recorded receipt: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn refund_during_a_pending_cancel_revokes_and_cancels_at_stripe_now() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("pending");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_r = new_id("sub_test");
    let in_r = new_id("in_test");
    // The viewer already cancelled: access runs to the period end, at
    // Stripe and locally.
    subscription(&s.pool, &f, tier, &sub_r, Some(&in_r)).await;
    sqlx::query(
        "UPDATE mm_subscriptions SET cancel_at_period_end = true
         WHERE stripe_subscription_id = $1",
    )
    .bind(&sub_r)
    .execute(&s.pool)
    .await
    .expect("pending cancel");
    stub.put_subscription(&sub_r, "active", true, period_end(), &new_id("price_test"));
    assert_paid(&perms(&s, &f).await, "while the cancel is pending");

    let event = send_webhook(&s, "charge.refunded", charge(&in_r, true, 500)).await;

    assert_eq!(sub_status(&s.pool, &sub_r).await, "cancelled");
    assert_unpaid(&perms(&s, &f).await, "right after the refund");
    assert_eq!(
        stub.subscription_status(&sub_r),
        "canceled",
        "Stripe ends it now, not at the period end"
    );
    assert_eq!(stub_calls(&stub, "DELETE", &sub_r), 1);
    cleanup(&s.pool, &f, &[&event]).await;
}

/// The viewer had cancelled before the refund, so the row also has a pending
/// cancel and a period end: without `cancelled_at` the list reads as if it had
/// run to that day.
#[tokio::test]
async fn a_refunded_subscription_is_listed_as_ended_at_the_refund() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("listed");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_r = new_id("sub_test");
    let in_r = new_id("in_test");
    subscription(&s.pool, &f, tier, &sub_r, Some(&in_r)).await;
    sqlx::query(
        "UPDATE mm_subscriptions SET cancel_at_period_end = true
         WHERE stripe_subscription_id = $1",
    )
    .bind(&sub_r)
    .execute(&s.pool)
    .await
    .expect("pending cancel");
    stub.put_subscription(&sub_r, "active", true, period_end(), &new_id("price_test"));
    let before = chrono::Utc::now();
    let event = send_webhook(&s, "charge.refunded", charge(&in_r, true, 500)).await;

    let (token, _) = mm_core::auth::issue_session_token(&f.subscriber, JWT_KEY).unwrap();
    let body: Value = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/subscriptions", s.base))
        .bearer_auth(token)
        .send()
        .await
        .expect("list request")
        .json()
        .await
        .expect("list body");

    let sub = &body["subscriptions"][0];
    assert_eq!(sub["status"], "cancelled", "{body}");
    let time = |field: &str| -> chrono::DateTime<chrono::Utc> {
        sub[field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} is a time: {body}"))
            .parse()
            .unwrap_or_else(|e| panic!("{field} is RFC 3339: {e}: {body}"))
    };
    let ended = time("cancelled_at");
    // The database's clock can be a little off the test's.
    let since_refund = (ended - before).num_seconds().abs();
    assert!(since_refund < 60, "it ended at the refund: {body}");
    assert!(ended < time("current_period_end"), "{body}");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn partial_refund_changes_nothing() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("partial");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_r = new_id("sub_test");
    let in_r = new_id("in_test");
    subscription(&s.pool, &f, tier, &sub_r, Some(&in_r)).await;
    stub.put_subscription(&sub_r, "active", false, period_end(), &new_id("price_test"));

    let event = send_webhook(&s, "charge.refunded", charge(&in_r, false, 100)).await;

    assert_eq!(sub_status(&s.pool, &sub_r).await, "active");
    assert_paid(&perms(&s, &f).await, "after a partial refund");
    assert!(
        stub.requests().is_empty(),
        "nothing asked of Stripe: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn dispute_walks_charge_to_subscription_and_cancels() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("dispute");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_d = new_id("sub_test");
    let in_d = new_id("in_test");
    let ch_d = new_id("ch_test");
    stub.put_charge(&ch_d, &in_d);
    stub.put_invoice(&in_d, &sub_d);
    stub.put_subscription(&sub_d, "active", false, period_end(), &new_id("price_test"));
    // No receipt recorded: only the walk through Stripe finds the row.
    subscription(&s.pool, &f, tier, &sub_d, None).await;

    let object = dispute(&ch_d);
    let parsed: stripe::Dispute =
        serde_json::from_value(object.clone()).expect("the fixture parses as a Stripe dispute");
    assert_eq!(parsed.charge.id().as_str(), ch_d);

    let event = send_webhook(&s, "charge.dispute.created", object).await;

    assert_eq!(sub_status(&s.pool, &sub_d).await, "cancelled");
    assert_unpaid(&perms(&s, &f).await, "right after the dispute");
    assert_eq!(
        stub.subscription_status(&sub_d),
        "canceled",
        "billing stopped at Stripe"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn refund_retry_cancels_at_stripe_after_a_failed_cancel() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("retry");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_r = new_id("sub_test");
    let in_r = new_id("in_test");
    subscription(&s.pool, &f, tier, &sub_r, Some(&in_r)).await;
    stub.put_subscription(&sub_r, "active", false, period_end(), &new_id("price_test"));
    assert_paid(&perms(&s, &f).await, "while subscribed");
    stub.fail_next(1);

    let event = new_event_id();
    let object = charge(&in_r, true, 500);
    let status = send_event(&s, &event, "charge.refunded", object.clone()).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed Stripe cancel is retried"
    );
    assert_eq!(log_rows(&s.pool, &event).await, 0, "and not recorded");
    assert_eq!(
        sub_status(&s.pool, &sub_r).await,
        "cancelled",
        "access is gone at once"
    );
    assert_unpaid(&perms(&s, &f).await, "after the failed cancel");
    assert_eq!(stub.subscription_status(&sub_r), "active", "still billing");

    let status = send_event(&s, &event, "charge.refunded", object).await;
    assert_eq!(status, StatusCode::OK, "the redelivery is processed");
    assert_eq!(log_rows(&s.pool, &event).await, 1);
    assert_eq!(
        stub.subscription_status(&sub_r),
        "canceled",
        "the redelivery cancelled at Stripe"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn refund_on_stage_shape_resolves_without_invoice_routes() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("stage");
    let tier = paid_tier(&s.pool, &f).await;
    // The stage fake's id shapes; the stub knows the subscription but has
    // no invoices or charges, as the fake has no such routes.
    let n = Uuid::new_v4().simple();
    let sub_fake = format!("sub_fake{n}");
    let in_fake1 = format!("in_fake{n}");
    stub.put_subscription(
        &sub_fake,
        "active",
        false,
        period_end(),
        &new_id("price_test"),
    );
    subscription(&s.pool, &f, tier, &sub_fake, Some(&in_fake1)).await;

    let event = send_webhook(&s, "charge.refunded", charge(&in_fake1, true, 500)).await;

    assert_eq!(sub_status(&s.pool, &sub_fake).await, "cancelled");
    assert_eq!(stub.subscription_status(&sub_fake), "canceled");
    assert_eq!(
        invoice_gets(&stub),
        0,
        "no invoice route was needed: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn refund_of_a_subscription_stripe_no_longer_has_is_recorded() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("gone");
    let tier = paid_tier(&s.pool, &f).await;
    // A local row whose subscription the stub does not have.
    let sub_gone = new_id("sub_gone");
    let in_g = new_id("in_test");
    subscription(&s.pool, &f, tier, &sub_gone, Some(&in_g)).await;

    let event = new_event_id();
    let status = send_event(&s, &event, "charge.refunded", charge(&in_g, true, 500)).await;

    assert_eq!(status, StatusCode::OK, "Stripe's 404 is not retried");
    assert_eq!(sub_status(&s.pool, &sub_gone).await, "cancelled");
    assert_eq!(log_rows(&s.pool, &event).await, 1, "the event is recorded");
    assert_eq!(
        s.state.metrics.stripe_webhook_failed_total.get(),
        0,
        "a subscription Stripe no longer has is already ended, not a failure"
    );
    assert_eq!(stub_calls(&stub, "GET", &sub_gone), 1, "Stripe was asked");
    assert_eq!(
        stub_calls(&stub, "DELETE", &sub_gone),
        0,
        "nothing to cancel"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn older_invoice_paid_after_the_newer_one_keeps_the_newer_receipt() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("late_paid");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_l = new_id("sub_test");
    let in_old = new_id("in_test_old");
    let in_new = new_id("in_test_new");
    subscription(&s.pool, &f, tier, &sub_l, None).await;
    // The subscription renewed: Stripe's latest invoice is the new one.
    stub.put_subscription(&sub_l, "active", false, period_end(), &new_id("price_test"));
    stub.set_latest_invoice(&sub_l, &in_new);

    let newer = send_webhook(&s, "invoice.paid", invoice(&sub_l, &in_new, "paid")).await;
    assert_eq!(
        receipt(&s.pool, &sub_l).await,
        (Some(in_new.clone()), Some(invoice_url(&in_new))),
        "the latest invoice is the receipt"
    );

    // A retry of the previous period's invoice.paid arrives late.
    let older = new_event_id();
    let status = send_event(&s, &older, "invoice.paid", invoice(&sub_l, &in_old, "paid")).await;
    assert_eq!(status, StatusCode::OK, "an older invoice is acknowledged");
    assert_eq!(
        log_rows(&s.pool, &older).await,
        1,
        "and recorded as handled"
    );
    assert_eq!(
        s.state.metrics.stripe_webhook_failed_total.get(),
        0,
        "an older invoice is not a failure"
    );
    assert_eq!(
        receipt(&s.pool, &sub_l).await,
        (Some(in_new.clone()), Some(invoice_url(&in_new))),
        "the older invoice does not replace the newer receipt"
    );
    assert_eq!(sub_status(&s.pool, &sub_l).await, "active");

    // The refund of the newest payment still resolves through the receipt.
    let refund = send_webhook(&s, "charge.refunded", charge(&in_new, true, 500)).await;
    assert_eq!(sub_status(&s.pool, &sub_l).await, "cancelled");
    assert_eq!(stub.subscription_status(&sub_l), "canceled");
    assert_eq!(
        invoice_gets(&stub),
        0,
        "the subscription was found by the recorded receipt: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f, &[&newer, &older, &refund]).await;
}

#[tokio::test]
async fn latest_invoice_paid_replaces_the_previous_receipt() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("latest_paid");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_l = new_id("sub_test");
    let in_old = new_id("in_test_old");
    let in_new = new_id("in_test_new");
    // Last period's receipt is recorded; the renewal invoice is Stripe's latest.
    subscription(&s.pool, &f, tier, &sub_l, Some(&in_old)).await;
    stub.put_subscription(&sub_l, "active", false, period_end(), &new_id("price_test"));
    stub.set_latest_invoice(&sub_l, &in_new);

    let event = send_webhook(&s, "invoice.paid", invoice(&sub_l, &in_new, "paid")).await;

    assert_eq!(
        receipt(&s.pool, &sub_l).await,
        (Some(in_new.clone()), Some(invoice_url(&in_new))),
        "the latest invoice is recorded"
    );
    assert_eq!(sub_status(&s.pool, &sub_l).await, "active");
    cleanup(&s.pool, &f, &[&event]).await;
}

#[tokio::test]
async fn older_failed_invoice_keeps_the_newer_receipt() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start(Some(&stub)).await else {
        return;
    };
    let f = fixture("late_failed");
    let tier = paid_tier(&s.pool, &f).await;
    let sub_l = new_id("sub_test");
    let in_old = new_id("in_test_old");
    let in_new = new_id("in_test_new");
    // Stripe is retrying the newest invoice; the row already records it.
    subscription(&s.pool, &f, tier, &sub_l, Some(&in_new)).await;
    stub.put_subscription(
        &sub_l,
        "past_due",
        false,
        period_end(),
        &new_id("price_test"),
    );
    stub.set_latest_invoice(&sub_l, &in_new);

    let event = send_webhook(
        &s,
        "invoice.payment_failed",
        invoice(&sub_l, &in_old, "open"),
    )
    .await;

    assert_eq!(
        sub_status(&s.pool, &sub_l).await,
        "past_due",
        "synced from Stripe"
    );
    assert_eq!(
        receipt(&s.pool, &sub_l).await.0,
        Some(in_new),
        "an older failed invoice does not replace the newer receipt"
    );
    cleanup(&s.pool, &f, &[&event]).await;
}
