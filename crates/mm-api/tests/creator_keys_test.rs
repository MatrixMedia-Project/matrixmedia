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
    let db_pool = db.pool().clone();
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
        payments_on: false,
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
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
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

    // A suspended creator's revoked or expired key is just a dead key: the
    // same 404 as an unknown one, decided before the suspension check.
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
    for key in [&revoked_key, &expired_key] {
        assert_eq!(resolve(&server, &key.plaintext).await, unknown);
    }
    assert_eq!(resolved(&server, "suspended"), 1);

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

// ---------------------------------------------------------------------------
// Owner routes: /creator/me/keys, rotate, revoke; /plugin-capabilities
// ---------------------------------------------------------------------------

fn token(who: &str) -> String {
    mm_core::auth::issue_session_token(who, JWT_KEY).unwrap().0
}

/// An authenticated client call with a JSON body (or none).
async fn call(
    server: &Server,
    method: Method,
    path: &str,
    who: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = reqwest::Client::new()
        .request(method, format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(token(who));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// An authenticated POST with exactly this body and content type (either may
/// be absent), as a browser `fetch` or a shell `curl` might send it.
async fn post_raw(
    server: &Server,
    path: &str,
    who: &str,
    body: Option<&str>,
    content_type: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(token(who));
    if let Some(ct) = content_type {
        request = request.header(reqwest::header::CONTENT_TYPE, ct);
    }
    if let Some(body) = body {
        request = request.body(body.to_string());
    }
    let response = request.send().await.expect("request");
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

fn ingest_body(label: &str, room: &str) -> Value {
    json!({ "label": label, "scopes": ["ingest.publish"], "default_room_id": room })
}

fn analytics_body(label: &str) -> Value {
    json!({ "label": label, "scopes": ["analytics.read"] })
}

async fn create(server: &Server, user: &str, body: Value) -> (StatusCode, Value) {
    call(server, Method::POST, "/creator/me/keys", user, Some(body)).await
}

async fn list(server: &Server, user: &str) -> Vec<Value> {
    let (status, body) = call(server, Method::GET, "/creator/me/keys", user, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["keys"].as_array().expect("keys array").clone()
}

async fn rotate(server: &Server, user: &str, id: &str) -> (StatusCode, Value) {
    let path = format!("/creator/me/keys/{id}/rotate");
    call(server, Method::POST, &path, user, None).await
}

async fn revoke(server: &Server, user: &str, id: &str) -> (StatusCode, Value) {
    let path = format!("/creator/me/keys/{id}/revoke");
    call(server, Method::POST, &path, user, None).await
}

fn assert_invalid(answer: &(StatusCode, Value), what: &str) {
    assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{what}: {}", answer.1);
    assert_eq!(
        answer.1["error"], "MM_INVALID_REQUEST",
        "{what}: {}",
        answer.1
    );
}

fn assert_not_found(answer: &(StatusCode, Value), what: &str) {
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{what}: {}", answer.1);
    assert_eq!(answer.1["error"], "MM_NOT_FOUND", "{what}: {}", answer.1);
}

async fn stored_hash(server: &Server, id: &str) -> String {
    sqlx::query_scalar("SELECT key_hash FROM mm_creator_keys WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&server.pool)
        .await
        .expect("stored hash")
}

async fn row_count(server: &Server, user: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_creator_keys WHERE creator_user_id = $1")
        .bind(user)
        .fetch_one(&server.pool)
        .await
        .expect("count")
}

async fn expire(server: &Server, id: &str) {
    // Time travel by row edit, never by sleeping.
    sqlx::query(
        "UPDATE mm_creator_keys SET expires_at = now() - interval '1 second' WHERE id = $1::uuid",
    )
    .bind(id)
    .execute(&server.pool)
    .await
    .expect("expire");
}

/// Fill the creator up to `n` active keys through the data layer.
async fn fill_active(server: &Server, user: &str, room: &str, n: usize) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for _ in 0..n {
        ids.push(
            labelled(server, user, &["ingest.publish"], Some(room))
                .await
                .0
                .id,
        );
    }
    ids
}

#[tokio::test]
async fn create_returns_key_once_and_lists_masked() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "create");

    assert!(
        list(&server, &user).await.is_empty(),
        "no keys yet is an empty list"
    );

    let (status, ingest) = create(&server, &user, ingest_body("  OBS bridge ", &room)).await;
    assert_eq!(status, StatusCode::CREATED, "{ingest}");
    let key = ingest["key"].as_str().expect("key shown once").to_string();
    assert!(
        ingest_db::is_well_formed(&key),
        "ingest keys are mm_live_ keys"
    );
    assert_eq!(ingest["masked_key"], format!("{}\u{2026}", &key[..16]));
    assert_eq!(ingest["label"], "OBS bridge");
    assert_eq!(ingest["scopes"], json!(["ingest.publish"]));
    assert_eq!(ingest["default_room_id"], room.as_str());
    assert_eq!(ingest["plugin_id"], Value::Null);
    assert_eq!(ingest["last_used_at"], Value::Null);
    assert_eq!(ingest["expires_at"], Value::Null);
    assert_eq!(ingest["revoked"], false);
    assert_eq!(ingest["state"], "active");
    let id = ingest["id"].as_str().expect("id").to_string();
    Uuid::parse_str(&id).expect("id is a uuid");

    // Same label again is legal; an analytics key is an mm_key_ key.
    let (status, analytics) = create(&server, &user, analytics_body("OBS bridge")).await;
    assert_eq!(status, StatusCode::CREATED, "{analytics}");
    let akey = analytics["key"].as_str().expect("key").to_string();
    assert!(creator_keys::is_well_formed_labelled(&akey));
    assert_eq!(analytics["default_room_id"], Value::Null);
    assert_eq!(analytics["scopes"], json!(["analytics.read"]));

    // Scopes come back canonical whatever order they were sent in.
    let (status, both) = create(
        &server,
        &user,
        json!({ "label": "Both", "scopes": ["analytics.read", "ingest.publish"],
                "default_room_id": room, "expires_at": null }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{both}");
    assert_eq!(both["scopes"], json!(["ingest.publish", "analytics.read"]));
    assert!(ingest_db::is_well_formed(both["key"].as_str().unwrap()));

    let keys = list(&server, &user).await;
    assert_eq!(keys.len(), 3);
    assert_eq!(keys[2]["id"], id.as_str(), "newest first");
    let listed = serde_json::to_string(&keys).unwrap();
    let hash = stored_hash(&server, &id).await;
    assert_eq!(hash, ingest_db::hash_key(&key));
    for body in [&listed, &ingest.to_string(), &analytics.to_string()] {
        assert!(!body.contains(&hash), "no key_hash in any body");
        assert!(!body.contains("key_hash"));
    }
    assert!(
        !listed.contains(&key) && !listed.contains(&akey),
        "list never shows a key"
    );
    assert!(keys.iter().all(|k| k.get("key").is_none()));

    // The minted key publishes.
    let (status, body) = resolve(&server, &key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Review Focus 1: a labelled ingest key cannot point at a room the creator
/// has not joined; it fails exactly as `PUT …/ingest-key/default-room` does.
#[tokio::test]
async fn create_ingest_key_rejects_unjoined_room() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, joined) = creator(&server, "unjoined");
    let stranger_room = format!("!ck_stranger_{}:test", Uuid::new_v4().simple());

    for room in [stranger_room.as_str(), "not-a-room-id"] {
        let primary_rule = call(
            &server,
            Method::PUT,
            "/creator/me/ingest-key/default-room",
            &user,
            Some(json!({ "default_room_id": room })),
        )
        .await;
        let labelled_rule = create(&server, &user, ingest_body("Bridge", room)).await;
        assert_eq!(labelled_rule, primary_rule, "{room}");
        assert_ne!(labelled_rule.0, StatusCode::CREATED, "{room}");
    }
    let (status, body) = create(&server, &user, ingest_body("Bridge", &stranger_room)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert_eq!(row_count(&server, &user).await, 0, "nothing stored");

    let (status, body) = create(&server, &user, ingest_body("Bridge", &joined)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn create_rejects_invalid_input() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "invalid");
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339();
    let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();

    let cases = [
        (
            "empty label",
            json!({ "label": "", "scopes": ["analytics.read"] }),
        ),
        (
            "blank label",
            json!({ "label": "   ", "scopes": ["analytics.read"] }),
        ),
        (
            "81-char label",
            json!({ "label": "x".repeat(81), "scopes": ["analytics.read"] }),
        ),
        ("no scopes", json!({ "label": "a", "scopes": [] })),
        (
            "unknown scope",
            json!({ "label": "a", "scopes": ["jobs.submit"] }),
        ),
        (
            "webhooks scope",
            json!({ "label": "a", "scopes": ["webhooks.manage"] }),
        ),
        (
            "duplicate scope",
            json!({ "label": "a", "scopes": ["analytics.read", "analytics.read"] }),
        ),
        (
            "ingest without room",
            json!({ "label": "a", "scopes": ["ingest.publish"] }),
        ),
        (
            "ingest null room",
            json!({ "label": "a", "scopes": ["ingest.publish"], "default_room_id": null }),
        ),
        (
            "room on analytics key",
            json!({ "label": "a", "scopes": ["analytics.read"], "default_room_id": room }),
        ),
        (
            "past expiry",
            json!({ "label": "a", "scopes": ["analytics.read"], "expires_at": past }),
        ),
        (
            "expiry under 60 s",
            json!({ "label": "a", "scopes": ["analytics.read"], "expires_at": soon }),
        ),
        (
            "expiry not RFC 3339",
            json!({ "label": "a", "scopes": ["analytics.read"], "expires_at": "tomorrow" }),
        ),
        (
            "plugin_id smuggled",
            json!({ "label": "a", "scopes": ["analytics.read"], "plugin_id": "x" }),
        ),
        (
            "id smuggled",
            json!({ "label": "a", "scopes": ["analytics.read"], "id": Uuid::new_v4() }),
        ),
        ("missing label", json!({ "scopes": ["analytics.read"] })),
        ("missing scopes", json!({ "label": "a" })),
    ];
    for (what, body) in cases {
        assert_invalid(&create(&server, &user, body).await, what);
    }
    for (what, body, ct) in [
        ("no body", None, None),
        ("empty JSON body", Some(""), Some("application/json")),
        (
            "not JSON",
            Some("label=a"),
            Some("application/x-www-form-urlencoded"),
        ),
        ("broken JSON", Some("{\"label\":"), Some("application/json")),
    ] {
        assert_invalid(
            &post_raw(&server, "/creator/me/keys", &user, body, ct).await,
            what,
        );
    }
    assert_eq!(row_count(&server, &user).await, 0, "nothing stored");

    // The bounds themselves are fine: an 80-char label, an expiry well ahead.
    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let (status, body) = create(
        &server,
        &user,
        json!({ "label": "x".repeat(80), "scopes": ["analytics.read"], "expires_at": later }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "active");
    assert!(body["expires_at"].is_string());
}

/// Create checks run in the pinned order: suspended → shape → ingest room →
/// cap → insert.
#[tokio::test]
async fn create_check_order() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "order");
    let stranger_room = format!("!ck_stranger_{}:test", Uuid::new_v4().simple());
    fill_active(
        &server,
        &user,
        &room,
        creator_keys::MAX_ACTIVE_KEYS_PER_CREATOR,
    )
    .await;

    // At the cap, a room the creator has not joined is refused for the room.
    let (status, body) = create(&server, &user, ingest_body("x", &stranger_room)).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::UNAUTHORIZED, &json!("MM_FORBIDDEN"))
    );
    // A bad shape is refused for its shape, before the room is looked at.
    let (status, body) = create(
        &server,
        &user,
        json!({ "label": "", "scopes": ["ingest.publish"], "default_room_id": stranger_room }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("label"),
        "{body}"
    );
    // A good request at the cap hits the cap.
    let (status, body) = create(&server, &user, ingest_body("x", &room)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains("25"), "{body}");
    // Suspension comes first of all, even for a malformed body.
    set_suspended(&server, &user, true).await;
    let answer = post_raw(
        &server,
        "/creator/me/keys",
        &user,
        Some("{"),
        Some("application/json"),
    )
    .await;
    assert_eq!(answer.0, StatusCode::UNAUTHORIZED, "{}", answer.1);
    assert_eq!(answer.1["error"], "MM_FORBIDDEN");
}

/// Review Focus 5: the cap counts only active rows.
#[tokio::test]
async fn cap_counts_only_active() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "cap");
    let max = creator_keys::MAX_ACTIVE_KEYS_PER_CREATOR;
    let ids = fill_active(&server, &user, &room, max - 1).await;
    // Two expired and two revoked rows do not consume the cap.
    for _ in 0..2 {
        let (row, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
        expire(&server, &row.id.to_string()).await;
        let (row, _) = labelled(&server, &user, &["analytics.read"], None).await;
        creator_keys::revoke_key(&server.pool, &user, row.id)
            .await
            .expect("revoke");
    }

    let (status, body) = create(&server, &user, ingest_body("25th", &room)).await;
    assert_eq!(status, StatusCode::CREATED, "the 25th active key: {body}");
    let at_cap = create(&server, &user, analytics_body("26th")).await;
    assert_invalid(&at_cap, "the 26th active key");
    assert_eq!(
        at_cap.1["message"],
        format!("at most {max} active keys per creator; revoke one first")
    );

    let (status, body) = revoke(&server, &user, &ids[0].to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = create(&server, &user, analytics_body("after revoke")).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "revoking one frees a slot: {body}"
    );
    assert_eq!(row_count(&server, &user).await, (max + 5) as i64);
}

#[tokio::test]
async fn rotate_returns_new_key_and_kills_old() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "rotate");
    let (_, created) = create(&server, &user, ingest_body("Phone", &room)).await;
    let id = created["id"].as_str().unwrap().to_string();
    let old = created["key"].as_str().unwrap().to_string();
    let (status, body) = resolve(&server, &old).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, rotated) = rotate(&server, &user, &id).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let new = rotated["key"]
        .as_str()
        .expect("new key shown once")
        .to_string();
    assert_ne!(new, old);
    assert!(
        ingest_db::is_well_formed(&new),
        "an ingest key stays an ingest key"
    );
    assert_eq!(rotated["id"], id.as_str());
    assert_eq!(rotated["state"], "active");
    assert_eq!(
        rotated["last_used_at"],
        Value::Null,
        "rotate clears last-used"
    );
    assert_eq!(rotated["masked_key"], format!("{}\u{2026}", &new[..16]));

    assert_not_found(&resolve(&server, &old).await, "old key after rotate");
    let (status, body) = resolve(&server, &new).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // An analytics key rotates into another analytics-shaped key.
    let (_, analytics) = create(&server, &user, analytics_body("Stats")).await;
    let (status, body) = rotate(&server, &user, analytics["id"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(creator_keys::is_well_formed_labelled(
        body["key"].as_str().unwrap()
    ));
}

#[tokio::test]
async fn revoke_idempotent_and_listed_revoked() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "revoke");
    let (_, created) = create(&server, &user, ingest_body("Bridge", &room)).await;
    let id = created["id"].as_str().unwrap().to_string();
    let key = created["key"].as_str().unwrap().to_string();

    for _ in 0..2 {
        let (status, body) = revoke(&server, &user, &id).await;
        assert_eq!((status, body), (StatusCode::OK, json!({ "revoked": true })));
    }
    assert_not_found(&resolve(&server, &key).await, "revoked key");
    let keys = list(&server, &user).await;
    assert_eq!(keys.len(), 1, "revoked rows are retained");
    assert_eq!(keys[0]["state"], "revoked");
    assert_eq!(keys[0]["revoked"], true);
}

