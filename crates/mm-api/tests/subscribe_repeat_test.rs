//! A repeat `POST /subscriptions` never answers 500.
//!
//! V025's unique index holds one subscription row per (subscriber, creator,
//! room scope) across EVERY status. A live row (`active` / `past_due`) turns
//! a repeat subscribe into a 409 `MM_ALREADY_SUBSCRIBED`; an `incomplete`
//! (abandoned checkout), `cancelled` or `expired` row is reused: same id, a
//! fresh checkout. Signed webhooks then still find the reused row. A row
//! whose pending cancel has reached its period end has ended, and is reused
//! too.
//!
//! An unpaid subscription's Checkout Session is closed at Stripe when the
//! viewer cancels, and before its row is reused for a new checkout, so a late
//! payment never starts a Stripe subscription nothing here tracks.
//!
//! A real AppState + Postgres, with a stand-in "stripe" provider and the mock
//! provider registered (and, where a test needs one, a stub Stripe API for
//! the `stripe::Client` calls); skipped without `MM_DATABASE_URL` like the
//! other DB tests (`just test-db` runs them).

#[path = "support/stub_stripe_api.rs"]
mod stub_stripe_api;

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use tokio::sync::{Barrier, Mutex};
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
use mm_payment::PaymentProviderRegistry;
use mm_payment::mock::MockProvider;
use mm_payment::provider::{
    CheckoutRequest, CheckoutResponse, OnboardingRequest, OnboardingResponse, PaymentError,
    PaymentProvider, WebhookEvent,
};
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

/// Per checkout created, the (method, path) of each Stripe API request made
/// before it.
type ApiCallsBefore = Arc<StdMutex<Vec<Vec<(String, String)>>>>;

/// Stands in for Stripe under the provider name `create_subscription` picks
/// for a non-sandbox viewer. Hands out unique `cs_test_*` session ids and
/// records each checkout's metadata. With a gate, every checkout waits for
/// the others at a barrier, which lines up racing requests. With a stub
/// Stripe API, each checkout also records the (method, path) of every API
/// request made before it.
struct StubStripe {
    gate: Option<Arc<Barrier>>,
    seen: Arc<StdMutex<Vec<HashMap<String, String>>>>,
    api: Option<StubStripeApi>,
    api_calls_before: ApiCallsBefore,
}

#[async_trait]
impl PaymentProvider for StubStripe {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn health_check(&self) -> Result<(), PaymentError> {
        Ok(())
    }

    async fn create_connected_account(
        &self,
        _req: OnboardingRequest,
    ) -> Result<OnboardingResponse, PaymentError> {
        Err(PaymentError::Unavailable("not used by these tests".into()))
    }

    async fn check_onboarding_status(&self, _account_id: &str) -> Result<bool, PaymentError> {
        Ok(true)
    }

    async fn create_checkout(&self, req: CheckoutRequest) -> Result<CheckoutResponse, PaymentError> {
        if let Some(gate) = &self.gate {
            gate.wait().await;
        }
        if let Some(api) = &self.api {
            let calls = api.requests().into_iter().map(|(m, p, _)| (m, p)).collect();
            self.api_calls_before.lock().unwrap().push(calls);
        }
        self.seen.lock().unwrap().push(req.metadata);
        let session_id = format!("cs_test_{}", Uuid::new_v4().simple());
        Ok(CheckoutResponse {
            checkout_url: format!("https://checkout.example/{session_id}"),
            session_id,
        })
    }

    async fn verify_webhook(
        &self,
        _payload: &[u8],
        _signature: &str,
    ) -> Result<WebhookEvent, PaymentError> {
        Err(PaymentError::WebhookInvalid("not used by these tests".into()))
    }
}

struct Server {
    base: String,
    pool: PgPool,
    /// Metadata of every checkout the stand-in Stripe created.
    checkouts: Arc<StdMutex<Vec<HashMap<String, String>>>>,
    /// Per checkout created, the Stripe API requests made before it.
    api_calls_before: ApiCallsBefore,
}

async fn start(gate: Option<Arc<Barrier>>) -> Option<Server> {
    start_with(gate, None).await
}

/// With `stripe`, the server's Stripe client talks to that stub.
async fn start_with(gate: Option<Arc<Barrier>>, stripe: Option<&StubStripeApi>) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    ensure_migrations(&pool).await;
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let mut config = Config::default();
    config.matrix.homeserver_url = DEAD.into();
    config.sfu.livekit_url = Some(DEAD.into());
    // Boot the settings service with the plain config the other AppState tests
    // use (it imports its base config into the shared database), then switch
    // subscriptions on in this state's own handle.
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

    let checkouts = Arc::new(StdMutex::new(Vec::new()));
    let api_calls_before = Arc::new(StdMutex::new(Vec::new()));
    let mut payments = PaymentProviderRegistry::new();
    payments.register(Arc::new(StubStripe {
        gate,
        seen: checkouts.clone(),
        api: stripe.cloned(),
        api_calls_before: api_calls_before.clone(),
    }));
    payments.register(Arc::new(MockProvider::new()));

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
        payment_registry: Some(Arc::new(payments)),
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
        pool,
        checkouts,
        api_calls_before,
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
        creator: format!("@rs_creator_{tag}_{n}:s"),
        subscriber: format!("@rs_viewer_{tag}_{n}:s"),
        room: format!("!rs_{tag}_{n}:s"),
    }
}

/// An onboarded creator with one paid tier scoped to the fixture's room.
async fn onboarded_creator_with_tier(pool: &PgPool, f: &Fixture) -> Uuid {
    sqlx::query(
        "INSERT INTO mm_creator_profiles
            (user_id, display_name, stripe_account_id, onboarding_complete, platform_fee_pct)
         VALUES ($1, 'Repeat test creator', 'acct_test_repeat', true, 0)",
    )
    .bind(&f.creator)
    .execute(pool)
    .await
    .expect("creator profile");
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
    .expect("paid tier")
}

/// A second, pricier tier in the same room.
async fn second_tier(pool: &PgPool, f: &Fixture) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, $2, 2, 'Superfan', 900, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.room)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("second tier")
}

/// A tier for all the creator's rooms (`room_id` NULL): what the public tier
/// list offers, and so what every app sells.
async fn creator_wide_tier(pool: &PgPool, f: &Fixture, level: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, NULL, $2, 'Everywhere', 700, 'usd', '[]'::jsonb, $3, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(level)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(pool)
    .await
    .expect("creator-wide tier")
}

/// A tier that costs nothing in the same room.
async fn free_tier(pool: &PgPool, f: &Fixture) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency, perks_json, is_active)
         VALUES ($1, $2, 3, 'Free', 0, 'usd', '[]'::jsonb, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.room)
    .fetch_one(pool)
    .await
    .expect("free tier")
}

/// Pays the `n`th checkout, as Stripe reports it.
async fn pay(s: &Server, session_id: &str, n: usize) {
    let stripe_id = format!("sub_test_{}", Uuid::new_v4().simple());
    let paid = checkout_completed(session_id, &stripe_id, checkout_metadata(s, n), 0);
    send_webhook(s, "checkout.session.completed", paid).await;
}

async fn row_tier(pool: &PgPool, id: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT tier_id FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("row tier")
}

/// The metadata `create_subscription` gave the `n`th checkout (as recorded
/// by the stand-in Stripe), as the session object carries it back.
fn checkout_metadata(s: &Server, n: usize) -> Value {
    serde_json::to_value(&s.checkouts.lock().unwrap()[n]).unwrap()
}

