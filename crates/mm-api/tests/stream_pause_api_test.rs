//! Broadcast pause and resume on the real client router: the pause mark in stream answers.
//!
//! The router needs a full `AppState` against a real Postgres: the tests skip without
//! `MM_DATABASE_URL` and fail loudly with `MM_REQUIRE_DB` set, like the other DB tests.
//! The homeserver is the recording stub and mm-switch is a stub that records every call.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::routing::post;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_api::switch_pool::SwitchPool;
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::metrics::Metrics;
use mm_core::switch_client::SwitchClient;
use mm_core::types::{PauseReason, RoomId, StreamId, UserId};
use mm_db::test_support::require_or_try_pool;
use mm_db::PgDatabase;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
use stub_homeserver::StubHomeserver;

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

/// mm-switch holds no source whose id starts with this: the pause answers 404.
const MISSING: &str = "missing-";
/// mm-switch fails every pause of a source whose id starts with this: 500.
const BROKEN: &str = "broken-";

/// The source ids the stub mm-switch was asked to pause, in order.
type Calls = Arc<Mutex<Vec<String>>>;

struct Server {
    base: String,
    state: SharedState,
    pool: PgPool,
    stub_hs: Arc<StubHomeserver>,
    switch_calls: Calls,
}

/// An mm-switch that answers `POST /api/sources/{id}/pause` and records the id.
async fn stub_switch() -> (String, Calls) {
    let calls: Calls = Arc::default();
    let router = Router::new()
        .route(
            "/api/sources/{id}/pause",
            post(
                |State(calls): State<Calls>, Path(id): Path<String>| async move {
                    calls.lock().unwrap().push(id.clone());
                    if id.starts_with(MISSING) {
                        Err((StatusCode::NOT_FOUND, format!("source {id} not found\n")))
                    } else if id.starts_with(BROKEN) {
                        Err((StatusCode::INTERNAL_SERVER_ERROR, "broken\n".to_string()))
                    } else {
                        Ok(axum::Json(json!({ "ok": true })))
                    }
                },
            ),
        )
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), calls)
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
    // The settings service imports its base config into the shared database, so boot it
    // with the plain config the other AppState tests use.
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");

    let (switch_url, switch_calls) = stub_switch().await;

    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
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
        stripe_client: None,
        payment_registry: None,
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new(),
        entitlement_service: None,
        redis: None,
        ad_engine: None,
        switch_pool: Some(Arc::new(SwitchPool::new(Arc::new(SwitchClient::new(
            &switch_url,
        ))))),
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
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: None,
    });

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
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
        stub_hs,
        switch_calls,
    })
}

fn bearer(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

/// Fresh ids per test, so tests sharing the database never see each other's rows.
fn user(tag: &str) -> String {
    format!("@pause_{tag}_{}:s", Uuid::new_v4().simple())
}

/// GET `path` (under `/_mm/client/v1` unless it starts with `/_mm/`) as `who`.
async fn get(server: &Server, path: &str, who: &str) -> (StatusCode, Value) {
    let url = if path.starts_with("/_mm/") {
        format!("{}{path}", server.base)
    } else {
        format!("{}/_mm/client/v1{path}", server.base)
    };
    let resp = reqwest::Client::new()
        .get(url)
        .bearer_auth(bearer(who))
        .send()
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// A room and an active audio stream hosted by `host`; returns (matrix room id, stream id).
async fn host_stream(server: &Server, host: &str) -> (String, StreamId) {
    let db = server.state.db.as_ref();
    let matrix_room = format!("!pause-{}:s", Uuid::new_v4().simple());
    let room = db
        .get_or_create_room(&RoomId(matrix_room.clone()))
        .await
        .expect("room");
    let stream = db
        .create_stream(
            room.id,
            &UserId(host.into()),
            Some("Pause"),
            "audio",
            None,
            None,
            "core",
        )
        .await
        .expect("stream");
    (matrix_room, StreamId(stream.id))
}

fn assert_marked(body: &Value, t0: DateTime<Utc>, what: &str) {
    assert_eq!(body["paused"], true, "{what}: {body}");
    assert_eq!(body["pause_reason"], "publisher_gone", "{what}: {body}");
    let since = body["paused_since"].as_str().unwrap_or_else(|| panic!("{what}: {body}"));
    let since: DateTime<Utc> = DateTime::parse_from_rfc3339(since).expect(what).into();
    assert_eq!(since.timestamp_micros(), t0.timestamp_micros(), "{what}");
}

fn assert_unmarked(body: &Value, what: &str) {
    assert_eq!(body["paused"], false, "{what}: {body}");
    assert!(body["paused_since"].is_null(), "{what}: {body}");
    assert!(body["pause_reason"].is_null(), "{what}: {body}");
}

#[tokio::test]
async fn every_stream_answer_carries_the_pause_mark() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let (room, stream) = host_stream(&server, &host).await;
    let one = format!("/streams/{}", stream.0);
    let room_streams = format!("/rooms/{}/streams", urlencoding::encode(&room));
    let widget = format!("/_mm/widget/v1/stream?room_id={}", urlencoding::encode(&room));

    let (status, body) = get(&server, &one, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_unmarked(&body, "GET /streams/{id} before");

    let t0 = Utc::now();
    assert!(
        server
            .state
            .db
            .mark_stream_paused(&stream, PauseReason::PublisherGone, t0)
            .await
            .expect("mark paused")
    );

    let (status, body) = get(&server, &one, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active", "{body}");
    assert_marked(&body, t0, "GET /streams/{id}");

    let (status, body) = get(&server, &room_streams, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entry = body["streams"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["id"] == stream.0.as_str()))
        .unwrap_or_else(|| panic!("stream missing from room list: {body}"));
    assert_eq!(entry["status"], "active", "{entry}");
    assert_marked(entry, t0, "GET /rooms/{room}/streams");

    let (status, body) = get(&server, "/streams/active-mine", &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entry = body["active_streams"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["stream_id"] == stream.0.as_str()))
        .unwrap_or_else(|| panic!("stream missing from active-mine: {body}"));
    assert_marked(entry, t0, "GET /streams/active-mine");

    let (status, body) = get(&server, &widget, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["active"], true, "{body}");
    assert_marked(&body, t0, "GET /_mm/widget/v1/stream");

    // Keep the harness fields in use for the tasks that extend this file.
    let _ = (&server.pool, &server.stub_hs, &server.switch_calls);
}