/// Review Focus 2: rotating a revoked row re-activates it, so it must pass
/// the cap check, with the same answer create gives.
#[tokio::test]
async fn rotate_revoked_respects_cap() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "rotcap");
    let (revoked, old) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    creator_keys::revoke_key(&server.pool, &user, revoked.id)
        .await
        .expect("revoke");
    let ids = fill_active(
        &server,
        &user,
        &room,
        creator_keys::MAX_ACTIVE_KEYS_PER_CREATOR,
    )
    .await;
    let hash_before = stored_hash(&server, &revoked.id.to_string()).await;

    let at_cap = create(&server, &user, analytics_body("26th")).await;
    let rotated = rotate(&server, &user, &revoked.id.to_string()).await;
    assert_invalid(&rotated, "rotate revoked at the cap");
    assert_eq!(rotated, at_cap, "same answer as create at the cap");
    assert_eq!(
        stored_hash(&server, &revoked.id.to_string()).await,
        hash_before
    );
    let still = creator_keys::get_owned(&server.pool, &user, revoked.id)
        .await
        .expect("get")
        .expect("owned");
    assert!(still.revoked_at.is_some(), "still revoked");
    assert_not_found(&resolve(&server, &old.plaintext).await, "still dead");

    // An ACTIVE key at the cap rotates freely: it does not add an active key.
    let (status, body) = rotate(&server, &user, &ids[0].to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Free a slot: now the revoked row rotates back to life.
    revoke(&server, &user, &ids[1].to_string()).await;
    let (status, body) = rotate(&server, &user, &revoked.id.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "active");
    assert_eq!(body["revoked"], false);
    let (status, answer) = resolve(&server, body["key"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

/// Review Focus 2: rotating an expired row would mint a key that is dead on
/// arrival, so it is refused, revoked or not.
#[tokio::test]
async fn rotate_expired_rejected() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "rotexp");
    let (expired, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    let (both, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    creator_keys::revoke_key(&server.pool, &user, both.id)
        .await
        .expect("revoke");
    for row in [&expired, &both] {
        let id = row.id.to_string();
        expire(&server, &id).await;
        let hash_before = stored_hash(&server, &id).await;
        let answer = rotate(&server, &user, &id).await;
        assert_eq!(
            answer,
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "MM_INVALID_REQUEST", "message": "key expired — create a new key" })
            )
        );
        assert_eq!(stored_hash(&server, &id).await, hash_before);
    }
    let keys = list(&server, &user).await;
    let states: Vec<&str> = keys.iter().map(|k| k["state"].as_str().unwrap()).collect();
    assert!(
        states.contains(&"expired") && states.contains(&"revoked"),
        "{states:?}"
    );

    // Revoking an expired key is still allowed.
    let (status, _) = revoke(&server, &user, &expired.id.to_string()).await;
    assert_eq!(status, StatusCode::OK);
}

