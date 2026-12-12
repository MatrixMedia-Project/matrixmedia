//! Labelled scoped creator keys (V080) over real HTTP: the internal resolve
//! path's dual lookup and the owner routes under `/creator/me/keys`, plus
//! `GET /plugin-capabilities`.
//!
//! Runs the real handlers (`mm_api::client_router`) against a real Postgres and
//! a stub homeserver that answers Synapse's `joined_rooms`, so the room
//! membership check, body parsing and exact error bodies are what production
//! runs. Skips without `MM_DATABASE_URL`, fails loudly with `MM_REQUIRE_DB`.
//!
//! Every test holds the file-wide [`lock`] for its whole body, so the resolve
//! counters on each test's own `Metrics` and the shared migrations are
//! deterministic.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::metrics::Metrics;
use mm_db::PgDatabase;
use mm_db::creator_keys::{self, NewCreatorKey};
use mm_db::ingest_db;
use mm_db::test_support::require_or_try_pool;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

/// An SFU that says yes to everything and reaches nothing, so a resolve can
/// ensure its broadcast.
struct OkSfu;

#[async_trait::async_trait]
impl SfuAdapter for OkSfu {
    fn name(&self) -> &str {
        "ok-stub"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom {
            sfu_room_id: req.name.clone(),
            name: req.name,
            num_participants: 0,
        })
    }
    async fn delete_room(&self, _sfu_room_id: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _room: &SfuRoom,
        _participant: &ParticipantInfo,
        _permissions: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken {
            token: "stub".into(),
            url: "ws://stub".into(),
        })
    }
    async fn remove_participant(&self, _room: &str, _participant: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _room: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(Vec::new())
    }
    async fn room_stats(&self, room: &str) -> Result<RoomStats, SfuError> {
        Err(SfuError::RoomNotFound(room.to_string()))
    }
}

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
/// The internal service token mm-switch presents to `/_mm/internal/v1/ingest/*`.
const INTERNAL_TOKEN: &str = "ingest-internal-test-token";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct Server {
    base: String,
    pool: PgPool,
    state: SharedState,
    stub: Arc<stub_homeserver::StubHomeserver>,
}

async fn start() -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let (stub_hs, hs_url) = stub_homeserver::spawn().await;
    let mut config = Config::default();
    config.matrix.homeserver_url = hs_url.clone();
    config.sfu.livekit_url = Some(DEAD.into());
    // Room membership is checked with the (stub) Synapse admin API; without a
    // token the check fails closed and every room test would pass for the
    // wrong reason.
    config.matrix.synapse_admin_token = "syn-admin-test".into();
    // The internal ingest routes accept this bearer (the harness serves without
    // ConnectInfo, so the private-network fallback cannot be used).
    config.server.alert_webhook_token = INTERNAL_TOKEN.into();
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");

    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
    let signup_pool = db.pool().clone();
    let state: SharedState = Arc::new(AppState {
        sfu: Box::new(OkSfu),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(db),
        token_cache: TokenCache::default(),
        config_handle: ConfigHandle::new(config),
        settings,
        metrics: Metrics::new(),
        started_at: std::time::Instant::now(),
        pg_pool: None,
        stripe_client: None,
        payment_registry: None,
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
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: None,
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
        state,
        stub: stub_hs,
    })
}

/// A fresh creator and a room they have joined (per the stub Synapse).
fn creator(server: &Server, tag: &str) -> (String, String) {
    let id = Uuid::new_v4().simple().to_string();
    let user = format!("@ck_{tag}_{id}:s");
    let room = format!("!ck_{tag}_{id}:test");
    server.stub.answer_get(
        &format!("/users/{user}/joined_rooms"),
        StatusCode::OK,
        json!({ "joined_rooms": [room.clone()] }),
    );
    (user, room)
}