async fn cleanup(pool: &PgPool, f: &Fixture) {
    for (sql, who) in [
        ("DELETE FROM mm_subscriptions WHERE creator_user_id = $1", &f.creator),
        ("DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1", &f.creator),
        ("DELETE FROM mm_creator_profiles WHERE user_id = $1", &f.creator),
        ("DELETE FROM mm_mock_users WHERE user_id = $1", &f.subscriber),
    ] {
        sqlx::query(sql).bind(who).execute(pool).await.expect(sql);
    }
}

/// Puts the fixture's viewer in the payments sandbox (V047).
async fn sandbox(pool: &PgPool, f: &Fixture, auto_settle: bool) {
    sqlx::query(
        "INSERT INTO mm_mock_users (user_id, enabled, auto_settle, updated_by)
         VALUES ($1, true, $2, 'subscribe_repeat_test')
         ON CONFLICT (user_id) DO UPDATE SET enabled = true, auto_settle = EXCLUDED.auto_settle",
    )
    .bind(&f.subscriber)
    .bind(auto_settle)
    .execute(pool)
    .await
    .expect("sandbox viewer");
}

/// A row the test writes directly, standing in for an earlier subscription.
async fn seed_row(pool: &PgPool, f: &Fixture, tier: Uuid, status: &str, stripe_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, room_id, tier_id, status,
             stripe_subscription_id, current_period_end, cancelled_at,
             last_invoice_id, last_invoice_url)
         VALUES ($1, $2, $3, $4, $5, $6, now() + interval '30 days',
                 CASE WHEN $5 = 'cancelled' THEN now() END,
                 'in_test_old', 'https://invoice.stripe.com/i/old')
         RETURNING id",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(&f.room)
    .bind(tier)
    .bind(status)
    .bind(stripe_id)
    .fetch_one(pool)
    .await
    .expect("seed subscription")
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    id: Uuid,
    status: String,
    stripe_subscription_id: Option<String>,
    is_mock: bool,
    cancelled_at: Option<chrono::DateTime<chrono::Utc>>,
    cancel_at_period_end: bool,
    last_invoice_id: Option<String>,
}