/// Review Focus 3: the dashboard may send no body, `{}`, or no content type;
/// all succeed. An unknown field is refused.
#[tokio::test]
async fn rotate_revoke_accept_empty_and_absent_body() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "bodies");
    let id = labelled(&server, &user, &["ingest.publish"], Some(&room))
        .await
        .0
        .id
        .to_string();
    let accepted: [(Option<&str>, Option<&str>); 6] = [
        (None, None),
        (None, Some("application/json")),
        (Some(""), Some("application/json")),
        (Some("{}"), Some("application/json")),
        (Some("{}"), None),
        (Some(" { } \n"), Some("text/plain")),
    ];
    for action in ["rotate", "revoke"] {
        let path = format!("/creator/me/keys/{id}/{action}");
        for (body, ct) in accepted {
            let (status, answer) = post_raw(&server, &path, &user, body, ct).await;
            assert_eq!(status, StatusCode::OK, "{action} {body:?} {ct:?}: {answer}");
        }
        for (body, ct) in [
            (r#"{"plugin_id":"x"}"#, Some("application/json")),
            (r#"{"plugin_id":"x"}"#, None),
            (r#"{"default_room_id":"!r:s"}"#, Some("application/json")),
            ("\"x\"", Some("application/json")),
            ("not json", None),
        ] {
            let answer = post_raw(&server, &path, &user, Some(body), ct).await;
            assert_invalid(&answer, &format!("{action} {body} {ct:?}"));
        }
    }
}

/// Another creator's key id, a random id and a non-uuid all get the same 404,
/// and the victim's row is unchanged.
#[tokio::test]
async fn rotate_and_revoke_owner_scoped() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (victim, room) = creator(&server, "victim");
    let (thief, _) = creator(&server, "thief");
    let (row, key) = labelled(&server, &victim, &["ingest.publish"], Some(&room)).await;
    let id = row.id.to_string();

    let nobody = Uuid::new_v4().to_string();
    let reference = rotate(&server, &thief, &nobody).await;
    assert_not_found(&reference, "random id");
    for target in [id.as_str(), nobody.as_str(), "not-a-uuid"] {
        assert_eq!(
            rotate(&server, &thief, target).await,
            reference,
            "rotate {target}"
        );
        assert_eq!(
            revoke(&server, &thief, target).await,
            reference,
            "revoke {target}"
        );
    }
    let unchanged = creator_keys::get_owned(&server.pool, &victim, row.id)
        .await
        .expect("get")
        .expect("owned");
    assert_eq!(unchanged, row);
    assert_eq!(
        stored_hash(&server, &id).await,
        ingest_db::hash_key(&key.plaintext)
    );
    assert!(list(&server, &thief).await.is_empty());
    let (status, body) = resolve(&server, &key.plaintext).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn suspended_create_and_rotate_forbidden() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "suspend");
    let (row, _) = labelled(&server, &user, &["ingest.publish"], Some(&room)).await;
    let id = row.id.to_string();
    set_suspended(&server, &user, true).await;

    for answer in [
        create(&server, &user, ingest_body("x", &room)).await,
        create(&server, &user, analytics_body("x")).await,
        rotate(&server, &user, &id).await,
    ] {
        assert_eq!(answer.0, StatusCode::UNAUTHORIZED, "{}", answer.1);
        assert_eq!(answer.1["error"], "MM_FORBIDDEN", "{}", answer.1);
    }
    assert_eq!(row_count(&server, &user).await, 1);
    // Revoking stays possible: it only takes access away.
    let (status, body) = revoke(&server, &user, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        list(&server, &user).await.len(),
        1,
        "listing stays possible"
    );
}