fn scopes(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Store a labelled key directly through the data layer.
async fn labelled(
    server: &Server,
    user: &str,
    scope: &[&str],
    room: Option<&str>,
) -> (creator_keys::CreatorKeyRow, ingest_db::GeneratedKey) {
    let new = NewCreatorKey {
        label: "test key".into(),
        scopes: scopes(scope),
        default_room_id: room.map(str::to_string),
        expires_at: None,
    };
    let key = creator_keys::generate_scoped_key(&new.scopes);
    let row = creator_keys::create_key(&server.pool, user, &key, &new)
        .await
        .expect("create labelled key");
    (row, key)
}

async fn resolve(server: &Server, key: &str) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/_mm/internal/v1/ingest/resolve", server.base))
        .bearer_auth(INTERNAL_TOKEN)
        .json(&json!({ "key": key }))
        .send()
        .await
        .expect("resolve request");
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

fn resolved(server: &Server, result: &str) -> u64 {
    server
        .state
        .metrics
        .keys_resolve_total
        .with_label_values(&[result])
        .get()
}

async fn set_suspended(server: &Server, user: &str, suspended: bool) {
    mm_db::moderation_db::set_user_suspended(&server.pool, user, suspended, "@op:test", "test")
        .await
        .expect("suspension");
}

async fn labelled_last_used(server: &Server, id: Uuid) -> Option<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar("SELECT last_used_at FROM mm_creator_keys WHERE id = $1")
        .bind(id)
        .fetch_one(&server.pool)
        .await
        .expect("last_used_at")
}

async fn primary_last_used(server: &Server, user: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    ingest_db::get_for_creator(&server.pool, user)
        .await
        .expect("primary row")
        .expect("primary exists")
        .last_used_at
}

/// The exact 404 an unknown well-formed key gets today.
async fn unknown_key_answer(server: &Server) -> (StatusCode, Value) {
    let answer = resolve(server, &ingest_db::generate_key().plaintext).await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.1);
    assert_eq!(answer.1["error"], "MM_NOT_FOUND", "{}", answer.1);
    answer
}

// ---------------------------------------------------------------------------
// Resolve (internal): primary first, unchanged; labelled only on a primary miss
// ---------------------------------------------------------------------------

#[tokio::test]
async fn primary_still_resolves() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "primary");
    let primary = ingest_db::generate_key();
    ingest_db::upsert_key(&server.pool, &user, &primary, Some(&room))
        .await
        .expect("primary key");
    // A labelled sibling must not change the primary's outcome.
    labelled(&server, &user, &["ingest.publish"], Some(&room)).await;

    let (status, body) = resolve(&server, &primary.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["creator_user_id"], user.as_str());
    assert_eq!(body["room_id"], room.as_str());
    assert_eq!(body["default_room_id"], room.as_str());
    assert!(body["stream_id"].is_string(), "{body}");
    assert_eq!(resolved(&server, "primary"), 1);
    assert_eq!(resolved(&server, "labelled"), 0);
    assert!(primary_last_used(&server, &user).await.is_some());
}

#[tokio::test]
async fn labelled_publish_resolves_same_creator() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "labelled");
    let (_, key) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;

    let (status, body) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["creator_user_id"], user.as_str());
    assert_eq!(body["room_id"], room.as_str());
    assert_eq!(body["default_room_id"], room.as_str());
    assert_eq!(resolved(&server, "labelled"), 1);
    assert_eq!(resolved(&server, "primary"), 0);

    // A second labelled resolve joins the same live broadcast.
    let (status, again) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["stream_id"], body["stream_id"]);

    // A key that may publish and read analytics is still an ingest key.
    let (_, both) = labelled(
        &server,
        &user,
        &["ingest.publish", "analytics.read"],
        Some(&room),
    )
    .await;
    let (status, body) = resolve(&server, &both.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["creator_user_id"], user.as_str());
}

