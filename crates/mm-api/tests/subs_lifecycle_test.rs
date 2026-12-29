//! GA subscription lifecycle (TWITCH-70): failed renewal -> past_due with
//! grace, invoice.paid revives + records the receipt, subscription.updated
//! syncs status/period/pending-cancel, and a refund revokes at once.
//! Signed webhooks against a real AppState + Postgres; skipped without
//! `MM_DATABASE_URL` like the other DB tests.

use std::collections::HashMap;
use std::sync::Arc;

use hmac::{Hmac, Mac};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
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

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const WEBHOOK_SECRET: &str = "whsec_test_0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

struct Server {
    base: String,
    state: SharedState,
    pool: PgPool,
}

async fn start() -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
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
    // Tier badge_url writes check same-host URLs against this host.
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
        stripe_client: None,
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
        creator: format!("@pc_creator_{tag}_{n}:s"),
        subscriber: format!("@pc_viewer_{tag}_{n}:s"),
        rooms: [format!("!pc_{tag}_a_{n}:s"), format!("!pc_{tag}_b_{n}:s")],
    }
}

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



fn assert_paid(p: &TierPermissions, when: &str) {
    assert!(p.can_watch_recordings, "{when}: can_watch_recordings");
    assert!(p.can_join_live, "{when}: can_join_live");
}

fn assert_unpaid(p: &TierPermissions, when: &str) {
    assert!(!p.can_watch_recordings, "{when}: can_watch_recordings");
    assert!(!p.can_join_live, "{when}: can_join_live");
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

fn charge_refunded(invoice_id: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "id": format!("ch_test_{}", Uuid::new_v4().simple()),
        "object": "charge",
        "amount": 500,
        "amount_captured": 500,
        "amount_refunded": 500,
        "currency": "usd",
        "customer": "cus_test",
        "invoice": invoice_id,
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
        "created": now,
    })
}

async fn sub_row(pool: &PgPool, stripe_id: &str) -> (String, bool, Option<String>) {
    sqlx::query_as::<_, (String, bool, Option<String>)>(
        "SELECT status, cancel_at_period_end, last_invoice_url FROM mm_subscriptions WHERE stripe_subscription_id = $1",
    )
    .bind(stripe_id)
    .fetch_one(pool)
    .await
    .expect("subscription row")
}