/// The fixture's subscription rows (there must only ever be one).
async fn rows(pool: &PgPool, f: &Fixture) -> Vec<Row> {
    sqlx::query_as(
        "SELECT id, status, stripe_subscription_id, is_mock, cancelled_at,
                cancel_at_period_end, last_invoice_id
         FROM mm_subscriptions WHERE subscriber_user_id = $1 AND creator_user_id = $2",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .fetch_all(pool)
    .await
    .expect("subscription rows")
}

async fn only_row(pool: &PgPool, f: &Fixture) -> Row {
    let mut all = rows(pool, f).await;
    assert_eq!(all.len(), 1, "exactly one subscription row: {all:?}");
    all.pop().unwrap()
}

fn token(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

async fn subscribe(s: &Server, f: &Fixture, tier: Uuid) -> (StatusCode, Value) {
    subscribe_from(s, f, tier, Some(&f.room)).await
}

/// Subscribe the way the apps do: the locked-stream sheet names the room the
/// viewer is in, the subscribe sheet names none.
async fn subscribe_from(
    s: &Server,
    f: &Fixture,
    tier: Uuid,
    room: Option<&str>,
) -> (StatusCode, Value) {
    let mut body = json!({ "tier_id": tier });
    if let Some(room) = room {
        body["room_id"] = json!(room);
    }
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/subscriptions", s.base))
        .bearer_auth(token(&f.subscriber))
        .json(&body)
        .send()
        .await
        .expect("subscribe request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn cancel(s: &Server, f: &Fixture, id: Uuid) {
    let res = reqwest::Client::new()
        .delete(format!("{}/_mm/client/v1/subscriptions/{id}", s.base))
        .bearer_auth(token(&f.subscriber))
        .send()
        .await
        .expect("cancel request");
    assert_eq!(res.status(), StatusCode::NO_CONTENT, "cancel accepted");
}

fn sub_id(body: &Value) -> Uuid {
    body["subscription_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .unwrap_or_else(|| panic!("subscription_id in {body}"))
}

/// POST a Stripe event to the webhook, signed the way Stripe signs it.
async fn send_webhook(s: &Server, event_type: &str, object: Value) {
    let now = chrono::Utc::now().timestamp();
    let payload = json!({
        "id": format!("evt_test_{}", Uuid::new_v4().simple()),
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
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/webhooks/stripe", s.base))
        .header("Content-Type", "application/json")
        .header("Stripe-Signature", signature)
        .body(payload)
        .send()
        .await
        .expect("webhook request");
    assert_eq!(res.status(), StatusCode::OK, "webhook accepted");
}

/// A completed subscription-mode Checkout Session (the fields async-stripe
/// requires; the shape mm-fakestripe emits), carrying `metadata` and created
/// `age_secs` ago.
fn checkout_completed(session_id: &str, stripe_sub_id: &str, metadata: Value, age_secs: i64) -> Value {
    let created = chrono::Utc::now().timestamp() - age_secs;
    json!({
        "id": session_id,
        "object": "checkout.session",
        "mode": "subscription",
        "url": null,
        "status": "complete",
        "payment_status": "paid",
        "payment_intent": null,
        "subscription": stripe_sub_id,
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

/// The `customer.subscription.deleted` object (the fields async-stripe requires).
fn subscription_deleted(stripe_sub_id: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": stripe_sub_id,
        "object": "subscription",
        "automatic_tax": { "enabled": false, "liability": null, "status": null },
        "billing_cycle_anchor": now - 3600,
        "cancel_at_period_end": false,
        "canceled_at": now,
        "created": now - 3600,
        "currency": "usd",
        "current_period_start": now - 3600,
        "current_period_end": now + 86400,
        "customer": "cus_test",
        "items": { "object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items" },
        "livemode": false,
        "metadata": {},
        "start_date": now - 3600,
        "status": "canceled",
    })
}

#[tokio::test]
async fn live_subscription_refuses_a_repeat_subscribe_with_409() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("live");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    for status in ["active", "past_due"] {
        let stripe_id = format!("sub_test_{}", Uuid::new_v4().simple());
        let id = seed_row(&s.pool, &f, tier, status, &stripe_id).await;

        let (code, body) = subscribe(&s, &f, tier).await;
        assert_eq!(code, StatusCode::CONFLICT, "{status}: repeat subscribe is a 409: {body}");
        assert_eq!(body["error"], "MM_ALREADY_SUBSCRIBED", "{status}: {body}");

        // Refused before the provider call, and the live row is untouched.
        assert!(s.checkouts.lock().unwrap().is_empty(), "{status}: no checkout created");
        let row = only_row(&s.pool, &f).await;
        assert_eq!((row.id, row.status.as_str()), (id, status));
        assert_eq!(row.stripe_subscription_id.as_deref(), Some(stripe_id.as_str()));
        sqlx::query("DELETE FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .execute(&s.pool)
            .await
            .unwrap();
    }

    // A pending cancellation says to resume instead.
    let id = seed_row(&s.pool, &f, tier, "active", "sub_test_pending").await;
    sqlx::query("UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE id = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .unwrap();
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("resume"),
        "pending-cancel 409 points at resume: {body}"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn subscribe_cancel_subscribe_reuses_the_row_with_a_fresh_checkout() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("cancel");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    // First subscribe: a new incomplete row keyed by its checkout session.
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "first subscribe: {body}");
    let id = sub_id(&body);
    let first = only_row(&s.pool, &f).await;
    assert_eq!(first.status, "incomplete");
    let session_1 = first.stripe_subscription_id.clone().unwrap();

    // Checkout completes; then a receipt arrives and the viewer cancels.
    let stripe_1 = format!("sub_test_{}", Uuid::new_v4().simple());
    send_webhook(&s, "checkout.session.completed", checkout_completed(&session_1, &stripe_1, checkout_metadata(&s, 0), 0)).await;
    sqlx::query("UPDATE mm_subscriptions SET last_invoice_id = 'in_test_1' WHERE id = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(only_row(&s.pool, &f).await.status, "active");
    cancel(&s, &f, id).await;
    // The cancel waits for the end of the paid period.
    let pending = only_row(&s.pool, &f).await;
    assert_eq!(pending.status, "active");
    assert!(pending.cancel_at_period_end, "the cancel is pending");

    // While the period lasts, subscribing again points at resume.
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("resume it instead"),
        "pending-cancel 409 points at resume: {body}"
    );

    // The period ends.
    sqlx::query(
        "UPDATE mm_subscriptions SET current_period_end = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();

    // Subscribe again: the same row, a fresh checkout, nothing left over.
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "subscribe after cancel: {body}");
    assert_eq!(sub_id(&body), id, "the subscription id is stable");
    assert_eq!(body["is_mock"], false);
    let again = only_row(&s.pool, &f).await;
    let session_2 = again.stripe_subscription_id.clone().unwrap();
    assert_eq!(again.status, "incomplete");
    assert_ne!(session_2, session_1, "a fresh checkout session");
    assert!(session_2.starts_with("cs_test_"));
    assert_eq!(again.cancelled_at, None);
    assert!(!again.cancel_at_period_end);
    assert_eq!(again.last_invoice_id, None, "the old receipt cannot reach this row");
    {
        let seen = s.checkouts.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1]["subscription_id"], id.to_string(), "checkout names the row");
    }

    // The webhooks still find the reused row.
    let stripe_2 = format!("sub_test_{}", Uuid::new_v4().simple());
    send_webhook(&s, "checkout.session.completed", checkout_completed(&session_2, &stripe_2, checkout_metadata(&s, 1), 0)).await;
    let active = only_row(&s.pool, &f).await;
    assert_eq!(active.status, "active");
    assert_eq!(active.stripe_subscription_id.as_deref(), Some(stripe_2.as_str()));
    // Reconcile picks it up again (it selects `LIKE 'sub_%'` rows).
    assert!(stripe_2.starts_with("sub_"));

    // A late deletion of the OLD Stripe subscription leaves the new one alone.
    send_webhook(&s, "customer.subscription.deleted", subscription_deleted(&stripe_1)).await;
    assert_eq!(only_row(&s.pool, &f).await.status, "active");
    // While a deletion of the new one still lands on it.
    send_webhook(&s, "customer.subscription.deleted", subscription_deleted(&stripe_2)).await;
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn abandoned_checkout_gets_a_fresh_checkout_and_either_session_activates() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("incomplete");
    let cheap = onboarded_creator_with_tier(&s.pool, &f).await;
    let pricey = second_tier(&s.pool, &f).await;

    let (code, body) = subscribe(&s, &f, cheap).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let id = sub_id(&body);
    let session_1 = only_row(&s.pool, &f).await.stripe_subscription_id.unwrap();

    // The viewer closed the checkout tab and subscribes again, to the
    // pricier tier this time.
    let (code, body) = subscribe(&s, &f, pricey).await;
    assert_eq!(code, StatusCode::OK, "subscribe over an abandoned checkout: {body}");
    assert_eq!(sub_id(&body), id);
    let row = only_row(&s.pool, &f).await;
    let session_2 = row.stripe_subscription_id.clone().unwrap();
    assert_eq!(row.status, "incomplete");
    assert_eq!(row_tier(&s.pool, id).await, pricey);
    assert_ne!(session_2, session_1);

    // A long-finished session (past the checkout lifetime) is not trusted to
    // activate the row by its metadata.
    send_webhook(
        &s,
        "checkout.session.completed",
        checkout_completed(&session_1, "sub_test_stale", checkout_metadata(&s, 0), 2 * 24 * 3600),
    )
    .await;
    assert_eq!(only_row(&s.pool, &f).await.status, "incomplete");

    // Nor is a session whose metadata names the row but no tier.
    send_webhook(
        &s,
        "checkout.session.completed",
        checkout_completed(&session_1, "sub_test_no_tier", json!({ "subscription_id": id.to_string() }), 60),
    )
    .await;
    assert_eq!(only_row(&s.pool, &f).await.status, "incomplete");

    // The OLD (cheap) tab is paid after all: its session names the row, so it
    // activates, at the tier THAT checkout was for, not the pricier one the
    // row was re-pointed at.
    let stripe_1 = format!("sub_test_{}", Uuid::new_v4().simple());
    send_webhook(
        &s,
        "checkout.session.completed",
        checkout_completed(&session_1, &stripe_1, checkout_metadata(&s, 0), 60),
    )
    .await;
    let row = only_row(&s.pool, &f).await;
    assert_eq!(row.status, "active", "the earlier session still activates the reused row");
    assert_eq!(row.stripe_subscription_id.as_deref(), Some(stripe_1.as_str()));
    assert_eq!(row_tier(&s.pool, id).await, cheap, "the paid checkout's tier, not the newest");

    // The newer session completing later changes nothing.
    send_webhook(
        &s,
        "checkout.session.completed",
        checkout_completed(&session_2, "sub_test_second", checkout_metadata(&s, 1), 30),
    )
    .await;
    let row = only_row(&s.pool, &f).await;
    assert_eq!(row.stripe_subscription_id.as_deref(), Some(stripe_1.as_str()));
    assert_eq!(row_tier(&s.pool, id).await, cheap);

    // And now the row is live: another subscribe is a 409.
    let (code, body) = subscribe(&s, &f, cheap).await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn sandbox_rows_are_tagged_for_the_provider_of_each_checkout() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("sandbox");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    // A sandboxed viewer's first subscribe goes to the mock provider.
    sandbox(&s.pool, &f, false).await;
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["is_mock"], true);
    let id = sub_id(&body);
    let row = only_row(&s.pool, &f).await;
    assert!(row.is_mock);
    assert!(row.stripe_subscription_id.unwrap().starts_with("mock_"));

    // Repeat over the abandoned mock checkout: same row, still mock.
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!((sub_id(&body), body["is_mock"].clone()), (id, json!(true)));
    assert!(only_row(&s.pool, &f).await.is_mock);

    // Out of the sandbox: the same row is reused for a REAL checkout and
    // loses the mock tag.
    sqlx::query("DELETE FROM mm_mock_users WHERE user_id = $1")
        .bind(&f.subscriber)
        .execute(&s.pool)
        .await
        .unwrap();
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!((sub_id(&body), body["is_mock"].clone()), (id, json!(false)));
    let row = only_row(&s.pool, &f).await;
    assert!(!row.is_mock, "a real checkout is never tagged mock");
    assert!(row.stripe_subscription_id.unwrap().starts_with("cs_test_"));
    cleanup(&s.pool, &f).await;

    // A real, cancelled row reused by a sandboxed viewer with auto_settle:
    // tagged mock on reuse, so the mock settle (which requires is_mock)
    // activates it in place.
    let f = fixture("sandbox_settle");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let id = seed_row(&s.pool, &f, tier, "cancelled", "sub_test_real_old").await;
    sandbox(&s.pool, &f, true).await;
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!((sub_id(&body), body["is_mock"].clone()), (id, json!(true)));
    let row = only_row(&s.pool, &f).await;
    assert_eq!(row.status, "active", "auto-settled in place");
    assert!(row.is_mock);
    assert_eq!(row.last_invoice_id, None);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn resume_after_the_end_restarts_on_the_same_row() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("resume");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    for ended in ["cancelled", "expired"] {
        let id = seed_row(&s.pool, &f, tier, ended, "sub_test_ended").await;
        let res = reqwest::Client::new()
            .post(format!("{}/_mm/client/v1/subscriptions/{id}/resume", s.base))
            .bearer_auth(token(&f.subscriber))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{ended}: resume accepted");
        let body: Value = res.json().await.unwrap();
        assert_eq!(sub_id(&body), id, "{ended}: resume keeps the subscription id");
        assert!(body["checkout_url"].as_str().is_some(), "{ended}: {body}");
        let row = only_row(&s.pool, &f).await;
        assert_eq!(row.status, "incomplete", "{ended}");
        assert!(row.stripe_subscription_id.unwrap().starts_with("cs_test_"));
        sqlx::query("DELETE FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .execute(&s.pool)
            .await
            .unwrap();
    }
    cleanup(&s.pool, &f).await;
}

/// A sandboxed, auto-settling viewer whose mock row in `status` (`active`
/// or `past_due`) has a pending cancel whose period ended a minute ago. No
/// Stripe deletion event ever comes for a mock row. Returns the tier and the
/// row id.
async fn lapsed_pending_cancel(s: &Server, f: &Fixture, status: &str) -> (Uuid, Uuid) {
    let tier = onboarded_creator_with_tier(&s.pool, f).await;
    sandbox(&s.pool, f, true).await;
    let id = seed_row(&s.pool, f, tier, status, "mock_lapsed").await;
    sqlx::query(
        "UPDATE mm_subscriptions
         SET cancel_at_period_end = true, current_period_end = now() - interval '1 minute'
         WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();
    (tier, id)
}

#[tokio::test]
async fn lapsed_pending_cancel_lets_the_viewer_subscribe_again() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("lapsed");
    let (tier, id) = lapsed_pending_cancel(&s, &f, "active").await;

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(
        code,
        StatusCode::OK,
        "the ended subscription does not block: {body}"
    );
    assert_eq!(sub_id(&body), id, "the subscription id is stable");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn lapsed_pending_past_due_lets_the_viewer_subscribe_again() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("lapsed_past_due");
    let (tier, id) = lapsed_pending_cancel(&s, &f, "past_due").await;

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(
        code,
        StatusCode::OK,
        "the ended subscription does not block: {body}"
    );
    assert_eq!(sub_id(&body), id, "the subscription id is stable");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn late_deleted_for_the_old_subscription_does_not_touch_a_reused_row() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("late_deleted");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // A real subscription whose pending cancel reached its period end.
    let sub_old = format!("sub_test_{}", Uuid::new_v4().simple());
    let id = seed_row(&s.pool, &f, tier, "active", &sub_old).await;
    sqlx::query(
        "UPDATE mm_subscriptions
         SET cancel_at_period_end = true, current_period_end = now() - interval '1 minute'
         WHERE id = $1",
    )
    .bind(id)
    .execute(&s.pool)
    .await
    .unwrap();

    // A new subscribe reuses the row before Stripe's deletion event arrives.
    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(sub_id(&body), id, "the row is reused");
    let reused = only_row(&s.pool, &f).await;
    assert_eq!(reused.status, "incomplete", "a fresh checkout: {reused:?}");
    let session = reused.stripe_subscription_id.clone().unwrap();
    assert_ne!(session, sub_old, "the old Stripe id is gone from the row");
    assert!(session.starts_with("cs_test_"), "{session}");

    send_webhook(
        &s,
        "customer.subscription.deleted",
        subscription_deleted(&sub_old),
    )
    .await;

    let after = only_row(&s.pool, &f).await;
    assert_eq!(
        after.status, reused.status,
        "the late event left the row alone"
    );
    assert_eq!(after.stripe_subscription_id, reused.stripe_subscription_id);
    assert_eq!(after.cancelled_at, reused.cancelled_at);
    assert_eq!(after.cancel_at_period_end, reused.cancel_at_period_end);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn resume_after_a_lapsed_pending_cancel_starts_a_checkout() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("lapsed_resume");
    let (_, id) = lapsed_pending_cancel(&s, &f, "active").await;

    let res = reqwest::Client::new()
        .post(format!(
            "{}/_mm/client/v1/subscriptions/{id}/resume",
            s.base
        ))
        .bearer_auth(token(&f.subscriber))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK, "resume accepted");
    let body: Value = res.json().await.unwrap();
    assert!(
        body["checkout_url"].as_str().is_some(),
        "an ended subscription restarts through a checkout: {body}"
    );
    assert_eq!(sub_id(&body), id, "resume keeps the subscription id");
    let row = only_row(&s.pool, &f).await;
    assert_eq!(row.id, id);
    assert!(
        matches!(row.status.as_str(), "incomplete" | "active"),
        "a fresh checkout on the same row (auto-settled here): {row:?}"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn racing_first_subscribes_get_one_row_and_a_409_never_a_500() {
    let _file = file_lock().lock().await;
    // Both requests pass the "no row yet" lookup, then meet at the provider
    // call, so both reach the INSERT: only the unique index can stop one.
    let gate = Arc::new(Barrier::new(2));
    let Some(s) = start(Some(gate)).await else { return };
    let f = fixture("race");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    let (a, b) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        async { tokio::join!(subscribe(&s, &f, tier), subscribe(&s, &f, tier)) },
    )
    .await
    .expect("both subscribes reached the provider and returned");
    let mut codes = [a.0, b.0];
    codes.sort();
    assert_eq!(
        codes,
        [StatusCode::OK, StatusCode::CONFLICT],
        "one wins, one is a 409: {a:?} / {b:?}"
    );
    let loser = if a.0 == StatusCode::CONFLICT { &a.1 } else { &b.1 };
    assert_eq!(loser["error"], "MM_ALREADY_SUBSCRIBED", "{loser}");
    let winner = if a.0 == StatusCode::OK { &a.1 } else { &b.1 };
    assert_eq!(only_row(&s.pool, &f).await.id, sub_id(winner));
    cleanup(&s.pool, &f).await;
}

/// The Stripe account the checkout tests' rows live on (not the creator's
/// current one): every Stripe call about such a row must go to it.
const ROW_ACCOUNT: &str = "acct_test_rowacct";

/// A row waiting on (or ended with) the Checkout Session `session`, its
/// objects on `ROW_ACCOUNT`, tagged `is_mock` as given.
async fn seed_checkout_row(
    pool: &PgPool,
    f: &Fixture,
    tier: Uuid,
    status: &str,
    session: &str,
    is_mock: bool,
) -> Uuid {
    let id = seed_row(pool, f, tier, status, session).await;
    sqlx::query("UPDATE mm_subscriptions SET stripe_account_id = $2, is_mock = $3 WHERE id = $1")
        .bind(id)
        .bind(ROW_ACCOUNT)
        .bind(is_mock)
        .execute(pool)
        .await
        .expect("row account");
    id
}

fn session_id(tag: &str) -> String {
    format!("cs_test_{tag}_{}", Uuid::new_v4().simple())
}

async fn try_cancel(s: &Server, f: &Fixture, id: Uuid) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .delete(format!("{}/_mm/client/v1/subscriptions/{id}", s.base))
        .bearer_auth(token(&f.subscriber))
        .send()
        .await
        .expect("cancel request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// The stub saw `method path`, sent to `ROW_ACCOUNT`.
fn saw_on_row_account(stub: &StubStripeApi, method: &str, path: &str) -> bool {
    stub.requests_with_account()
        .iter()
        .any(|(m, p, a)| m == method && p == path && a.as_deref() == Some(ROW_ACCOUNT))
}

#[tokio::test]
async fn cancel_expires_the_open_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_expire");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs = session_id("open");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert!(
        saw_on_row_account(&stub, "POST", &format!("/v1/checkout/sessions/{cs}/expire")),
        "the open checkout is expired on the row's account: {:?}",
        stub.requests_with_account()
    );
    assert_eq!(
        stub.checkout_session_status(&cs),
        "expired",
        "it can no longer be paid"
    );
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_after_a_paid_checkout_cancels_at_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_paid");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // The viewer paid a moment ago; the activation webhook has not arrived.
    let cs = session_id("paid");
    let sub_y = format!("sub_test_{}", Uuid::new_v4().simple());
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "complete", Some(&sub_y));
    let period_end = chrono::Utc::now().timestamp() + 30 * 86400;
    stub.put_subscription_in(
        Some(ROW_ACCOUNT),
        &sub_y,
        "active",
        false,
        period_end,
        "price_test",
    );
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert!(
        saw_on_row_account(&stub, "GET", &format!("/v1/checkout/sessions/{cs}")),
        "the refused expire is followed by a read of the session: {:?}",
        stub.requests_with_account()
    );
    assert!(
        saw_on_row_account(&stub, "DELETE", &format!("/v1/subscriptions/{sub_y}")),
        "the subscription the payment started is cancelled: {:?}",
        stub.requests_with_account()
    );
    assert_eq!(
        stub.subscription_status(&sub_y),
        "canceled",
        "Stripe stops billing"
    );
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_after_a_paid_checkout_keeps_the_row_until_stripe_cancels() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_paid_down");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs = session_id("paid");
    let sub_y = format!("sub_test_{}", Uuid::new_v4().simple());
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "complete", Some(&sub_y));
    let period_end = chrono::Utc::now().timestamp() + 30 * 86400;
    stub.put_subscription_in(
        Some(ROW_ACCOUNT),
        &sub_y,
        "active",
        false,
        period_end,
        "price_test",
    );
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;
    stub.fail_next_on("DELETE", 1);

    // The Stripe cancel fails: the row is not ended while Stripe still bills.
    let (code, body) = try_cancel(&s, &f, id).await;
    assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(only_row(&s.pool, &f).await.status, "incomplete");
    assert_eq!(stub.subscription_status(&sub_y), "active");

    // Trying again finishes both.
    let (code, body) = try_cancel(&s, &f, id).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(stub.subscription_status(&sub_y), "canceled");
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_keeps_the_row_when_stripe_is_down() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_down");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs = session_id("down");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;
    stub.fail_next_on("POST", 1);

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"], "MM_PAYMENT_FAILED", "{body}");
    assert!(
        stub.requests()
            .iter()
            .any(|(m, p, _)| m == "POST" && *p == format!("/v1/checkout/sessions/{cs}/expire")),
        "the expire was tried: {:?}",
        stub.requests()
    );
    let row = only_row(&s.pool, &f).await;
    assert_eq!(
        row.status, "incomplete",
        "nothing changes; the viewer can try again"
    );
    assert_eq!(row.cancelled_at, None);
    assert_eq!(stub.checkout_session_status(&cs), "open");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_keeps_the_row_when_stripe_refuses_to_expire_an_open_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_refused");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs = session_id("refused");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;
    // Stripe refuses the expire, and the session still reads `open`: it can
    // still be paid, so the refusal is the answer.
    stub.refuse_next_on("POST", 1);

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"], "MM_PAYMENT_FAILED", "{body}");
    assert!(
        saw_on_row_account(&stub, "GET", &format!("/v1/checkout/sessions/{cs}")),
        "the refused expire is followed by a read of the session: {:?}",
        stub.requests_with_account()
    );
    let row = only_row(&s.pool, &f).await;
    assert_eq!(row.status, "incomplete", "nothing changes; try again");
    assert_eq!(row.cancelled_at, None);
    assert_eq!(stub.checkout_session_status(&cs), "open");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_never_ends_a_row_a_subscribe_reused_meanwhile() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_reused");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs_a = session_id("a");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_a, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs_a, false).await;
    let mut expire = stub.hold_next("POST", &format!("/v1/checkout/sessions/{cs_a}/expire"));

    let cancel = tokio::spawn({
        let url = format!("{}/_mm/client/v1/subscriptions/{id}", s.base);
        let token = token(&f.subscriber);
        async move {
            let res = reqwest::Client::new()
                .delete(url)
                .bearer_auth(token)
                .send()
                .await
                .expect("cancel request");
            let status = res.status();
            (status, res.json::<Value>().await.unwrap_or(Value::Null))
        }
    });
    // While the cancel closes checkout A, a subscribe reuses the row with a
    // fresh checkout B, which can still be paid.
    expire.reached().await;
    let cs_b = session_id("b");
    sqlx::query(
        "UPDATE mm_subscriptions SET stripe_subscription_id = $2, updated_at = now()
         WHERE id = $1 AND status = 'incomplete'",
    )
    .bind(id)
    .bind(&cs_b)
    .execute(&s.pool)
    .await
    .expect("the concurrent reuse");
    expire.release();
    let (code, body) = cancel.await.expect("cancel task");

    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
    let row = only_row(&s.pool, &f).await;
    assert_eq!(
        (row.status.as_str(), row.stripe_subscription_id.as_deref()),
        ("incomplete", Some(cs_b.as_str())),
        "the row keeps the checkout that can still be paid"
    );
    assert_eq!(row.cancelled_at, None);
    assert_eq!(stub.checkout_session_status(&cs_a), "expired");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_of_an_unpaid_row_holding_a_stripe_subscription_cancels_it_at_stripe() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_incomplete_sub");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // A sync stored Stripe's `incomplete` subscription on the row: its first
    // payment is pending, and Stripe goes on with it unless it is cancelled.
    let sub_x = format!("sub_test_{}", Uuid::new_v4().simple());
    let period_end = chrono::Utc::now().timestamp() + 30 * 86400;
    stub.put_subscription_in(
        Some(ROW_ACCOUNT),
        &sub_x,
        "incomplete",
        false,
        period_end,
        "price_test",
    );
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &sub_x, false).await;

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert!(
        saw_on_row_account(&stub, "DELETE", &format!("/v1/subscriptions/{sub_x}")),
        "the subscription is cancelled on the row's account: {:?}",
        stub.requests_with_account()
    );
    assert_eq!(stub.subscription_status(&sub_x), "canceled");
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn reuse_expires_the_previous_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse_expire");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;

    // An abandoned checkout, and ended rows that still hold a session id.
    for (n, status) in ["incomplete", "cancelled", "expired"]
        .into_iter()
        .enumerate()
    {
        let cs_old = session_id("old");
        stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_old, "open", None);
        let id = seed_checkout_row(&s.pool, &f, tier, status, &cs_old, false).await;

        let (code, body) = subscribe(&s, &f, tier).await;

        assert_eq!(code, StatusCode::OK, "{status}: {body}");
        assert_eq!(sub_id(&body), id, "{status}: the row is reused");
        let expire = (
            "POST".to_string(),
            format!("/v1/checkout/sessions/{cs_old}/expire"),
        );
        let before = s.api_calls_before.lock().unwrap()[n].clone();
        assert!(
            before.contains(&expire),
            "{status}: the old checkout is expired before the new one is created: {before:?}"
        );
        assert!(
            saw_on_row_account(&stub, "POST", &expire.1),
            "{status}: on the row's account"
        );
        assert_eq!(stub.checkout_session_status(&cs_old), "expired", "{status}");
        let row = only_row(&s.pool, &f).await;
        assert_eq!(row.status, "incomplete", "{status}");
        assert_ne!(
            row.stripe_subscription_id.as_deref(),
            Some(cs_old.as_str()),
            "{status}"
        );
        sqlx::query("DELETE FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .execute(&s.pool)
            .await
            .unwrap();
    }
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn reuse_after_a_paid_previous_checkout_is_409() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse_paid");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // The abandoned-looking checkout was paid; its activation is on the way.
    let cs_old = session_id("paid");
    let sub_old = format!("sub_test_{}", Uuid::new_v4().simple());
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_old, "complete", Some(&sub_old));
    let period_end = chrono::Utc::now().timestamp() + 30 * 86400;
    stub.put_subscription_in(
        Some(ROW_ACCOUNT),
        &sub_old,
        "active",
        false,
        period_end,
        "price_test",
    );
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs_old, false).await;

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "MM_ALREADY_SUBSCRIBED", "{body}");
    assert!(
        s.checkouts.lock().unwrap().is_empty(),
        "no new checkout created"
    );
    assert_eq!(
        stub.subscription_status(&sub_old),
        "active",
        "the paid subscription is kept"
    );
    let row = only_row(&s.pool, &f).await;
    assert_eq!((row.id, row.status.as_str()), (id, "incomplete"));
    assert_eq!(
        row.stripe_subscription_id.as_deref(),
        Some(cs_old.as_str()),
        "the activation still finds it"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn reuse_of_an_ended_row_cancels_a_paid_previous_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse_ended_paid");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // Ended while unpaid, then its old checkout was paid: no activation will
    // come for an ended row, and Stripe bills a subscription nobody has here.
    let cs_old = session_id("stray");
    let sub_stray = format!("sub_test_{}", Uuid::new_v4().simple());
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_old, "complete", Some(&sub_stray));
    let period_end = chrono::Utc::now().timestamp() + 30 * 86400;
    stub.put_subscription_in(
        Some(ROW_ACCOUNT),
        &sub_stray,
        "active",
        false,
        period_end,
        "price_test",
    );
    let id = seed_checkout_row(&s.pool, &f, tier, "cancelled", &cs_old, false).await;

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(sub_id(&body), id);
    assert_eq!(
        stub.subscription_status(&sub_stray),
        "canceled",
        "the stray subscription is ended"
    );
    assert!(saw_on_row_account(
        &stub,
        "DELETE",
        &format!("/v1/subscriptions/{sub_stray}")
    ));
    assert_eq!(
        s.checkouts.lock().unwrap().len(),
        1,
        "the new checkout is created"
    );
    assert_eq!(only_row(&s.pool, &f).await.status, "incomplete");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn reuse_goes_on_when_the_old_checkout_cannot_be_closed() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse_down");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let cs_old = session_id("down");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_old, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs_old, false).await;
    stub.fail_next_on("POST", 1);

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(
        code,
        StatusCode::OK,
        "best effort: the viewer still gets a checkout: {body}"
    );
    assert_eq!(sub_id(&body), id);
    let before = s.api_calls_before.lock().unwrap()[0].clone();
    assert!(
        before.contains(&(
            "POST".to_string(),
            format!("/v1/checkout/sessions/{cs_old}/expire")
        )),
        "the expire was tried first: {before:?}"
    );
    assert_eq!(
        stub.checkout_session_status(&cs_old),
        "open",
        "the failed expire changed nothing"
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn mock_rows_make_no_stripe_call() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("mock_no_call");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // A sandbox row holding a `cs_` id that Stripe would know: only the mock
    // tag keeps the cancel and the reuse away from Stripe.
    let cs = session_id("mock");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, true).await;
    sandbox(&s.pool, &f, false).await;

    let (code, body) = try_cancel(&s, &f, id).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");

    let (code, body) = subscribe(&s, &f, tier).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!((sub_id(&body), body["is_mock"].clone()), (id, json!(true)));

    assert!(
        stub.requests().is_empty(),
        "no Stripe call: {:?}",
        stub.requests()
    );
    assert_eq!(stub.checkout_session_status(&cs), "open");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn cancel_on_a_disconnected_account_makes_no_stripe_call() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("cancel_deauthorized");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // An account of this test's own (a deauthorized `ROW_ACCOUNT` would leak
    // into the other tests if this one failed before its cleanup).
    let account = format!("acct_test_gone{}", Uuid::new_v4().simple());
    // The creator disconnected the account the unpaid row lives on, as
    // `account.application.deauthorized` records it. Nothing marks the row
    // itself: only live rows get the disconnect notice.
    sqlx::query(
        "UPDATE mm_creator_profiles
         SET stripe_account_id = $2, stripe_deauthorized_at = now(), onboarding_complete = false
         WHERE user_id = $1",
    )
    .bind(&f.creator)
    .bind(&account)
    .execute(&s.pool)
    .await
    .expect("deauthorize the creator's account");
    let cs = session_id("deauthorized");
    stub.put_checkout_session_in(Some(&account), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "incomplete", &cs, false).await;
    sqlx::query("UPDATE mm_subscriptions SET stripe_account_id = $2 WHERE id = $1")
        .bind(id)
        .bind(&account)
        .execute(&s.pool)
        .await
        .expect("row on the disconnected account");

    let (code, body) = try_cancel(&s, &f, id).await;

    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(only_row(&s.pool, &f).await.status, "cancelled");
    assert!(
        stub.requests().is_empty(),
        "no Stripe call: {:?}",
        stub.requests()
    );
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn reuse_of_a_disconnected_row_makes_no_stripe_call_for_its_checkout() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("reuse_disconnected");
    let tier = onboarded_creator_with_tier(&s.pool, &f).await;
    // An ended row marked disconnected that still holds a session id.
    let cs_old = session_id("disconnected");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_old, "open", None);
    let id = seed_checkout_row(&s.pool, &f, tier, "cancelled", &cs_old, false).await;
    sqlx::query("UPDATE mm_subscriptions SET disconnect_notice_sent_at = now() WHERE id = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .expect("mark the row disconnected");

    let (code, body) = subscribe(&s, &f, tier).await;

    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(sub_id(&body), id);
    let session_calls: Vec<_> = stub
        .requests_with_account()
        .into_iter()
        .filter(|(_, p, _)| p.starts_with("/v1/checkout/sessions"))
        .collect();
    assert!(
        session_calls.is_empty(),
        "no call about the old checkout: {session_calls:?}"
    );
    assert_eq!(stub.checkout_session_status(&cs_old), "open");
    cleanup(&s.pool, &f).await;
}

