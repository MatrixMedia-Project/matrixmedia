//! Broadcast pause and resume on the real client router: the pause mark in stream answers.
//!
//! The router needs a full `AppState` against a real Postgres: the tests skip without
//! `MM_DATABASE_URL` and fail loudly with `MM_REQUIRE_DB` set, like the other DB tests.
//! The homeserver is the recording stub and mm-switch is a stub that records every call.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::extract::{Path, State};
use axum::routing::post;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_api::switch_pool::SwitchPool;
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::fleet::ladder::LadderMode;
use mm_core::metrics_global::STREAM_PAUSES_TOTAL;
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
                    // The source id is `stream-{stream id}`: the tests name the stream.
                    let name = id.strip_prefix("stream-").unwrap_or(&id);
                    if name.starts_with(MISSING) {
                        Err((StatusCode::NOT_FOUND, format!("source {id} not found\n")))
                    } else if name.starts_with(BROKEN) {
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

/// Serialises the tests of this file: the pause counter is process-global, so a test that
/// reads it before and after must not overlap another that pauses.
fn file_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

async fn locked() -> MutexGuard<'static, ()> {
    file_lock().lock().await
}

async fn start() -> Option<Server> {
    start_with(true).await
}

/// `with_switch: false` builds the state with no mm-switch configured.
async fn start_with(with_switch: bool) -> Option<Server> {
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
        switch_pool: with_switch.then(|| {
            Arc::new(SwitchPool::new(Arc::new(SwitchClient::new(&switch_url))))
        }),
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
    let _guard = locked().await;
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
}

/// POST `path` (under `/_mm/client/v1`) as `who`.
async fn post_as(server: &Server, path: &str, who: &str) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1{path}", server.base))
        .bearer_auth(bearer(who))
        .send()
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn pauses(reason: &str) -> u64 {
    STREAM_PAUSES_TOTAL.with_label_values(&[reason]).get()
}

/// The stream, renamed so its mm-switch source id (`stream-{id}`) starts as `prefix` says.
async fn host_named_stream(server: &Server, host: &str, prefix: &str) -> StreamId {
    let (_, stream) = host_stream(server, host).await;
    let name = format!("{prefix}{}", Uuid::new_v4().simple());
    sqlx::query("UPDATE mm_streams SET id = $1 WHERE id = $2")
        .bind(&name)
        .bind(&stream.0)
        .execute(&server.pool)
        .await
        .expect("rename stream");
    StreamId(name)
}

fn calls_for(server: &Server, stream: &StreamId) -> usize {
    let source = format!("stream-{}", stream.0);
    server.switch_calls.lock().unwrap().iter().filter(|c| **c == source).count()
}

#[tokio::test]
async fn the_host_pauses_and_a_repeat_changes_nothing() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    let path = format!("/streams/{}/pause", stream.0);
    let before = pauses("host");

    let (status, first) = post_as(&server, &path, &host).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["paused"], true, "{first}");
    assert_eq!(first["pause_reason"], "host", "{first}");
    assert_eq!(first["status"], "active", "{first}");
    assert!(first["paused_since"].is_string(), "{first}");
    assert_eq!(calls_for(&server, &stream), 1);

    let (status, second) = post_as(&server, &path, &host).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["paused_since"], first["paused_since"], "a repeat keeps the mark");
    assert_eq!(second["pause_reason"], "host", "{second}");
    assert_eq!(calls_for(&server, &stream), 2, "the switch is told on every call");
    assert_eq!(pauses("host"), before + 1, "only the first call counts");
}

#[tokio::test]
async fn only_the_host_may_pause() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    let before = pauses("host");

    let (status, body) =
        post_as(&server, &format!("/streams/{}/pause", stream.0), &user("other")).await;
    // `ErrorCode::Forbidden` answers 401 on this API (error.rs), as `resume` does.
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    let (_, now) = get(&server, &format!("/streams/{}", stream.0), &host).await;
    assert_unmarked(&now, "the host's stream after a refused pause");
    assert_eq!(calls_for(&server, &stream), 0);
    assert_eq!(pauses("host"), before);
}

#[tokio::test]
async fn pausing_an_unknown_stream_is_404() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let (status, body) = post_as(&server, "/streams/no-such-stream/pause", &user("host")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn pausing_an_ended_stream_is_410() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&stream.0)
        .execute(&server.pool)
        .await
        .expect("end stream");
    let before = pauses("host");

    let (status, body) = post_as(&server, &format!("/streams/{}/pause", stream.0), &host).await;
    assert_eq!(status, StatusCode::GONE, "{body}");
    assert_eq!(pauses("host"), before);
}