#[tokio::test]
async fn expired_state_listed() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, room) = creator(&server, "expiry");
    let later = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    let mut body = ingest_body("Temp", &room);
    body["expires_at"] = json!(later);
    let (status, created) = create(&server, &user, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["state"], "active");
    let id = created["id"].as_str().unwrap().to_string();

    expire(&server, &id).await;
    let keys = list(&server, &user).await;
    assert_eq!(keys[0]["state"], "expired");
    assert_eq!(keys[0]["revoked"], false);
    assert_not_found(
        &resolve(&server, created["key"].as_str().unwrap()).await,
        "expired",
    );
}

#[tokio::test]
async fn plugin_capabilities_requires_auth_and_matches_constants() {
    let _g = lock().lock().await;
    let Some(server) = start().await else { return };
    let (user, _) = creator(&server, "caps");

    let anonymous = reqwest::get(format!("{}/_mm/client/v1/plugin-capabilities", server.base))
        .await
        .expect("request");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let (status, body) = call(&server, Method::GET, "/plugin-capabilities", &user, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "contract_version": "1.0",
            "classes": ["A", "C"],
            "scopes": ["ingest.publish", "analytics.read"],
            "event_kinds": [
                "dev.matrixmedia.stream",
                "dev.matrixmedia.donation",
                "dev.matrixmedia.room_config"
            ],
            "limits": { "max_keys": 25 }
        })
    );
}