/// The tier says how far a subscription reaches, not the sheet it was bought
/// on: a creator-wide tier is one subscription, whichever room the request
/// names, so nobody pays the same creator for it twice.
#[tokio::test]
async fn a_creator_wide_tier_is_never_sold_twice_to_one_viewer() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let other_room = format!("!rs_other_{}:s", Uuid::new_v4().simple());

    for (tag, first_named, then_named) in [
        ("locked_then_sheet", true, None),
        ("sheet_then_locked", false, Some("this")),
        ("locked_in_two_rooms", true, Some("other")),
    ] {
        let f = fixture(tag);
        onboarded_creator_with_tier(&s.pool, &f).await;
        let tier = creator_wide_tier(&s.pool, &f, 1).await;
        let pricier = creator_wide_tier(&s.pool, &f, 2).await;
        let sold_before = s.checkouts.lock().unwrap().len();

        let (code, body) = subscribe_from(&s, &f, tier, first_named.then_some(&*f.room)).await;
        assert_eq!(code, StatusCode::OK, "{tag}: first subscribe: {body}");
        let session = only_row(&s.pool, &f).await.stripe_subscription_id.unwrap();
        pay(&s, &session, sold_before).await;
        assert_eq!(only_row(&s.pool, &f).await.status, "active", "{tag}");

        let then = then_named.map(|r| if r == "this" { f.room.as_str() } else { other_room.as_str() });
        for (tier, which) in [(tier, "the same tier"), (pricier, "a higher tier")] {
            let (code, body) = subscribe_from(&s, &f, tier, then).await;
            assert_eq!(code, StatusCode::CONFLICT, "{tag}: {which}: {body}");
            assert_eq!(body["error"], "MM_ALREADY_SUBSCRIBED", "{tag}: {which}: {body}");
        }
        assert_eq!(
            s.checkouts.lock().unwrap().len(),
            sold_before + 1,
            "{tag}: only one checkout was ever created"
        );
        assert_eq!(only_row(&s.pool, &f).await.status, "active", "{tag}");
        cleanup(&s.pool, &f).await;
    }
}