#[tokio::test]
async fn a_switch_failure_still_pauses() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let stream = host_named_stream(&server, &host, BROKEN).await;

    let (status, body) = post_as(&server, &format!("/streams/{}/pause", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paused"], true, "{body}");
    assert_eq!(body["pause_reason"], "host", "{body}");
    assert_eq!(calls_for(&server, &stream), 1);
}

#[tokio::test]
async fn pausing_a_source_the_switch_lacks_still_pauses() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let stream = host_named_stream(&server, &host, MISSING).await;

    let (status, body) = post_as(&server, &format!("/streams/{}/pause", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paused"], true, "{body}");
}

#[tokio::test]
async fn pause_skips_the_credit_check() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;

    // Billing on, the ladder refusing, and the host owing 500 against a deposit of 100.
    let mut cfg = Config::default();
    cfg.fleet.billing_enabled = true;
    cfg.fleet.ladder_mode = LadderMode::Degrade;
    cfg.fleet.wallet_currency = "eur".into();
    cfg.fleet.credit_minus_allowance_minor = 0;
    server.state.config_handle.store(cfg);
    let mut tx = server.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'").execute(&mut *tx).await.unwrap();
    sqlx::query("DELETE FROM mm_rate_card").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', 'egress_gb', 500)",
    )
    .execute(&server.pool)
    .await
    .expect("price");
    sqlx::query(
        "INSERT INTO mm_billing_state (id, charging_since, stopped_at) VALUES (true, now(), NULL)
         ON CONFLICT (id) DO UPDATE SET charging_since = EXCLUDED.charging_since, stopped_at = NULL",
    )
    .execute(&server.pool)
    .await
    .expect("charging on");
    let w = mm_db::wallet_db::PgWalletDb::new(server.pool.clone());
    w.create_wallet(&host, "eur", 0).await.expect("wallet");
    w.deposit(&host, "eur", 100, &format!("dep-{host}")).await.expect("deposit");
    sqlx::query(
        "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, 'b-pause', 'egress_gb', 1000, $2, now() - interval '5 minutes')",
    )
    .bind(&host)
    .bind(format!("pause-{host}"))
    .execute(&server.pool)
    .await
    .expect("usage");

    // Control: this fixture really does make the go-live gate refuse, so the pause below
    // passing proves it skips the credit check rather than the fixture being toothless.
    let cfg = server.state.config();
    assert_eq!(
        mm_api::credit_gate::start_decision(&server.state, &cfg, &host).await,
        mm_api::credit_gate::StartDecision::Refuse,
        "the fixture must refuse a go-live"
    );

    let (status, body) = post_as(&server, &format!("/streams/{}/pause", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paused"], true, "{body}");
}

/// With no mm-switch configured the sweep still ends a stream paused past the limit.
#[tokio::test]
async fn the_sweep_ends_a_paused_stream_when_no_switch_is_configured() {
    let _guard = locked().await;
    let Some(server) = start_with(false).await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    assert!(server.state.origin_switch_ref().is_none());

    let mut cfg = (*server.state.config()).clone();
    cfg.streaming.auto_end_grace_secs = 600;
    server.state.config_handle.store(cfg);
    sqlx::query(
        "UPDATE mm_streams SET paused_since = now() - interval '601 seconds', \
         pause_reason = 'publisher_gone' WHERE id = $1",
    )
    .bind(&stream.0)
    .execute(&server.pool)
    .await
    .expect("mark paused");

    let mut sweeper = mm_api::stream_lifecycle::StreamSweeper::new();
    let report = mm_api::stream_lifecycle::run_stream_sweep(&server.state, &mut sweeper).await;
    assert!(report.ended_paused.contains(&stream.0), "{report:?}");
}

#[tokio::test]
async fn resume_writes_no_room_event_and_keeps_the_mark() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    sqlx::query("UPDATE mm_streams SET state_event_id = '$started', sfu_room_id = $2 WHERE id = $1")
        .bind(&stream.0)
        .bind(format!("sfu-{}", stream.0))
        .execute(&server.pool)
        .await
        .expect("state event id and sfu room");

    let (status, body) = post_as(&server, &format!("/streams/{}/pause", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post_as(&server, &format!("/streams/{}/resume", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state_event_id"], "$started", "{body}");
    assert!(server.stub_hs.state_puts("com.matrixmedia.stream").is_empty());
    assert!(server.stub_hs.state_puts("dev.matrixmedia.stream").is_empty());

    let (status, now) = get(&server, &format!("/streams/{}", stream.0), &host).await;
    assert_eq!(status, StatusCode::OK, "{now}");
    assert_eq!(now["paused"], true, "resume keeps the pause mark: {now}");
    assert_eq!(now["pause_reason"], "host", "{now}");
    let generation: i32 = sqlx::query_scalar("SELECT marker_generation FROM mm_streams WHERE id = $1")
        .bind(&stream.0)
        .fetch_one(&server.pool)
        .await
        .expect("generation");
    assert_eq!(generation, 1, "resume does not bump the marker generation");
}

#[tokio::test]
async fn resume_of_an_ended_stream_is_410() {
    let _guard = locked().await;
    let Some(server) = start().await else { return };
    let host = user("host");
    let (_, stream) = host_stream(&server, &host).await;
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&stream.0)
        .execute(&server.pool)
        .await
        .expect("end stream");

    let (status, body) = post_as(&server, &format!("/streams/{}/resume", stream.0), &host).await;
    assert_eq!(status, StatusCode::GONE, "{body}");
}
