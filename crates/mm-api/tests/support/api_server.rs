//! The client and admin routers over a full `AppState` and a real Postgres, with a stub
//! homeserver: for tests that must go through the HTTP routes rather than a helper.
//!
//! Payments and subscriptions are on, and entitlements come from the real service, so a
//! subscription row in the database is what admits a subscriber.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use serde_json::{Value, json};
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
use mm_core::types::{RoomId, UserId};
use mm_db::models::{Recording, Stream};
use mm_db::test_support::require_or_try_pool;
use mm_db::{Database, PgDatabase};
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_payment::EntitlementService;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;

use super::stub_homeserver::{self, StubHomeserver};

pub const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
pub const ADMIN_TOKEN: &str = "api-server-test-admin-token-0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

pub struct ApiServer {
    client_base: String,
    admin_base: String,
    pub root: String,
    pub pool: PgPool,
    pub db: PgDatabase,
    pub homeserver: Arc<StubHomeserver>,
    pub state: SharedState,
}

/// Fresh ids per test, so tests sharing the database never see each other's rows.
pub fn user(role: &str) -> String {
    format!("@{role}-{}:hs", Uuid::new_v4().simple())
}

/// `None` (skip the test) without a database, unless `MM_REQUIRE_DB` makes that a failure.
pub async fn start() -> Option<ApiServer> {
    start_with(|_| {}).await
}

/// [`start`], with `edit` applied to the config the server runs on.
pub async fn start_with(edit: impl FnOnce(&mut Config)) -> Option<ApiServer> {
    start_custom(edit, |_| {}).await
}

/// [`start_custom`], as a server runs with `monetization.enabled = false`. It still has a Stripe
/// client, as with a key that is stored: with it, too, nothing may be sold.
pub async fn start_without_payments(
    edit: impl FnOnce(&mut Config),
    replace: impl FnOnce(&mut AppState),
) -> Option<ApiServer> {
    start_custom(
        |config| {
            config.monetization.enabled = false;
            edit(config);
        },
        |state| {
            state.payments_on = false;
            state.stripe_client = Some(stripe::Client::from_url(DEAD, "sk_test_stored"));
            state.entitlement_service = None;
            replace(state);
        },
    )
    .await
}