/// Rows from before the tier decided the scope: a creator-wide tier stored
/// under the room it was bought in. While one is live it refuses a new
/// subscribe; once it has ended it is reused, and then covers every room.
#[tokio::test]
async fn an_older_row_kept_under_a_room_counts_for_its_creator_wide_tier() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("older_row");
    onboarded_creator_with_tier(&s.pool, &f).await;
    let tier = creator_wide_tier(&s.pool, &f, 1).await;

    for status in ["active", "past_due"] {
        let id = seed_row(&s.pool, &f, tier, status, &format!("sub_test_{}", Uuid::new_v4().simple())).await;
        let (code, body) = subscribe_from(&s, &f, tier, None).await;
        assert_eq!(code, StatusCode::CONFLICT, "{status}: {body}");
        assert!(s.checkouts.lock().unwrap().is_empty(), "{status}: no checkout created");
        sqlx::query("DELETE FROM mm_subscriptions WHERE id = $1").bind(id).execute(&s.pool).await.unwrap();
    }

    let id = seed_row(&s.pool, &f, tier, "cancelled", "sub_test_ended").await;
    let (code, body) = subscribe_from(&s, &f, tier, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(sub_id(&body), id, "the ended row is reused");
    let room: Option<String> = sqlx::query_scalar("SELECT room_id FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(room, None, "a creator-wide tier is kept without a room");
    cleanup(&s.pool, &f).await;
}

/// V025 keeps a room's own tiers apart from the creator-wide ones, so a
/// viewer may hold one of each. The room tier counts for its room even when
/// the request names none.
#[tokio::test]
async fn a_rooms_own_tier_stays_apart_from_the_creator_wide_one() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("two_scopes");
    let room_tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let everywhere = creator_wide_tier(&s.pool, &f, 1).await;

    let (code, body) = subscribe_from(&s, &f, everywhere, None).await;
    assert_eq!(code, StatusCode::OK, "creator-wide: {body}");
    let session = only_row(&s.pool, &f).await.stripe_subscription_id.unwrap();
    pay(&s, &session, 0).await;

    let (code, body) = subscribe_from(&s, &f, room_tier, None).await;
    assert_eq!(code, StatusCode::OK, "the room's own tier: {body}");
    let id = sub_id(&body);
    let room: Option<String> = sqlx::query_scalar("SELECT room_id FROM mm_subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(room.as_deref(), Some(f.room.as_str()), "kept under the tier's room");
    assert_eq!(rows(&s.pool, &f).await.len(), 2);
    cleanup(&s.pool, &f).await;
}

/// The other older shape: a room's own tier stored without a room, which a
/// request that named none used to make. It is still that tier, once.
#[tokio::test]
async fn a_rooms_own_tier_stored_without_a_room_is_not_sold_again() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("roomless");
    let room_tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let id = seed_row(&s.pool, &f, room_tier, "active", "sub_test_roomless").await;
    sqlx::query("UPDATE mm_subscriptions SET room_id = NULL WHERE id = $1")
        .bind(id)
        .execute(&s.pool)
        .await
        .unwrap();

    for room in [None, Some(f.room.as_str())] {
        let (code, body) = subscribe_from(&s, &f, room_tier, room).await;
        assert_eq!(code, StatusCode::CONFLICT, "naming {room:?}: {body}");
    }
    assert!(s.checkouts.lock().unwrap().is_empty(), "no checkout created");
    cleanup(&s.pool, &f).await;
}