#[tokio::test]
async fn labelled_revoked_expired_rotated_all_404_identical() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "dead");
    let unknown = unknown_key_answer(&server).await;

    let (revoked, revoked_key) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    creator_keys::revoke_key(&server.pool, &user, revoked.id)
        .await
        .expect("revoke");

    let (expired, expired_key) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    sqlx::query(
        "UPDATE mm_creator_keys SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(expired.id)
    .execute(&server.pool)
    .await
    .expect("expire");

    let (rotated, rotated_away) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    let fresh = creator_keys::generate_scoped_key(&rotated.scopes);
    creator_keys::rotate_key(&server.pool, &user, rotated.id, &fresh)
        .await
        .expect("rotate")
        .expect("owned");

    for (what, key) in [
        ("revoked", &revoked_key),
        ("expired", &expired_key),
        ("rotated away", &rotated_away),
    ] {
        assert_eq!(resolve(&server, &key.plaintext).await, unknown, "{what}");
    }
    assert_eq!(resolved(&server, "unknown"), 4);
    assert_eq!(resolved(&server, "labelled"), 0);

    // The rotated-in key does resolve.
    let (status, body) = resolve(&server, &fresh.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn labelled_touch_stamps_only_its_row() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "touch");
    let primary = ingest_db::generate_key();
    ingest_db::upsert_key(&server.pool, &user, &primary, Some(&room))
        .await
        .expect("primary key");
    let (used, key) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    let (sibling, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;

    let (status, body) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(labelled_last_used(&server, used.id).await.is_some());
    assert!(labelled_last_used(&server, sibling.id).await.is_none());
    assert!(primary_last_used(&server, &user).await.is_none());
}

#[tokio::test]
async fn primary_resolve_stamps_no_labelled_row() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "primtouch");
    let primary = ingest_db::generate_key();
    ingest_db::upsert_key(&server.pool, &user, &primary, Some(&room))
        .await
        .expect("primary key");
    let (row, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;

    let (status, body) = resolve(&server, &primary.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(primary_last_used(&server, &user).await.is_some());
    assert!(labelled_last_used(&server, row.id).await.is_none());
}

#[tokio::test]
async fn labelled_suspended_forbidden() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "suspended");
    let (row, key) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    set_suspended(&server, &user, true).await;

    let (status, body) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert_eq!(resolved(&server, "suspended"), 1);
    assert_eq!(resolved(&server, "labelled"), 0);
    assert!(labelled_last_used(&server, row.id).await.is_none());

    set_suspended(&server, &user, false).await;
    let (status, body) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Malformed keys get today's 400, byte for byte: the literal below is the
/// message `resolve_ingest_key` sent before labelled keys existed.
#[tokio::test]
async fn resolve_malformed_unchanged() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let hex = "a".repeat(64);
    let malformed = [
        format!("mm_live_{}", "A".repeat(64)),
        format!("mm_key_{}", "A".repeat(64)),
        format!(" mm_live_{hex}"),
        format!("mm_live_{hex} "),
        format!("mm_live_{hex}\n"),
        format!("mm_live_{}", "a".repeat(63)),
        format!("mm_live_{}", "a".repeat(65)),
        format!("mm_key_{}", "a".repeat(63)),
        format!("other_{hex}"),
        "not-a-key".to_string(),
        String::new(),
    ];
    let today = json!({ "error": "MM_INVALID_REQUEST", "message": "malformed ingest key" });
    for key in &malformed {
        let (status, body) = resolve(&server, key).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key:?}: {body}");
        assert_eq!(body, today, "{key:?}");
    }
    // Malformed requests are not key outcomes: no counter moves.
    for result in ["primary", "labelled", "unknown", "suspended"] {
        assert_eq!(resolved(&server, result), 0, "{result}");
    }
}

/// A leaked `analytics.read` key presented to WHIP is well-formed, so it is
/// looked up, and gets exactly what an unknown key gets: no 400-vs-404 shape
/// oracle, no scope oracle, and no suspension oracle either.
#[tokio::test]
async fn analytics_key_at_resolve_is_same_404_as_unknown() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, _room) = creator(&server, "analytics");
    let unknown = unknown_key_answer(&server).await;
    let unknown_labelled_shape = resolve(
        &server,
        &creator_keys::generate_scoped_key(&scopes(&["analytics.read"])).plaintext,
    )
    .await;
    assert_eq!(unknown_labelled_shape, unknown);

    let (row, key) = labelled(&server, &user, &["analytics.read"], None).await;
    assert!(key.plaintext.starts_with("mm_key_"));
    assert_eq!(resolve(&server, &key.plaintext).await, unknown);

    set_suspended(&server, &user, true).await;
    assert_eq!(resolve(&server, &key.plaintext).await, unknown);

    assert_eq!(resolved(&server, "unknown"), 4);
    assert_eq!(resolved(&server, "suspended"), 0);
    assert!(labelled_last_used(&server, row.id).await.is_none());
}