#[tokio::test]
async fn failed_renewal_goes_past_due_then_paid_invoice_revives() {
    let Some(s) = start().await else { return };
    let f = fixture("ga_fail");
    let room = f.rooms[0].as_str();
    let tier = paid_tier(&s.pool, &f.creator, Some(room)).await;
    let stripe_sub = format!("sub_test_{}", Uuid::new_v4().simple());
    subscription(&s.pool, &f, Some(room), tier, "active", &stripe_sub).await;
    assert_paid(&perms(&s, &f, room).await, "while subscribed");

    let inv = format!("in_test_{}", Uuid::new_v4().simple());
    send_webhook(&s, "invoice.payment_failed", invoice(&stripe_sub, &inv)).await;
    let (status, _, url) = sub_row(&s.pool, &stripe_sub).await;
    assert_eq!(status, "past_due");
    assert_eq!(url.as_deref(), Some("https://invoice.stripe.com/i/test"));
    // Grace: access continues right after the failure.
    assert_paid(&perms(&s, &f, room).await, "in past_due grace");

    send_webhook(&s, "invoice.paid", invoice(&stripe_sub, &inv)).await;
    let (status, _, _) = sub_row(&s.pool, &stripe_sub).await;
    assert_eq!(status, "active");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn subscription_updated_records_pending_cancellation() {
    let Some(s) = start().await else { return };
    let f = fixture("ga_upd");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let stripe_sub = format!("sub_test_{}", Uuid::new_v4().simple());
    subscription(&s.pool, &f, None, tier, "active", &stripe_sub).await;

    send_webhook(
        &s,
        "customer.subscription.updated",
        subscription_updated(&stripe_sub, true),
    )
    .await;
    let (status, cancel_at_end, _) = sub_row(&s.pool, &stripe_sub).await;
    assert_eq!(status, "active", "pending cancellation keeps the period");
    assert!(cancel_at_end);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn refund_revokes_access_at_once() {
    let Some(s) = start().await else { return };
    let f = fixture("ga_refund");
    let room = f.rooms[0].as_str();
    let tier = paid_tier(&s.pool, &f.creator, Some(room)).await;
    let stripe_sub = format!("sub_test_{}", Uuid::new_v4().simple());
    subscription(&s.pool, &f, Some(room), tier, "active", &stripe_sub).await;
    assert_paid(&perms(&s, &f, room).await, "while subscribed");

    // Record the receipt first (the refund matches on it), then refund it.
    let inv = format!("in_test_{}", Uuid::new_v4().simple());
    send_webhook(&s, "invoice.paid", invoice(&stripe_sub, &inv)).await;
    send_webhook(&s, "charge.refunded", charge_refunded(&inv)).await;

    let (status, _, _) = sub_row(&s.pool, &stripe_sub).await;
    assert_eq!(status, "cancelled");
    assert_unpaid(&perms(&s, &f, room).await, "right after refund");
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn resume_clears_pending_cancellation_and_change_tier_swaps() {
    let Some(s) = start().await else { return };
    let f = fixture("ga_resume");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let tier2 = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, tier_level, name, price_cents, currency,
             perks_json, permissions, is_active)
         VALUES ($1, NULL, 2, 'Fan', 900, 'usd', '[]'::jsonb, $2, true)
         RETURNING id",
    )
    .bind(&f.creator)
    .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
    .fetch_one(&s.pool)
    .await
    .expect("second tier");
    let stripe_sub = format!("sub_test_{}", Uuid::new_v4().simple());
    let sub_id = subscription(&s.pool, &f, None, tier, "active", &stripe_sub).await;
    sqlx::query("UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE id = $1")
        .bind(sub_id)
        .execute(&s.pool)
        .await
        .unwrap();

    let (token, _) = mm_core::auth::issue_session_token(&f.subscriber, JWT_KEY).unwrap();
    let client = reqwest::Client::new();

    // Non-owner is refused.
    let (other, _) = mm_core::auth::issue_session_token("@pc_other:s", JWT_KEY).unwrap();
    let res = client
        .post(format!("{}/_mm/client/v1/subscriptions/{sub_id}/resume", s.base))
        .bearer_auth(other)
        .send()
        .await
        .unwrap();
    // The API maps MM_FORBIDDEN to 401 (see mm-api error.rs); either way
    // the non-owner is refused before anything changes.
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Resume clears the pending cancellation.
    let res = client
        .post(format!("{}/_mm/client/v1/subscriptions/{sub_id}/resume", s.base))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "resume accepted");
    let (_, cancel_at_end, _) = sub_row(&s.pool, &stripe_sub).await;
    assert!(!cancel_at_end, "pending cancellation cleared");

    // Change tier swaps the row's tier.
    let res = client
        .post(format!(
            "{}/_mm/client/v1/subscriptions/{sub_id}/change-tier",
            s.base
        ))
        .bearer_auth(&token)
        .json(&json!({ "tier_id": tier2 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "change-tier accepted");
    let now_tier: Uuid = sqlx::query_scalar(
        "SELECT tier_id FROM mm_subscriptions WHERE id = $1",
    )
    .bind(sub_id)
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(now_tier, tier2);
    cleanup(&s.pool, &f).await;
}

#[tokio::test]
async fn subscription_list_carries_receipt_and_self_service_fields() {
    let Some(s) = start().await else { return };
    let f = fixture("ga_receipt");
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let stripe_sub = format!("sub_test_{}", Uuid::new_v4().simple());
    subscription(&s.pool, &f, None, tier, "active", &stripe_sub).await;
    let inv = format!("in_test_{}", Uuid::new_v4().simple());
    send_webhook(&s, "invoice.paid", invoice(&stripe_sub, &inv)).await;

    let (token, _) = mm_core::auth::issue_session_token(&f.subscriber, JWT_KEY).unwrap();
    let res = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/subscriptions", s.base))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();
    let sub = &body["subscriptions"][0];
    assert_eq!(sub["receipt_url"], "https://invoice.stripe.com/i/test");
    assert_eq!(sub["cancel_at_period_end"], false);
    assert_eq!(sub["price_cents"], 500);
    assert_eq!(sub["status"], "active");
    cleanup(&s.pool, &f).await;
}

async fn tier_badge(pool: &PgPool, tier: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT badge_url FROM mm_subscription_tiers WHERE id = $1")
        .bind(tier)
        .fetch_one(pool)
        .await
        .expect("read badge_url")
}

#[tokio::test]
async fn tier_update_takes_only_https_or_empty_badge_url() {
    let Some(s) = start().await else { return };
    let f = fixture("badge_upd");
    let other = Fixture {
        creator: format!("{}_other", f.creator),
        subscriber: String::new(),
        rooms: [String::new(), String::new()],
    };
    let tier = paid_tier(&s.pool, &f.creator, None).await;
    let other_tier = paid_tier(&s.pool, &other.creator, None).await;
    let (token, _) = mm_core::auth::issue_session_token(&f.creator, JWT_KEY).unwrap();
    let client = reqwest::Client::new();
    let url = format!("{}/_mm/client/v1/creator/tiers/{tier}", s.base);
    let put = |body: Value| client.put(&url).bearer_auth(&token).json(&body).send();

    let res = put(json!({"badge_url": "http://x.example/b.png"}))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], "MM_INVALID_REQUEST");
    assert_eq!(
        tier_badge(&s.pool, tier).await,
        None,
        "refused write left the row alone"
    );

    // On this server's host only an uploaded badge image is accepted.
    let res =
        put(json!({"badge_url": "https://mm.example/_matrix/media/v3/download/mm.example/x"}))
            .await
            .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], "MM_INVALID_REQUEST");
    assert_eq!(
        body["message"],
        "Badge images on this server must be uploaded with the badge upload."
    );
    assert_eq!(tier_badge(&s.pool, tier).await, None);

    let good = format!(
        "https://mm.example/_mm/client/v1/media/badges/{}.png",
        "ab".repeat(32)
    );
    let res = put(json!({"badge_url": good})).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        tier_badge(&s.pool, tier).await.as_deref(),
        Some(good.as_str())
    );

    let res = put(json!({"badge_url": ""})).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(tier_badge(&s.pool, tier).await.as_deref(), Some(""));

    let res = put(json!({"name": "Renamed"})).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(tier_badge(&s.pool, tier).await.as_deref(), Some(""));

    // A non-owner is told exactly what the constant says.
    let res = client
        .put(format!(
            "{}/_mm/client/v1/creator/tiers/{other_tier}",
            s.base
        ))
        .bearer_auth(&token)
        .json(&json!({"badge_url": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], "MM_FORBIDDEN");
    assert_eq!(body["message"], mm_api::monetization::NOT_YOUR_TIER);

    cleanup(&s.pool, &f).await;
    cleanup(&s.pool, &other).await;
}

#[tokio::test]
async fn tier_create_refuses_a_bad_badge_url_before_onboarding() {
    let Some(s) = start().await else { return };
    let f = fixture("badge_new");
    let (token, _) = mm_core::auth::issue_session_token(&f.creator, JWT_KEY).unwrap();
    let res = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/creator/tiers", s.base))
        .bearer_auth(&token)
        .json(&json!({
            "name": "Gold", "tier_level": 1, "price_cents": 500,
            "badge_url": "javascript:alert(1)"
        }))
        .send()
        .await
        .unwrap();
    // 400 from the badge check, not 412 MM_CREATOR_NOT_ONBOARDED.
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"], "MM_INVALID_REQUEST");
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mm_subscription_tiers WHERE creator_user_id = $1")
            .bind(&f.creator)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(n, 0);
    cleanup(&s.pool, &f).await;
}