async fn change_tier(s: &Server, f: &Fixture, id: Uuid, tier: Uuid) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/subscriptions/{id}/change-tier", s.base))
        .bearer_auth(token(&f.subscriber))
        .json(&json!({ "tier_id": tier }))
        .send()
        .await
        .expect("change-tier request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// Changing the tier keeps the scope. Across scopes one call would open every
/// room for a room's tier, or make a second subscription to the same
/// creator-wide tiers out of a room's.
#[tokio::test]
async fn changing_the_tier_never_changes_which_rooms_it_is_for() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("change_scope");
    let room_tier = onboarded_creator_with_tier(&s.pool, &f).await;
    let everywhere = creator_wide_tier(&s.pool, &f, 1).await;
    let higher = creator_wide_tier(&s.pool, &f, 2).await;
    // An older row: a creator-wide tier under the room it was bought in.
    let id = seed_row(&s.pool, &f, everywhere, "active", "mock_change_scope").await;

    let (code, body) = change_tier(&s, &f, id, room_tier).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "to a room's tier: {body}");
    assert_eq!(row_tier(&s.pool, id).await, everywhere, "nothing changed");

    let (code, body) = change_tier(&s, &f, id, higher).await;
    assert_eq!(code, StatusCode::OK, "to a higher creator-wide tier: {body}");
    assert_eq!(row_tier(&s.pool, id).await, higher);

    sqlx::query("UPDATE mm_subscriptions SET tier_id = $2 WHERE id = $1")
        .bind(id)
        .bind(room_tier)
        .execute(&s.pool)
        .await
        .unwrap();
    let (code, body) = change_tier(&s, &f, id, everywhere).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "from a room's tier: {body}");
    cleanup(&s.pool, &f).await;
}