/// [`start_with`], with `replace` swapping parts of the state, such as the media servers.
pub async fn start_custom(
    edit: impl FnOnce(&mut Config),
    replace: impl FnOnce(&mut AppState),
) -> Option<ApiServer> {
    let pool = require_or_try_pool().await?;
    static MIGRATED: OnceLock<Mutex<bool>> = OnceLock::new();
    {
        let mut migrated = MIGRATED.get_or_init(|| Mutex::new(false)).lock().await;
        if !*migrated {
            mm_db::run_pg_migrations(&pool).await.expect("migrations");
            *migrated = true;
        }
    }
    let (homeserver, homeserver_url) = stub_homeserver::spawn().await;

    // The settings service imports its base config into the shared database: boot it with
    // the plain config the other AppState tests use, and give the state its own handle.
    let mut config = Config::default();
    config.matrix.homeserver_url = DEAD.into();
    config.sfu.livekit_url = Some(DEAD.into());
    let settings = SettingsService::boot(
        pool.clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");
    config.matrix.homeserver_url = homeserver_url.clone();
    config.matrix.synapse_admin_token = "synapse-admin".into();
    config.monetization.enabled = true;
    config.monetization.subscriptions_enabled = true;
    config.jwt_signing_key = JWT_KEY.into();
    config.server.public_url = Some("https://mm.example".into());
    edit(&mut config);

    let hs_client =
        HomeserverClient::new(homeserver_url.clone(), String::new(), "@bot:example.org".into());
    let mut state = AppState {
        sfu: Box::new(CircuitBreakerAdapter::new(LiveKitAdapter::new(
            DEAD.into(),
            "key".into(),
            "secret".into(),
            None,
        ))),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(PgDatabase::from_pool(pool.clone())),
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
        entitlement_service: Some(Arc::new(EntitlementService::new(pool.clone(), None, None))),
        redis: None,
        ad_engine: None,
        switch_pool: None,
        broadcast_servers: Arc::new(mm_api::broadcast_servers::SnapshotCell::new()),
        ad_switches: Arc::new(Mutex::new(HashMap::new())),
        signup_limiter: mm_api::rate_limit::LiveQuotaLimiter::new(5),
        signup_avail_limiter: mm_api::rate_limit::SignupRateLimiter::new(60),
        synapse_admin: Arc::new(mm_core::synapse_admin::SynapseAdminClient::new(
            DEAD,
            String::new(),
        )),
        db_pool: pool.clone(),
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
        media_storage: Arc::new(mm_core::media::LocalStorage::new(
            std::env::temp_dir().join("mm-test-media"),
        )),
    };
    replace(&mut state);
    let state: SharedState = Arc::new(state);

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let root = serve(mm_api::client_router(state.clone()).layer(axum::Extension(auth.clone()))).await;
    let admin = serve(mm_api::admin_router(state.clone()).layer(axum::Extension(auth))).await;
    Some(ApiServer {
        client_base: format!("{root}/_mm/client/v1"),
        admin_base: format!("{admin}/_mm/admin/v1"),
        root,
        db: PgDatabase::from_pool(pool.clone()),
        pool,
        homeserver,
        state,
    })
}

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

impl ApiServer {
    /// A client API call as `who` (`None`: no login). The body is `Null` when it is not JSON.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let token = who.map(|u| mm_core::auth::issue_session_token(u, JWT_KEY).unwrap().0);
        send(method, &format!("{}{path}", self.client_base), token, body).await
    }

    /// [`Self::call`] from an app that names itself `client` (`X-MM-Client`).
    pub async fn call_from(
        &self,
        client: &str,
        method: &str,
        path: &str,
        who: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let token = who.map(|u| mm_core::auth::issue_session_token(u, JWT_KEY).unwrap().0);
        let url = format!("{}{path}", self.client_base);
        answer(request(method, &url, token, body).header("X-MM-Client", client)).await
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!("{}/{path}", self.admin_base)
    }

    /// An admin API `GET` with the admin token.
    pub async fn admin_get(&self, path: &str) -> (StatusCode, Value) {
        send("GET", &format!("{}{path}", self.admin_base), Some(ADMIN_TOKEN.into()), None).await
    }

    /// An admin API `DELETE` with the admin token.
    pub async fn admin_delete(&self, path: &str) -> (StatusCode, Value) {
        send("DELETE", &format!("{}{path}", self.admin_base), Some(ADMIN_TOKEN.into()), None).await
    }

    /// An admin API `PUT` with the admin token.
    pub async fn admin_put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        send("PUT", &format!("{}{path}", self.admin_base), Some(ADMIN_TOKEN.into()), Some(body)).await
    }

    /// An admin API `POST` with the admin token.
    pub async fn admin_post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        send("POST", &format!("{}{path}", self.admin_base), Some(ADMIN_TOKEN.into()), Some(body)).await
    }

    /// A call of another MatrixMedia service, with the token they share.
    pub async fn internal_post(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let base = self.client_base.strip_suffix("/client/v1").unwrap();
        send("POST", &format!("{base}/internal/v1{path}"), Some(token.into()), Some(body)).await
    }

    /// A fresh room MM knows; returns its Matrix id and row id.
    pub async fn room(&self) -> (String, i64) {
        let id = format!("!room-{}:hs", Uuid::new_v4().simple());
        let row = self.db.get_or_create_room(&RoomId(id.clone())).await.expect("create room");
        (id, row.id)
    }

    /// Synapse answers that `who` has joined exactly `rooms`.
    pub fn joins(&self, who: &str, rooms: &[&str]) {
        self.homeserver.answer_get(
            &format!("/users/{who}/joined_rooms"),
            StatusCode::OK,
            json!({ "joined_rooms": rooms, "total": rooms.len() }),
        );
    }

    pub async fn stream(&self, room_row: i64, host: &str, min_tier_level: Option<i32>) -> Stream {
        self.db
            .create_stream(room_row, &UserId(host.into()), Some("a stream"), "video", None, min_tier_level, "core")
            .await
            .expect("create stream")
    }

    /// A finished recording of `stream` kept as a local file named the way `start_recording`
    /// names it, with its MP4 copy ready.
    pub async fn recording(&self, stream: &Stream, min_tier_level: Option<i32>) -> Recording {
        let id = format!("{}_rec1", stream.id);
        let recording = Recording {
            id: id.clone(),
            stream_id: stream.id.clone(),
            room_id: stream.room_id,
            host_user_id: stream.host_user_id.clone(),
            status: "ready".into(),
            media_type: "video".into(),
            storage_key: format!("/data/recordings/{id}.webm"),
            storage_backend: "local".into(),
            mxc_url: None,
            cdn_url: None,
            duration_ms: Some(1000),
            size_bytes: Some(2048),
            mime_type: "video/webm".into(),
            sha256: None,
            title: Some("a broadcast".into()),
            egress_id: None,
            created_at: chrono::Utc::now(),
            completed_at: None,
            min_tier_level,
            mp4_status: "ready".into(),
            mp4_key: Some(format!("/data/recordings/{id}.mp4")),
            link_access: "members".into(),
            paywall_price_sats: None,
        };
        self.db.create_recording(&recording).await.expect("create recording");
        // create_recording leaves the MP4 columns to the transcode tracker.
        sqlx::query("UPDATE mm_recordings SET mp4_status = 'ready', mp4_key = $2 WHERE id = $1")
            .bind(&id)
            .bind(&recording.mp4_key)
            .execute(&self.pool)
            .await
            .expect("mark the MP4 ready");
        recording
    }

    /// An active subscription of `who` to the tier `level` of `creator` in `room`.
    pub async fn subscribe(&self, who: &str, creator: &str, room: &str, level: i32) {
        let tier: Uuid = sqlx::query_scalar(
            "INSERT INTO mm_subscription_tiers
                (creator_user_id, room_id, tier_level, name, price_cents, currency,
                 perks_json, permissions, is_active)
             VALUES ($1, $2, $3, 'Tier', 500, 'usd', '[]'::jsonb, $4, true)
             ON CONFLICT (creator_user_id, COALESCE(room_id, ''), tier_level)
                WHERE creator_user_id IS NOT NULL DO UPDATE SET is_active = true
             RETURNING id",
        )
        .bind(creator)
        .bind(room)
        .bind(level)
        .bind(serde_json::to_value(TierPermissions::full_size_user_default()).unwrap())
        .fetch_one(&self.pool)
        .await
        .expect("tier");
        sqlx::query(
            "INSERT INTO mm_subscriptions
                (subscriber_user_id, creator_user_id, room_id, tier_id, status, current_period_end)
             VALUES ($1, $2, $3, $4, 'active', now() + interval '30 days')",
        )
        .bind(who)
        .bind(creator)
        .bind(room)
        .bind(tier)
        .execute(&self.pool)
        .await
        .expect("subscription");
    }
}

async fn send(
    method: &str,
    url: &str,
    token: Option<String>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    answer(request(method, url, token, body)).await
}

fn request(
    method: &str,
    url: &str,
    token: Option<String>,
    body: Option<Value>,
) -> reqwest::RequestBuilder {
    let mut req = reqwest::Client::new().request(method.parse().unwrap(), url);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    if let Some(body) = body {
        req = req.json(&body);
    }
    req
}

async fn answer(req: reqwest::RequestBuilder) -> (StatusCode, Value) {
    let res = req.send().await.expect("request");
    let status = res.status();
    (status, res.json().await.unwrap_or(Value::Null))
}