/// The client goes on with the id it resumed, also when an older row of the
/// same creator could be reused as well.
#[tokio::test]
async fn resume_starts_again_on_the_very_row_it_names() {
    let _file = file_lock().lock().await;
    let Some(s) = start(None).await else { return };
    let f = fixture("resume_row");
    onboarded_creator_with_tier(&s.pool, &f).await;
    let tier = creator_wide_tier(&s.pool, &f, 1).await;
    let under_room = seed_row(&s.pool, &f, tier, "cancelled", "sub_test_under_room").await;
    let creator_wide: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscriptions
            (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         VALUES ($1, $2, $3, 'cancelled', now()) RETURNING id",
    )
    .bind(&f.subscriber)
    .bind(&f.creator)
    .bind(tier)
    .fetch_one(&s.pool)
    .await
    .unwrap();

    for id in [under_room, creator_wide] {
        let res = reqwest::Client::new()
            .post(format!("{}/_mm/client/v1/subscriptions/{id}/resume", s.base))
            .bearer_auth(token(&f.subscriber))
            .send()
            .await
            .expect("resume request");
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(sub_id(&body), id, "{body}");
        // Never paid; the next round resumes the other row.
        sqlx::query("UPDATE mm_subscriptions SET status = 'cancelled' WHERE id = $1")
            .bind(id)
            .execute(&s.pool)
            .await
            .unwrap();
    }
    assert_eq!(rows(&s.pool, &f).await.len(), 2, "no third row");
    cleanup(&s.pool, &f).await;
}

// ---- a free tier after an attempt to pay ----------------------------------
//
// The row keeps nothing of Stripe then. So whatever could still be paid or
// charged has to be over before: nothing here would know of it.

#[tokio::test]
async fn a_free_tier_closes_the_open_checkout_first() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("free_open");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    let cs = session_id("open");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    let id = seed_checkout_row(&s.pool, &f, paid, "incomplete", &cs, false).await;

    let (code, body) = subscribe(&s, &f, free).await;

    assert_eq!((code, sub_id(&body)), (StatusCode::OK, id), "{body}");
    assert_eq!(stub.checkout_session_status(&cs), "expired", "it can no longer be paid");
    let row = only_row(&s.pool, &f).await;
    assert_eq!((row.status.as_str(), row.stripe_subscription_id), ("active", None));
    cleanup(&s.pool, &f).await;
}

/// Taken all the same, the old page could be paid afterwards, and Stripe would charge every month
/// for a subscription nobody finds.
#[tokio::test]
async fn no_free_tier_while_the_old_checkout_cannot_be_closed() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("free_down");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    let cs = session_id("down");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    seed_checkout_row(&s.pool, &f, paid, "incomplete", &cs, false).await;
    stub.fail_next_on("POST", 1);

    let (code, body) = subscribe(&s, &f, free).await;

    assert_eq!((code, &body["error"]), (StatusCode::PAYMENT_REQUIRED, &json!("MM_PAYMENT_FAILED")), "{body}");
    let row = only_row(&s.pool, &f).await;
    assert_eq!(
        (row.status.as_str(), row.stripe_subscription_id.as_deref()),
        ("incomplete", Some(cs.as_str())),
        "a payment of the old checkout still finds the row"
    );

    // A day later nobody can pay it any more, whether Stripe answers or not.
    sqlx::query("UPDATE mm_subscriptions SET updated_at = now() - interval '25 hours' WHERE id = $1")
        .bind(row.id)
        .execute(&s.pool)
        .await
        .unwrap();
    stub.fail_next_on("POST", 1);
    let (code, body) = subscribe(&s, &f, free).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn a_free_tier_never_writes_over_a_checkout_made_meanwhile() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("free_race");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    let cs_a = session_id("a");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_a, "open", None);
    let id = seed_checkout_row(&s.pool, &f, paid, "incomplete", &cs_a, false).await;
    let mut expire = stub.hold_next("POST", &format!("/v1/checkout/sessions/{cs_a}/expire"));

    let cs_b = session_id("b");
    let meanwhile = async {
        expire.reached().await;
        sqlx::query("UPDATE mm_subscriptions SET stripe_subscription_id = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(&cs_b)
            .execute(&s.pool)
            .await
            .expect("another subscribe gives out checkout B");
        expire.release();
    };
    let ((code, body), ()) = tokio::join!(subscribe(&s, &f, free), meanwhile);

    assert_eq!((code, &body["error"]), (StatusCode::BAD_REQUEST, &json!("MM_INVALID_REQUEST")), "{body}");
    let row = only_row(&s.pool, &f).await;
    assert_eq!(
        (row.status.as_str(), row.stripe_subscription_id.as_deref()),
        ("incomplete", Some(cs_b.as_str())),
        "the row keeps the checkout that can still be paid"
    );
    cleanup(&s.pool, &f).await;
}

/// The creator lets people into the free tier `free`.
async fn people_ask(pool: &PgPool, free: Uuid) {
    sqlx::query("UPDATE mm_subscription_tiers SET needs_approval = true WHERE id = $1")
        .bind(free)
        .execute(pool)
        .await
        .expect("a tier people are let into");
}

#[tokio::test]
async fn a_tier_that_refuses_leaves_the_open_checkout_alone() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("ask_first");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    people_ask(&s.pool, free).await;
    let cs = session_id("kept");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs, "open", None);
    seed_checkout_row(&s.pool, &f, paid, "incomplete", &cs, false).await;

    let (code, body) = subscribe(&s, &f, free).await;

    assert_eq!((code, &body["error"]), (StatusCode::FORBIDDEN, &json!("MM_PERMISSION_DENIED")), "{body}");
    assert_eq!(stub.checkout_session_status(&cs), "open", "it can still be paid");
    cleanup(&s.pool, &f).await;
}

/// The creator says yes just when the other one goes to pay after all.
#[tokio::test]
async fn a_yes_that_comes_to_nothing_leaves_the_request() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("ask_race");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    people_ask(&s.pool, free).await;
    let cs_a = session_id("a");
    stub.put_checkout_session_in(Some(ROW_ACCOUNT), &cs_a, "open", None);
    let id = seed_checkout_row(&s.pool, &f, paid, "incomplete", &cs_a, false).await;
    let request: Uuid = sqlx::query_scalar(
        "INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id)
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(&f.creator)
    .bind(&f.subscriber)
    .bind(free)
    .fetch_one(&s.pool)
    .await
    .expect("a request");
    let mut expire = stub.hold_next("POST", &format!("/v1/checkout/sessions/{cs_a}/expire"));

    let meanwhile = async {
        expire.reached().await;
        sqlx::query("UPDATE mm_subscriptions SET stripe_subscription_id = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(session_id("b"))
            .execute(&s.pool)
            .await
            .expect("another subscribe gives out checkout B");
        expire.release();
    };
    let yes = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/creator/me/tier-requests/{request}/accept", s.base))
        .bearer_auth(token(&f.creator))
        .send();
    let (answer, ()) = tokio::join!(yes, meanwhile);

    assert_eq!(answer.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(only_row(&s.pool, &f).await.status, "incomplete");
    let waits: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mm_tier_requests WHERE id = $1)")
        .bind(request)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert!(waits, "it was not answered");
    cleanup(&s.pool, &f).await;
}

/// `expired` is what Stripe calls unpaid: its last invoice can still be paid, and then it goes on.
#[tokio::test]
async fn a_free_tier_ends_what_stripe_still_has_of_an_unpaid_one() {
    let _file = file_lock().lock().await;
    let stub = StubStripeApi::start().await;
    let Some(s) = start_with(None, Some(&stub)).await else {
        return;
    };
    let f = fixture("free_unpaid");
    let paid = onboarded_creator_with_tier(&s.pool, &f).await;
    let free = free_tier(&s.pool, &f).await;
    let sub = format!("sub_test_{}", Uuid::new_v4().simple());
    let period_end = chrono::Utc::now().timestamp() - 86400;
    stub.put_subscription_in(Some(ROW_ACCOUNT), &sub, "unpaid", false, period_end, "price_test");
    seed_checkout_row(&s.pool, &f, paid, "expired", &sub, false).await;

    stub.fail_next_on("DELETE", 1);
    let (code, body) = subscribe(&s, &f, free).await;
    assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "Stripe did not answer: {body}");
    assert_eq!(only_row(&s.pool, &f).await.stripe_subscription_id.as_deref(), Some(sub.as_str()));

    let (code, body) = subscribe(&s, &f, free).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(stub.subscription_status(&sub), "canceled");
    assert_eq!(only_row(&s.pool, &f).await.status, "active");
    cleanup(&s.pool, &f).await;
}
