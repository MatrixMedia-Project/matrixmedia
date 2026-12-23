//! Flow tests for Phase S stream-marker hardening
//! (`mm_api::stream_lifecycle`).
//!
//! `AppState` is impractical to construct in tests (30+ fields), so the
//! lifecycle functions are factored over `MarkerContext` — these tests drive
//! them against:
//!   * a real PostgreSQL (env-gated on `MM_DATABASE_URL`, skip when unset —
//!     same harness as `feed_api.rs` / `permissions_test.rs`),
//!   * a tiny in-test axum stub homeserver that records every request and
//!     can be scripted per test (403-once / always-500 / always-ok),
//!   * a stub `SfuAdapter` whose participant list is test-controlled.
//!
//! All tests share one Postgres, so they serialize on a file-level lock and
//! force-end any lingering active streams before running sweep assertions.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_api::stream_lifecycle::{
    EndContext, MarkerContext, RecordingRelease, StreamSweeper, SweepPolicy,
    end_and_finalise_stream, end_and_finalise_stream_with_reason, finalize_stream_marker,
    sweep_tick,
};
use mm_core::config::{Config, MatrixConfig};
use mm_core::metrics::Metrics;
use mm_core::switch_client::{SwitchClient, switch_source_id};
use mm_core::types::{RoomId, StreamId, StreamStatus, UserId};
use mm_db::models::Stream;
use mm_db::{Database, PgDatabase};
use mm_matrix::client::HomeserverClient;
use mm_sfu::{
    CreateRoomRequest, EgressInfo, EgressStatus, ParticipantInfo, ParticipantPermissions,
    RoomStats, SfuAdapter, SfuError, SfuRoom, SfuToken,
};

// ---------------------------------------------------------------------------
// Postgres harness (env-gated, mirrors feed_api.rs)
// ---------------------------------------------------------------------------

use mm_db::test_support::require_or_try_pool as try_pool;

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| Mutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}

/// Serialize the tests in this file: the sweep iterates ALL active streams
/// in the shared DB, so concurrent tests would end each other's fixtures.
fn lifecycle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Force-end every active stream so a sweep run only sees this test's
/// fixture (lingering rows from earlier tests/runs would pollute reports).
async fn quiesce_active_streams(pool: &PgPool) {
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE status = 'active'")
        .execute(pool)
        .await
        .expect("quiesce active streams");
}

// ---------------------------------------------------------------------------
// Stub homeserver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    body: Value,
}

/// How the stub answers `PUT .../state/com.matrixmedia.stream/...`.
#[derive(Debug, Clone, Copy)]
enum StatePutMode {
    AlwaysOk,
    /// First stream-state PUT → 403 M_FORBIDDEN ("not in room"); later → ok.
    FailFirstThenOk,
    /// Every stream-state PUT → 500.
    AlwaysFail,
}

struct StubHomeserver {
    records: StdMutex<Vec<RecordedRequest>>,
    state_put_mode: StatePutMode,
    state_put_count: AtomicUsize,
    event_counter: AtomicUsize,
}

impl StubHomeserver {
    fn recorded(&self) -> Vec<RecordedRequest> {
        self.records.lock().unwrap().clone()
    }

    fn stream_state_puts(&self) -> Vec<RecordedRequest> {
        self.recorded()
            .into_iter()
            .filter(|r| r.method == "PUT" && r.path.contains("/state/com.matrixmedia.stream/"))
            .collect()
    }
}

async fn stub_fallback(State(stub): State<Arc<StubHomeserver>>, req: Request<Body>) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let bytes = axum::body::to_bytes(req.into_body(), 1_000_000)
        .await
        .unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

    stub.records.lock().unwrap().push(RecordedRequest {
        method: method.clone(),
        path: path.clone(),
        body,
    });

    // Scripted stream-state PUT.
    if method == "PUT" && path.contains("/state/com.matrixmedia.stream/") {
        let n = stub.state_put_count.fetch_add(1, Ordering::SeqCst);
        let fail = match stub.state_put_mode {
            StatePutMode::AlwaysOk => false,
            StatePutMode::FailFirstThenOk => n == 0,
            StatePutMode::AlwaysFail => true,
        };
        if fail {
            let (status, errcode) = match stub.state_put_mode {
                StatePutMode::FailFirstThenOk => (StatusCode::FORBIDDEN, "M_FORBIDDEN"),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN"),
            };
            return (
                status,
                axum::Json(json!({ "errcode": errcode, "error": "not in room" })),
            )
                .into_response();
        }
        let id = stub.event_counter.fetch_add(1, Ordering::SeqCst);
        return axum::Json(json!({ "event_id": format!("$stream-state-{id}:stub") }))
            .into_response();
    }

    // Synapse admin user login (ensure_bot_in_room step 1).
    if method == "POST" && path.contains("/_synapse/admin/v1/users/") && path.ends_with("/login") {
        return axum::Json(json!({ "access_token": "syn_user_tok" })).into_response();
    }
    // Invite + join (steps 2-3).
    if method == "POST" && path.ends_with("/invite") {
        return axum::Json(json!({})).into_response();
    }
    if method == "POST" && path.contains("/join") {
        return axum::Json(json!({ "room_id": "!stub:room" })).into_response();
    }
    // Power-levels read/write (step 4, best-effort).
    if path.contains("/state/m.room.power_levels") {
        if method == "GET" {
            return axum::Json(json!({ "users": {} })).into_response();
        }
        return axum::Json(json!({ "event_id": "$pl:stub" })).into_response();
    }
    // Any other state event (E2EE key clear, etc.).
    if method == "PUT" && path.contains("/state/") {
        return axum::Json(json!({ "event_id": "$other-state:stub" })).into_response();
    }
    // Timeline sends (feed broadcast.ended, notices).
    if method == "PUT" && path.contains("/send/") {
        let id = stub.event_counter.fetch_add(1, Ordering::SeqCst);
        return axum::Json(json!({ "event_id": format!("$timeline-{id}:stub") })).into_response();
    }

    axum::Json(json!({})).into_response()
}

/// Spawn the stub on an ephemeral port; returns its base URL + handle.
async fn spawn_stub(mode: StatePutMode) -> (Arc<StubHomeserver>, String) {
    let stub = Arc::new(StubHomeserver {
        records: StdMutex::new(Vec::new()),
        state_put_mode: mode,
        state_put_count: AtomicUsize::new(0),
        event_counter: AtomicUsize::new(0),
    });
    let app = axum::Router::new()
        .fallback(stub_fallback)
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub homeserver");
    let addr = listener.local_addr().expect("stub local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (stub, format!("http://{addr}"))
}

// ---------------------------------------------------------------------------
// Stub SFU
// ---------------------------------------------------------------------------

struct StubSfu {
    /// When true, `list_participants` reports an occupied room.
    occupied: AtomicBool,
    /// How many times `list_participants` was called.
    participant_calls: AtomicUsize,
    /// When `Some`, the stub supports egress and `list_egresses` answers this list.
    egresses: Option<Vec<EgressInfo>>,
    /// Where `stop_egress` and `delete_room` calls are written, with a DB snapshot each.
    journal: Option<(Journal, Observer)>,
}

impl StubSfu {
    fn empty() -> Self {
        Self {
            occupied: AtomicBool::new(false),
            participant_calls: AtomicUsize::new(0),
            egresses: None,
            journal: None,
        }
    }

    /// Journal `stop_egress` / `delete_room` calls, each with `observer`'s DB snapshot.
    fn journaled(mut self, journal: &Journal, observer: &Observer) -> Self {
        self.journal = Some((journal.clone(), observer.clone()));
        self
    }

    /// Claim egress support; `list_egresses` answers `egresses`.
    fn with_egresses(mut self, egresses: Vec<EgressInfo>) -> Self {
        self.egresses = Some(egresses);
        self
    }

    fn set_occupied(&self, occupied: bool) {
        self.occupied.store(occupied, Ordering::SeqCst);
    }

    async fn note(&self, call: String) {
        if let Some((journal, observer)) = &self.journal {
            journal.push(format!("{call} | {}", observer.snapshot().await));
        }
    }
}

fn egress(id: &str, status: EgressStatus) -> EgressInfo {
    EgressInfo {
        egress_id: id.to_string(),
        status,
        room_name: "room".to_string(),
        started_at: None,
        output_url: None,
    }
}

#[async_trait::async_trait]
impl SfuAdapter for StubSfu {
    fn name(&self) -> &str {
        "stub"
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
    async fn delete_room(&self, sfu_room_id: &str) -> Result<(), SfuError> {
        self.note(format!("delete_room {sfu_room_id}")).await;
        Ok(())
    }
    fn supports_egress(&self) -> bool {
        self.egresses.is_some()
    }
    async fn list_egresses(&self, _room_name: &str) -> Result<Vec<EgressInfo>, SfuError> {
        Ok(self.egresses.clone().unwrap_or_default())
    }
    async fn stop_egress(&self, egress_id: &str) -> Result<(), SfuError> {
        self.note(format!("stop_egress {egress_id}")).await;
        Ok(())
    }
    async fn generate_token(
        &self,
        _room: &SfuRoom,
        _participant: &ParticipantInfo,
        _permissions: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken {
            token: "stub-token".into(),
            url: "ws://stub".into(),
        })
    }
    async fn remove_participant(
        &self,
        _sfu_room_id: &str,
        _participant_id: &str,
    ) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(
        &self,
        sfu_room_id: &str,
    ) -> Result<Vec<ParticipantInfo>, SfuError> {
        self.participant_calls.fetch_add(1, Ordering::SeqCst);
        if self.occupied.load(Ordering::SeqCst) {
            Ok(vec![ParticipantInfo {
                sfu_participant_id: "p1".into(),
                identity: "@host:localhost".into(),
                name: None,
            }])
        } else {
            // A crashed host's room eventually disappears from LiveKit:
            // "room not found" must count as empty.
            Err(SfuError::RoomNotFound(sfu_room_id.to_string()))
        }
    }
    async fn room_stats(&self, sfu_room_id: &str) -> Result<RoomStats, SfuError> {
        Ok(RoomStats {
            sfu_room_id: sfu_room_id.to_string(),
            num_participants: 0,
            num_publishers: 0,
            num_subscribers: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Call journal + DB observer (step-order assertions)
// ---------------------------------------------------------------------------

/// The media-plane calls of an end, in the order the stubs received them.
#[derive(Clone, Default)]
struct Journal(Arc<StdMutex<Vec<String>>>);

impl Journal {
    fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }

    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// Reads one stream's DB state at the moment a stub is called, so a journal entry shows
/// which DB steps had already run: `stream=<status> switch_rec=<status>/<mp4_status>`.
#[derive(Clone)]
struct Observer {
    pool: PgPool,
    stream_id: String,
}

impl Observer {
    async fn snapshot(&self) -> String {
        let stream: String = sqlx::query_scalar("SELECT status FROM mm_streams WHERE id = $1")
            .bind(&self.stream_id)
            .fetch_one(&self.pool)
            .await
            .expect("observe stream");
        let rec: Option<(String, String)> = sqlx::query_as(
            "SELECT status, mp4_status FROM mm_recordings \
             WHERE stream_id = $1 AND egress_id LIKE 'mm-switch:%'",
        )
        .bind(&self.stream_id)
        .fetch_optional(&self.pool)
        .await
        .expect("observe recording");
        let rec = rec.map_or("no-row".to_string(), |(s, mp4)| format!("{s}/{mp4}"));
        format!("stream={stream} switch_rec={rec}")
    }
}

// ---------------------------------------------------------------------------
// Stub mm-switch
// ---------------------------------------------------------------------------

struct StubSwitch {
    journal: Journal,
    observer: Option<Observer>,
}

/// Journals `record/finalise` and source removal; answers the reads the end path's
/// spawned MP4 tracker may make.
async fn switch_fallback(State(stub): State<Arc<StubSwitch>>, req: Request<Body>) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let snapshot = match &stub.observer {
        Some(observer) => format!(" | {}", observer.snapshot().await),
        None => String::new(),
    };

    if method == "POST"
        && let Some(source) = path
            .strip_prefix("/api/sources/")
            .and_then(|rest| rest.strip_suffix("/record/finalise"))
    {
        stub.journal.push(format!("record_finalise {source}{snapshot}"));
        return axum::Json(json!({ "id": source, "state": "finished" })).into_response();
    }
    if method == "DELETE"
        && let Some(source) = path.strip_prefix("/api/sources/")
    {
        stub.journal.push(format!("remove_source {source}{snapshot}"));
        return axum::Json(json!({ "ok": "true" })).into_response();
    }
    if method == "GET" && path.starts_with("/api/recordings/") {
        return axum::Json(json!({ "status": "pending" })).into_response();
    }
    stub.journal.push(format!("unexpected {method} {path}"));
    (StatusCode::NOT_FOUND, "not stubbed").into_response()
}

async fn spawn_switch(journal: &Journal, observer: Option<&Observer>) -> Arc<SwitchClient> {
    let stub = Arc::new(StubSwitch {
        journal: journal.clone(),
        observer: observer.cloned(),
    });
    let app = axum::Router::new()
        .fallback(switch_fallback)
        .with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub switch");
    let addr = listener.local_addr().expect("stub switch addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Arc::new(SwitchClient::new(&format!("http://{addr}")))
}

/// A switch that accepts connections and never answers.
async fn spawn_hung_switch() -> Arc<SwitchClient> {
    let app = axum::Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        StatusCode::OK
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hung switch");
    let addr = listener.local_addr().expect("hung switch addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Arc::new(SwitchClient::new(&format!("http://{addr}")))
}

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

/// The shared end path's context over the test stubs. `public_url` feeds the
/// recording.available thumbnail hint.
fn end_ctx<'a>(
    marker: MarkerContext<'a>,
    sfu: &'a StubSfu,
    switch: Option<&'a Arc<SwitchClient>>,
    pool: Option<&'a PgPool>,
) -> EndContext<'a> {
    EndContext {
        marker,
        sfu,
        switch,
        pg_pool: pool,
        catalogue_pool: None,
        trending: None,
        public_url: "https://mm.example",
        switch_call_timeout: Duration::from_secs(5),
        state: None,
    }
}

/// Liveness only (no duration cap), as every sweep test before the cap used it.
fn liveness(grace: Duration) -> SweepPolicy {
    SweepPolicy {
        grace: Some(grace),
        max_broadcast: None,
    }
}

/// An open mm-switch recording row, exactly as `start_recording` inserts it.
async fn seed_switch_recording(pool: &PgPool, stream: &Stream) -> String {
    let id = format!("{}_rec1", stream.id);
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, \
         storage_key, storage_backend, mime_type, title, egress_id) \
         VALUES ($1, $2, $3, $4, 'recording', 'audio', $5, 'local', 'audio/webm', \
         'Recording: fixture', $6)",
    )
    .bind(&id)
    .bind(&stream.id)
    .bind(stream.room_id)
    .bind(&stream.host_user_id)
    .bind(format!("/data/recordings/{id}.webm"))
    .bind(format!("mm-switch:{}", switch_source_id(&stream.id)))
    .execute(pool)
    .await
    .expect("seed switch recording");
    id
}

/// An open LiveKit fallback recording row (egress path).
async fn seed_livekit_recording(pool: &PgPool, stream: &Stream, egress_id: &str) -> String {
    let id = format!("{}_seg1", stream.id);
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, \
         storage_key, storage_backend, mime_type, egress_id) \
         VALUES ($1, $2, $3, $4, 'recording', 'audio', $5, 'local', 'audio/mp4', $6)",
    )
    .bind(&id)
    .bind(&stream.id)
    .bind(stream.room_id)
    .bind(&stream.host_user_id)
    .bind(format!("/data/recordings/{id}.mp4"))
    .bind(egress_id)
    .execute(pool)
    .await
    .expect("seed livekit recording");
    id
}

/// A recording that became `ready` before this end (e.g. an earlier LiveKit segment),
/// optionally already hidden by a moderator.
async fn seed_ready_recording(pool: &PgPool, stream: &Stream, suffix: &str, hidden: bool) -> String {
    let id = format!("{}_{suffix}", stream.id);
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, \
         storage_key, storage_backend, mime_type, egress_id, completed_at, hidden, hidden_at) \
         VALUES ($1, $2, $3, $4, 'ready', 'audio', $5, 'local', 'audio/mp4', 'EG_earlier', now(), \
         $6, CASE WHEN $6 THEN now() END)",
    )
    .bind(&id)
    .bind(&stream.id)
    .bind(stream.room_id)
    .bind(&stream.host_user_id)
    .bind(format!("/data/recordings/{id}.mp4"))
    .bind(hidden)
    .execute(pool)
    .await
    .expect("seed ready recording");
    id
}

/// `(hidden, hidden_at is set)` of one recording row.
async fn hidden_state(pool: &PgPool, id: &str) -> (bool, bool) {
    sqlx::query_as("SELECT hidden, hidden_at IS NOT NULL FROM mm_recordings WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read hidden")
}

/// The `recording_id`s of the feed.recording.available events the stub homeserver received.
fn announced_recordings(stub: &StubHomeserver) -> Vec<String> {
    stub.recorded()
        .into_iter()
        .filter(|r| {
            r.method == "PUT"
                && r.path.contains("/send/com.steegler.matrixmedia.feed.recording.available/")
        })
        .filter_map(|r| r.body["recording_id"].as_str().map(str::to_owned))
        .collect()
}

/// `(status, completed_at is set, mp4_status)` of one recording row.
async fn recording_state(pool: &PgPool, id: &str) -> (String, bool, String) {
    sqlx::query_as(
        "SELECT status, completed_at IS NOT NULL, mp4_status FROM mm_recordings WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("read recording")
}

/// Move a stream's start into the past (the duration cap measures from `started_at`).
async fn backdate_start(pool: &PgPool, stream: &Stream, secs: i64) {
    sqlx::query("UPDATE mm_streams SET started_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(&stream.id)
        .bind(secs as f64)
        .execute(pool)
        .await
        .expect("backdate stream start");
}

fn test_matrix_config(homeserver_url: &str) -> MatrixConfig {
    MatrixConfig {
        homeserver_url: homeserver_url.to_string(),
        server_name: "localhost".to_string(),
        synapse_admin_token: "test-synapse-admin".to_string(),
        as_token: "test-as-token".to_string(),
        ..MatrixConfig::default()
    }
}

fn hs_client(homeserver_url: &str) -> HomeserverClient {
    HomeserverClient::new(
        homeserver_url.to_string(),
        "test-as-token".to_string(),
        "@mmbot:localhost".to_string(),
    )
}

/// Create a room + active stream fixture; returns (matrix_room_id, stream).
async fn seed_stream(db: &PgDatabase, tag: &str) -> (String, Stream) {
    let matrix_room_id = format!("!marker-{tag}-{}:localhost", uuid::Uuid::new_v4());
    let room = db
        .get_or_create_room(&RoomId(matrix_room_id.clone()))
        .await
        .expect("create room");
    let stream = db
        .create_stream(
            room.id,
            &UserId("@host:localhost".to_string()),
            Some("Phase S fixture"),
            "audio",
            Some(&format!("sfu-{tag}")),
            None,
            "core",
        )
        .await
        .expect("create stream");
    (matrix_room_id, stream)
}

// ---------------------------------------------------------------------------
// Flow tests
// ---------------------------------------------------------------------------

/// Flow: the terminal event is written even when the bot was missing from
/// the room — the first state PUT 403s, `ensure_bot_in_room` endpoints
/// succeed, and the retry lands the write.
#[tokio::test]
async fn terminal_event_written_despite_bot_missing_from_room() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::FailFirstThenOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (matrix_room_id, stream) = seed_stream(&db, "bot-missing").await;
    let stream_id = StreamId(stream.id.clone());

    // Mirror the end paths: DB transition happens before the Matrix write.
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("end stream in DB");

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };

    let terminal = finalize_stream_marker(&ctx, &stream, &matrix_room_id).await;
    let event_id = terminal.expect("terminal event must be written after retry");

    // Two stream-state PUTs: the 403 and the successful retry.
    let puts = stub.stream_state_puts();
    assert_eq!(puts.len(), 2, "expected 403 then retry: {puts:?}");
    let final_body = &puts[1].body;
    assert_eq!(final_body["status"], "ended");
    assert_eq!(final_body["stream_id"], stream.id.as_str());
    assert_eq!(
        final_body["marker_generation"], 2,
        "create=1, terminal bump=2"
    );
    assert!(final_body["ended_at_ms"].as_i64().unwrap() > 0);

    // ensure_bot_in_room hit the admin-login/invite/join endpoints.
    let recorded = stub.recorded();
    assert!(
        recorded
            .iter()
            .any(|r| r.path.contains("/_synapse/admin/v1/users/") && r.path.ends_with("/login")),
        "ensure_bot_in_room admin login not hit"
    );
    assert!(recorded.iter().any(|r| r.path.ends_with("/invite")));
    assert!(recorded.iter().any(|r| r.path.contains("/join")));

    // Terminal event id persisted; failure metric untouched.
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.ended_event_id.as_deref(), Some(event_id.as_str()));
    assert_eq!(row.marker_generation, 2);
    assert_eq!(metrics.stream_terminal_events_total.get(), 1);
    assert_eq!(metrics.stream_terminal_event_failures_total.get(), 0);
}

/// Flow: permanent write failure is loud, not silent — 3 attempts, `None`,
/// failure metric incremented, and the DB end transition is NOT rolled back.
#[tokio::test]
async fn permanent_terminal_write_failure_is_loud_not_silent() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysFail).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (matrix_room_id, stream) = seed_stream(&db, "perma-fail").await;
    let stream_id = StreamId(stream.id.clone());
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("end stream in DB");

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };

    let terminal = finalize_stream_marker(&ctx, &stream, &matrix_room_id).await;
    assert!(terminal.is_none(), "permanent failure must return None");

    assert_eq!(
        stub.stream_state_puts().len(),
        3,
        "exactly three write attempts"
    );
    assert_eq!(metrics.stream_terminal_event_failures_total.get(), 1);
    assert_eq!(metrics.stream_terminal_events_total.get(), 0);

    // The Matrix failure must never roll back the DB end.
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "ended");
    assert!(row.ended_event_id.is_none());
}

/// Flow: the liveness sweep marks a stale stream ended, writes the terminal
/// marker, and emits feed.broadcast.ended.
#[tokio::test]
async fn sweep_marks_stale_stream_ended_and_writes_marker() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-stale").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    // Grace forced to 0: the empty SFU room is already past the window.
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(0)))
        .await;
    assert!(
        report.ended.contains(&stream.id),
        "first sweep with zero grace must end the stale stream: {report:?}"
    );
    assert_eq!(report.marker_failures, 0);

    // Second run: nothing left to end.
    let report2 = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(0)))
        .await;
    assert!(report2.ended.is_empty());

    // DB: status flipped, ended_at set, terminal id persisted.
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "ended");
    assert!(row.ended_at.is_some(), "ended_at must be set");
    assert!(row.ended_event_id.is_some(), "terminal event id persisted");

    // Matrix: terminal marker PUT + feed broadcast.ended send recorded.
    let puts = stub.stream_state_puts();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].body["status"], "ended");
    assert_eq!(puts[0].body["stream_id"], stream.id.as_str());
    assert!(
        stub.recorded().iter().any(|r| r.method == "PUT"
            && r
                .path
                .contains("/send/com.steegler.matrixmedia.feed.broadcast.ended/")),
        "feed broadcast.ended must be emitted"
    );
    assert_eq!(metrics.stream_terminal_events_total.get(), 1);
}

/// Flow: the sweep respects the resume grace window — a stream inside the
/// window stays live with no Matrix write, and an occupied SFU room (the host
/// reconnected) clears the clock so the sweep never kills the resumed stream.
#[tokio::test]
async fn sweep_respects_resume_grace_window() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-grace").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    // Inside the 600s grace window: the empty room only starts the clock.
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(600)))
        .await;
    assert!(report.ended.is_empty(), "grace window must protect the stream");
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "active");
    assert!(
        stub.stream_state_puts().is_empty(),
        "no Matrix write inside the grace window"
    );

    // Host reconnected to the SFU: the sweep clears the emptiness clock and
    // never kills the resumed stream.
    sfu.set_occupied(true);
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(600)))
        .await;
    assert!(report.ended.is_empty());
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "active", "resumed stream must stay live");

    // Cleanup so later sweep tests start quiet.
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// The sweep's liveness rule counts a broadcast the switch carries as live: hosts publish
/// only to mm-switch, so LiveKit's room is empty (it answers `[]` for a room it does not
/// know) and the old LiveKit-only rule auto-ended every broadcast after the grace period.
#[tokio::test]
async fn sweep_does_not_end_an_empty_room_stream_the_switch_carries() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-switch-live").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    // (i) The switch lists an active `stream-{id}` source; the room is empty; grace is 0.
    let live: HashSet<String> = HashSet::from([switch_source_id(&stream.id)]);
    for _ in 0..2 {
        let report = sweeper
            .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&live), liveness(Duration::from_secs(0)))
            .await;
        assert_eq!(report.checked, 1);
        assert!(
            report.ended.is_empty(),
            "a broadcast the switch carries is live: {report:?}"
        );
    }
    assert_eq!(
        sweeper.tracked(),
        0,
        "a live broadcast keeps no emptiness clock"
    );
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "active");
    assert!(stub.stream_state_puts().is_empty(), "no Matrix write");

    // (ii) The switch answered but does not carry THIS broadcast (another one is live):
    // the empty room is judged on its own and the stream is ended.
    let others: HashSet<String> = HashSet::from([switch_source_id("some-other-stream")]);
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&others), liveness(Duration::from_secs(0)))
        .await;
    assert!(
        report.ended.contains(&stream.id),
        "a live set without this stream's source must not protect it: {report:?}"
    );
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "ended");
}

/// (iii) `live_sources = None` — no switch configured, or its list was unavailable this tick —
/// falls back to the LiveKit-only rule: an empty room past the grace is ended. (A switch
/// outage longer than the grace period still ends broadcasts: the switch carries all media.)
#[tokio::test]
async fn sweep_without_a_switch_list_falls_back_to_the_livekit_rule() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-switch-none").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(0)))
        .await;
    assert!(
        report.ended.contains(&stream.id),
        "no switch list: the LiveKit rule applies: {report:?}"
    );
    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "ended");
}

/// `sweep_tick` hands the tick's live set to the rule: a carried stream starts no clock, an
/// uncarried one does (inside the grace window nothing is ended either way).
#[tokio::test]
async fn sweep_tick_passes_the_live_sources_to_the_rule() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-tick-live").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let mut cfg = Config::default();
    cfg.streaming.auto_end_grace_secs = 600;

    let live: HashSet<String> = HashSet::from([switch_source_id(&stream.id)]);
    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), Some(&live), &mut sweeper).await;
    assert!(report.ended.is_empty());
    assert_eq!(sweeper.tracked(), 0, "carried by the switch: no clock");

    let none_live: HashSet<String> = HashSet::new();
    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), Some(&none_live), &mut sweeper).await;
    assert!(report.ended.is_empty());
    assert_eq!(
        sweeper.tracked(),
        1,
        "not carried, empty room: the clock starts"
    );

    // The switch carries it again (host resumed): the clock is cleared.
    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), Some(&live), &mut sweeper).await;
    assert!(report.ended.is_empty());
    assert_eq!(sweeper.tracked(), 0);

    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "active");
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// Flow: a fully paused sweep tick (`streaming.auto_end_grace_secs == 0` AND
/// `streaming.max_broadcast_secs == 0`) must be a pure early return — it never lists
/// active streams, never touches the DB, and never ends anything.
#[tokio::test]
async fn sweep_tick_off_never_touches_the_db() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-off").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    let mut cfg = Config::default();
    cfg.streaming.auto_end_grace_secs = 0;
    cfg.streaming.max_broadcast_secs = 0;

    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), None, &mut sweeper).await;
    assert_eq!(
        report.checked, 0,
        "a paused sweep must not list/examine any streams"
    );
    assert!(report.ended.is_empty());

    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.status, "active", "a paused sweep must never end a stream");

    // Cleanup so later sweep tests start quiet.
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// Flow: a clock started while the sweep is active must not survive a pause. Before
/// `sweep_tick` existed, the disabled path returned early without ever calling
/// `StreamSweeper::run_once`, so `empty_since` was never pruned — a clock started
/// before the pause stayed frozen for the whole paused interval. Un-pausing later
/// then saw that frozen clock as having elapsed the ENTIRE gap (paused time
/// included), which could auto-end a stream that had simply reconnected while the
/// sweep was off.
#[tokio::test]
async fn sweep_tick_off_resets_tracked_clocks() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-reset").await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext {
        hs_client: &client,
        db: &db,
        matrix: &matrix_cfg,
        metrics: &metrics,
    };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    // Active sweep, generous grace: the empty room only starts a clock — the
    // stream must not be touched.
    let mut cfg_on = Config::default();
    cfg_on.streaming.auto_end_grace_secs = 600;
    let report = sweep_tick(&cfg_on, &end_ctx(ctx, &sfu, None, Some(&pool)), None, &mut sweeper).await;
    assert!(report.ended.is_empty());
    assert_eq!(sweeper.tracked(), 1, "the empty room must start a clock");

    // Operator pauses the liveness rule: the clock must be CLEARED, not left frozen. The
    // duration cap keeps its default (12 h), so the tick still lists the streams — the
    // fresh one is under the cap and untouched. (Both rules off touches nothing at all:
    // `sweep_tick_off_never_touches_the_db`.)
    let mut cfg_off = Config::default();
    cfg_off.streaming.auto_end_grace_secs = 0;
    let report = sweep_tick(&cfg_off, &end_ctx(ctx, &sfu, None, Some(&pool)), None, &mut sweeper).await;
    assert!(report.ended.is_empty(), "{report:?}");
    assert_eq!(
        sweeper.tracked(),
        0,
        "a paused tick must reset tracked clocks, not leave them frozen"
    );

    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(
        row.status, "active",
        "still active — never touched by the paused tick"
    );

    // Cleanup so later sweep tests start quiet.
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// Unit (DB-backed): marker_generation is strictly monotonic per stream.
#[tokio::test]
async fn marker_generation_bump_is_monotonic() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let db = PgDatabase::from_pool(pool.clone());
    let (_room, stream) = seed_stream(&db, "generation").await;
    let stream_id = StreamId(stream.id.clone());

    assert_eq!(stream.marker_generation, 1, "create starts at generation 1");
    let g2 = db.bump_stream_marker_generation(&stream_id).await.unwrap();
    let g3 = db.bump_stream_marker_generation(&stream_id).await.unwrap();
    let g4 = db.bump_stream_marker_generation(&stream_id).await.unwrap();
    assert_eq!((g2, g3, g4), (2, 3, 4));

    let row = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(row.marker_generation, 4);

    // Cleanup.
    db.update_stream_status(&stream_id, StreamStatus::Ended)
        .await
        .expect("cleanup");
}

// ---------------------------------------------------------------------------
// The shared end path (host end + sweep): media finalisation
// ---------------------------------------------------------------------------

/// Flow (the crashed-host bug): a stream the sweep auto-ends gets the same media
/// finalisation as a host end. Before, the sweep only flipped the DB row and wrote the
/// marker: the open mm-switch recording stayed `recording` (no `record/finalise`, so the
/// WebM had no trailer) and the dead `stream-{id}` source stayed on the switch.
#[tokio::test]
async fn sweep_end_finalises_the_switch_recording_and_removes_the_source() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "sweep-rec").await;
    let rec_id = seed_switch_recording(&pool, &stream).await;
    let source = switch_source_id(&stream.id);

    let journal = Journal::default();
    let observer = Observer { pool: pool.clone(), stream_id: stream.id.clone() };
    let switch = spawn_switch(&journal, Some(&observer)).await;
    let sfu = StubSfu::empty().journaled(&journal, &observer);

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let mut sweeper = StreamSweeper::new();

    // The crashed host's switch source is inactive (not in the live set); grace 0.
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), Some(&HashSet::new()), liveness(Duration::ZERO))
        .await;
    assert_eq!(report.ended, vec![stream.id.clone()], "{report:?}");

    // The switch closed the recording and dropped the dead source; the SFU room went last.
    // The row is already `ended` when the source goes: removing it tells the viewers the
    // broadcast is over, and the stream they then re-check must no longer read as live.
    assert_eq!(
        journal.entries(),
        vec![
            format!("record_finalise {source} | stream=active switch_rec=recording/none"),
            format!("remove_source {source} | stream=ended switch_rec=ready/pending"),
            format!("delete_room sfu-sweep-rec | stream=ended switch_rec=ready/pending"),
        ]
    );
    assert_eq!(
        recording_state(&pool, &rec_id).await,
        ("ready".to_string(), true, "pending".to_string()),
        "the recording is a VOD now, with its MP4 rendition tracked"
    );
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "ended");

    // Newsfeed: the recording is announced like after a host end.
    assert!(
        stub.recorded().iter().any(|r| r.method == "PUT"
            && r.path.contains("/send/com.steegler.matrixmedia.feed.recording.available/")
            && r.body["recording_id"] == rec_id.as_str()),
        "feed recording.available must be emitted for the finalised recording"
    );
}

/// The shared end path keeps `end_stream`'s step order: LiveKit egress cleanup →
/// switch `record/finalise` → recording `ready` flip → MP4 tracking → switch source
/// removal → SFU room delete → stream status update. The journal's DB snapshot at each
/// call shows which DB steps had run.
#[tokio::test]
async fn the_shared_end_path_keeps_end_streams_step_order() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "end-order").await;
    let switch_rec = seed_switch_recording(&pool, &stream).await;
    let lk_rec = seed_livekit_recording(&pool, &stream, "EG_fallback").await;
    let source = switch_source_id(&stream.id);

    let journal = Journal::default();
    let observer = Observer { pool: pool.clone(), stream_id: stream.id.clone() };
    let switch = spawn_switch(&journal, Some(&observer)).await;
    // LiveKit lists the fallback egress (running) and an old one it already finished.
    let sfu = StubSfu::empty()
        .with_egresses(vec![
            egress("EG_fallback", EgressStatus::Active),
            egress("EG_old", EgressStatus::Complete),
        ])
        .journaled(&journal, &observer);

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let outcome = end_and_finalise_stream(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), &stream, RecordingRelease::Publish)
        .await
        .expect("the end succeeds");
    assert!(outcome.marker_written);

    assert_eq!(
        journal.entries(),
        vec![
            "stop_egress EG_fallback | stream=active switch_rec=recording/none".to_string(),
            format!("record_finalise {source} | stream=active switch_rec=recording/none"),
            format!("remove_source {source} | stream=ended switch_rec=ready/pending"),
            "delete_room sfu-end-order | stream=ended switch_rec=ready/pending".to_string(),
        ]
    );
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "ended");
    assert_eq!(recording_state(&pool, &switch_rec).await, ("ready".to_string(), true, "pending".to_string()));
    // Only mm-switch recordings get an MP4 rendition.
    assert_eq!(recording_state(&pool, &lk_rec).await, ("ready".to_string(), true, "none".to_string()));
    assert_eq!(metrics.streams_ended_total.get(), 1);
}

/// An end that has something to tell viewers (the demotion ladder's "balance ran out")
/// runs the SAME end path as the host's — recorder finalised, switch source removed,
/// stream ended — and carries its reason on the terminal marker. A second, partial end
/// path is how the sweep once left switch sources and recordings behind.
#[tokio::test]
async fn an_end_with_a_reason_runs_the_shared_path_and_carries_the_reason() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "end-reason").await;
    let source = switch_source_id(&stream.id);

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let outcome = end_and_finalise_stream_with_reason(
        &end_ctx(ctx, &sfu, Some(&switch), None),
        &stream,
        RecordingRelease::Publish,
        Some("This broadcast ended because its balance ran out."),
    )
    .await
    .expect("the end succeeds");

    assert!(outcome.ended_now && outcome.marker_written);
    assert_eq!(
        journal.entries(),
        vec![format!("record_finalise {source}"), format!("remove_source {source}")],
        "the full shared path, not a partial copy"
    );
    let puts = stub.stream_state_puts();
    assert_eq!(
        puts.last().expect("a terminal marker").body["reason"],
        "This broadcast ended because its balance ran out."
    );
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "ended");
}

/// With monetization off mm-core has no `pg_pool`, so `start_recording` writes no row —
/// but mm-switch still records. The end path must close the switch recorder anyway
/// (`record/finalise` is idempotent: 404 when nothing records) and drop the source.
#[tokio::test]
async fn the_switch_recorder_is_finalised_even_without_a_recording_row() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "no-pool").await;
    let source = switch_source_id(&stream.id);

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    end_and_finalise_stream(&end_ctx(ctx, &sfu, Some(&switch), None), &stream, RecordingRelease::Publish)
        .await
        .expect("the end succeeds");

    assert_eq!(
        journal.entries(),
        vec![format!("record_finalise {source}"), format!("remove_source {source}")]
    );
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "ended");
}

// ---------------------------------------------------------------------------
// Maximum broadcast duration (streaming.max_broadcast_secs)
// ---------------------------------------------------------------------------

/// A broadcast older than the cap is ended even though it is live (the switch carries
/// it), through the shared end path — so its recording is finalised too. A live
/// broadcast under the cap is untouched.
#[tokio::test]
async fn sweep_ends_a_live_broadcast_past_the_maximum_duration() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_r1, old) = seed_stream(&db, "cap-old").await;
    let (_r2, young) = seed_stream(&db, "cap-young").await;
    backdate_start(&pool, &old, 3 * 3600).await;
    backdate_start(&pool, &young, 3600).await;
    seed_switch_recording(&pool, &old).await;

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let live: HashSet<String> =
        HashSet::from([switch_source_id(&old.id), switch_source_id(&young.id)]);

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let mut sweeper = StreamSweeper::new();

    let policy = SweepPolicy {
        grace: Some(Duration::from_secs(600)),
        max_broadcast: Some(Duration::from_secs(2 * 3600)),
    };
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), Some(&live), policy)
        .await;

    assert_eq!(report.ended, vec![old.id.clone()], "{report:?}");
    assert_eq!(report.over_max_duration, vec![old.id.clone()]);
    assert!(
        journal.entries().contains(&format!("record_finalise {}", switch_source_id(&old.id))),
        "the capped broadcast's recording is finalised: {:?}",
        journal.entries()
    );
    assert_eq!(db.get_stream(&StreamId(young.id.clone())).await.unwrap().unwrap().status, "active");

    db.update_stream_status(&StreamId(young.id.clone()), StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// The cap is its own rule: it still applies while the liveness sweep is paused
/// (`auto_end_grace_secs = 0`), and `max_broadcast_secs = 0` means no limit.
#[tokio::test]
async fn the_duration_cap_applies_while_the_liveness_sweep_is_off() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_r, stream) = seed_stream(&db, "cap-sweep-off").await;
    backdate_start(&pool, &stream, 2 * 3600).await;
    let stream_id = StreamId(stream.id.clone());

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    // Liveness off and no cap: nothing happens (the empty room is not judged at all).
    let mut cfg = Config::default();
    cfg.streaming.auto_end_grace_secs = 0;
    cfg.streaming.max_broadcast_secs = 0;
    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), None, &mut sweeper).await;
    assert!(report.ended.is_empty(), "{report:?}");
    assert_eq!(db.get_stream(&stream_id).await.unwrap().unwrap().status, "active");

    // Liveness off, cap 1 h: the 2 h old broadcast is ended by the cap alone.
    cfg.streaming.max_broadcast_secs = 3600;
    let report = sweep_tick(&cfg, &end_ctx(ctx, &sfu, None, Some(&pool)), None, &mut sweeper).await;
    assert_eq!(report.ended, vec![stream.id.clone()], "{report:?}");
    assert_eq!(report.over_max_duration, vec![stream.id.clone()]);
    assert_eq!(
        sfu.participant_calls.load(Ordering::SeqCst),
        0,
        "with the liveness rule off the SFU is never asked"
    );
    assert_eq!(db.get_stream(&stream_id).await.unwrap().unwrap().status, "ended");
}

/// Ending an already-ended stream repeats only the idempotent media cleanup — no second
/// marker, feed event, recording announcement or metric. It happens routinely: the host
/// taps Stop after the sweep or the cap ended the broadcast (Android keeps showing
/// "LIVE"), or the sweep ends a stream from a snapshot the host ended meanwhile (the
/// second call here passes the same stale `active` row).
#[tokio::test]
async fn ending_an_already_ended_stream_only_repeats_the_media_cleanup() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "end-twice").await;
    seed_switch_recording(&pool, &stream).await;
    let stream_id = StreamId(stream.id.clone());

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let first = end_and_finalise_stream(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), &stream, RecordingRelease::Publish)
        .await
        .expect("first end");
    assert!(first.ended_now && first.marker_written, "{first:?}");
    let after_first = db.get_stream(&stream_id).await.unwrap().unwrap();
    let matrix_requests = stub.recorded().len();

    let second = end_and_finalise_stream(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), &stream, RecordingRelease::Publish)
        .await
        .expect("a second end is not an error");
    assert!(!second.ended_now && !second.marker_written, "{second:?}");

    assert_eq!(stub.recorded().len(), matrix_requests, "no Matrix write the second time");
    let after_second = db.get_stream(&stream_id).await.unwrap().unwrap();
    assert_eq!(after_second.ended_event_id, after_first.ended_event_id);
    assert_eq!(after_second.marker_generation, after_first.marker_generation);
    assert_eq!(after_second.ended_at, after_first.ended_at);
    assert_eq!(metrics.streams_ended_total.get(), 1);
    // The media cleanup is idempotent and runs again (it removes a source a host app may
    // have republished on an unsigned switch).
    let removals = journal.entries().iter().filter(|e| e.starts_with("remove_source")).count();
    assert_eq!(removals, 2);
}

/// The media is cut even when the DB transition fails. A force-stopped broadcast must stop
/// reaching viewers whatever the database does: the switch source and the SFU room go,
/// and only then is the DB error returned (the sweep retries the still-active row). The
/// transition runs before the source removal so viewers re-checking on the switch's
/// "ended" message see the row ended; it must not take the media cleanup hostage.
#[tokio::test]
async fn a_failed_db_transition_still_cuts_the_media() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "end-db-fails").await;
    let source = switch_source_id(&stream.id);

    // Real Postgres failure: this stream's row refuses every UPDATE.
    sqlx::query(&format!(
        "CREATE OR REPLACE FUNCTION mm_test_refuse_end() RETURNS trigger AS $$ \
         BEGIN IF NEW.id = '{}' THEN RAISE EXCEPTION 'injected end failure'; END IF; \
         RETURN NEW; END $$ LANGUAGE plpgsql",
        stream.id
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DROP TRIGGER IF EXISTS mm_test_refuse_end ON mm_streams").execute(&pool).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER mm_test_refuse_end BEFORE UPDATE ON mm_streams \
         FOR EACH ROW EXECUTE FUNCTION mm_test_refuse_end()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty().journaled(&journal, &Observer { pool: pool.clone(), stream_id: stream.id.clone() });
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let result =
        end_and_finalise_stream(&end_ctx(ctx, &sfu, Some(&switch), Some(&pool)), &stream, RecordingRelease::Withhold).await;

    sqlx::query("DROP TRIGGER mm_test_refuse_end ON mm_streams").execute(&pool).await.unwrap();
    sqlx::query("DROP FUNCTION mm_test_refuse_end()").execute(&pool).await.unwrap();

    assert!(result.is_err(), "the DB failure is returned: {result:?}");
    let entries = journal.entries();
    assert!(
        entries.iter().any(|e| e.starts_with(&format!("remove_source {source}"))),
        "the switch source must go despite the DB failure: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| e.starts_with("delete_room ")),
        "the SFU room must go despite the DB failure: {entries:?}"
    );
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "active");
    assert_eq!(metrics.streams_ended_total.get(), 0);
}

/// A wedged mm-switch cannot hang an end (the host's request or a sweep tick): each switch
/// call in the end path is bounded by `switch_call_timeout`, and the end goes on.
#[tokio::test]
async fn a_hung_switch_does_not_hang_the_end() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "hung-switch").await;
    let switch = spawn_hung_switch().await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let mut ectx = end_ctx(ctx, &sfu, Some(&switch), Some(&pool));
    ectx.switch_call_timeout = Duration::from_millis(200);

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(10), end_and_finalise_stream(&ectx, &stream, RecordingRelease::Publish))
        .await
        .expect("the end must not wait on a hung switch")
        .expect("the end succeeds");
    assert!(outcome.ended_now);
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap().status, "ended");
}

// ---------------------------------------------------------------------------
// Force-stop (admin / moderation): finalise, but withhold
// ---------------------------------------------------------------------------

/// An admin or moderation force-stop runs the same media finalisation as a host end (the
/// recorder is closed, the source removed: nothing keeps writing to disk), but the
/// recordings it finalises are WITHHELD — `ready` and hidden, never announced — because
/// publishing a force-stopped broadcast is the operator's call (moderation
/// `unhide_recording`). A recording that was already public before the force-stop is
/// left alone.
#[tokio::test]
async fn a_force_stop_withholds_the_recordings_it_finalises() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "force-stop").await;
    let earlier = seed_ready_recording(&pool, &stream, "seg0", false).await;
    let open = seed_switch_recording(&pool, &stream).await;
    let source = switch_source_id(&stream.id);

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let outcome = end_and_finalise_stream(
        &end_ctx(ctx, &sfu, Some(&switch), Some(&pool)),
        &stream,
        RecordingRelease::Withhold,
    )
    .await
    .expect("the force-stop succeeds");

    assert!(outcome.ended_now && outcome.marker_written, "{outcome:?}");
    assert_eq!(outcome.withheld_recordings, vec![open.clone()]);
    // The media plane is finalised exactly like a host end.
    assert_eq!(
        journal.entries(),
        vec![format!("record_finalise {source}"), format!("remove_source {source}")]
    );
    // Finalised (with its MP4 tracked, for a later unhide) but hidden.
    assert_eq!(recording_state(&pool, &open).await, ("ready".to_string(), true, "pending".to_string()));
    assert_eq!(hidden_state(&pool, &open).await, (true, true));
    // Already public before the force-stop: untouched.
    assert_eq!(hidden_state(&pool, &earlier).await, (false, false));
    // Nothing is announced; the LIVE indicator still flips off.
    assert_eq!(announced_recordings(&stub), Vec::<String>::new());
    assert!(
        stub.recorded().iter().any(|r| r.method == "PUT"
            && r.path.contains("/send/com.steegler.matrixmedia.feed.broadcast.ended/")),
        "feed broadcast.ended must still be emitted"
    );
    assert_eq!(metrics.streams_ended_total.get(), 1);
}

/// A host end announces the recordings of the stream that are `ready` — but never one a
/// moderator hid. (It used to select every `ready` row, hidden or not.)
#[tokio::test]
async fn a_host_end_never_announces_a_hidden_recording() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_matrix_room_id, stream) = seed_stream(&db, "hidden-announce").await;
    let moderated = seed_ready_recording(&pool, &stream, "seg0", true).await;
    let open = seed_switch_recording(&pool, &stream).await;

    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };

    let outcome = end_and_finalise_stream(
        &end_ctx(ctx, &sfu, Some(&switch), Some(&pool)),
        &stream,
        RecordingRelease::Publish,
    )
    .await
    .expect("the end succeeds");

    assert!(outcome.withheld_recordings.is_empty(), "{outcome:?}");
    assert_eq!(announced_recordings(&stub), vec![open.clone()]);
    assert!(hidden_state(&pool, &moderated).await.0, "still hidden");
    assert_eq!(hidden_state(&pool, &open).await, (false, false));
}

/// Search (C1): a host end writes a recording's `vod` catalogue row only when the stream's
/// room is a listed channel (a local `kind=room` catalogue row exists for it). A room that
/// is not a channel (encrypted, invite-only, unlisted, MatrixMedia off) gets none.
#[tokio::test]
async fn a_host_end_catalogues_its_recordings_only_in_a_listed_channel() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let journal = Journal::default();
    let switch = spawn_switch(&journal, None).await;
    let sfu = StubSfu::empty();
    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let origin = matrix_cfg.server_name.clone();

    let mut catalogued = Vec::new();
    for listed in [false, true] {
        let (matrix_room_id, stream) =
            seed_stream(&db, if listed { "vod-channel" } else { "vod-private" }).await;
        assert!(stream.discoverable && !stream.e2ee_enabled, "a catalogable stream");
        if listed {
            let channel = mm_db::catalog_db::room_entry(&origin, &matrix_room_id, "Listed");
            mm_db::catalog_db::upsert_entry(&pool, &channel).await.expect("channel row");
        }
        let open = seed_switch_recording(&pool, &stream).await;
        let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
        let mut end = end_ctx(ctx, &sfu, Some(&switch), Some(&pool));
        end.catalogue_pool = Some(&pool);
        end_and_finalise_stream(&end, &stream, RecordingRelease::Publish)
            .await
            .expect("the end succeeds");
        let has_row: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue
                            WHERE origin_server = $1 AND kind = 'vod' AND resource_id = $2)",
        )
        .bind(&origin)
        .bind(&open)
        .fetch_one(&pool)
        .await
        .expect("catalogue read");
        catalogued.push((listed, has_row));
        sqlx::query("DELETE FROM mm_public_catalogue WHERE resource_id = ANY($1)")
            .bind(vec![open.clone(), matrix_room_id.clone()])
            .execute(&pool)
            .await
            .expect("cleanup");
    }
    assert_eq!(catalogued, vec![(false, false), (true, true)]);
}

/// A stream keeps the media path state it started in. The state is read
/// from the live settings when the stream starts (`starting_media_path`, what stream
/// creation stores) and written on the row; changing the setting afterwards changes the
/// state of new streams only.
#[tokio::test]
async fn a_stream_keeps_the_state_it_started_in() {
    use mm_core::config::{FleetMode, MediaPath};
    use mm_core::config_handle::ConfigHandle;

    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    // The sweep tests count every active stream: start none while one runs.
    let _guard = lifecycle_lock().lock().await;
    let db = PgDatabase::from_pool(pool.clone());

    let mut config = Config::default();
    config.fleet.mode = FleetMode::On;
    config.fleet.media_path = MediaPath::RelayAfterThreshold;
    let live = ConfigHandle::new(config.clone());

    let start = |tag: &'static str| {
        let db = &db;
        let live = &live;
        async move {
            let room = db
                .get_or_create_room(&RoomId(format!(
                    "!media-path-{tag}-{}:localhost",
                    uuid::Uuid::new_v4()
                )))
                .await
                .expect("create room");
            db.create_stream(
                room.id,
                &UserId("@host:localhost".to_string()),
                Some("Media path fixture"),
                "video",
                None,
                None,
                mm_api::client::starting_media_path(&live.load()).as_str(),
            )
            .await
            .expect("create stream")
        }
    };
    let stored = |id: String| {
        let db = &db;
        async move {
            db.get_stream(&StreamId(id))
                .await
                .expect("read stream")
                .expect("stream exists")
                .media_path
        }
    };

    let early = start("early").await;
    assert_eq!(early.media_path, "relay_after_threshold");

    // The setting goes back to core while the stream is live.
    config.fleet.media_path = MediaPath::Core;
    live.store(config.clone());
    assert_eq!(
        stored(early.id.clone()).await,
        "relay_after_threshold",
        "a change of fleet.media_path never touches a stream that already started"
    );
    let late = start("late").await;
    assert_eq!(
        stored(late.id.clone()).await,
        "core",
        "new streams take the new setting"
    );

    // Under a fleet that is not on, every state is core.
    config.fleet.media_path = MediaPath::RelayAfterThreshold;
    config.fleet.mode = FleetMode::Frozen;
    live.store(config);
    let frozen = start("frozen").await;
    assert_eq!(stored(frozen.id.clone()).await, "core");

    for id in [early.id, late.id, frozen.id] {
        db.update_stream_status(&StreamId(id), StreamStatus::Ended)
            .await
            .expect("end stream");
    }
}

/// Mark a stream paused `secs` ago, as the pause watcher does (the mark is in the DB, so a
/// fresh sweeper after a restart sees it).
async fn mark_paused(pool: &PgPool, stream: &Stream, secs: i64) {
    sqlx::query(
        "UPDATE mm_streams SET paused_since = now() - make_interval(secs => $2), \
         pause_reason = 'publisher_gone' WHERE id = $1",
    )
    .bind(&stream.id)
    .bind(secs as f64)
    .execute(pool)
    .await
    .expect("mark stream paused");
}

/// A marked stream past the grace is ended in ONE tick by a fresh sweeper (no in-memory clock
/// needed); the pause length is observed.
#[tokio::test]
async fn a_stream_paused_past_the_limit_is_ended_in_one_tick() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_room, stream) = seed_stream(&db, "paused-past").await;
    mark_paused(&pool, &stream, 601).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let empty: HashSet<String> = HashSet::new();

    let observed = mm_core::metrics_global::STREAM_PAUSE_SECONDS.get_sample_count();
    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&empty), liveness(Duration::from_secs(600)))
        .await;

    assert_eq!(report.ended_paused, vec![stream.id.clone()], "{report:?}");
    assert!(report.ended.contains(&stream.id));
    assert_eq!(sweeper.tracked(), 0);
    let row = db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap();
    assert_eq!(row.status, "ended");
    assert!(row.paused_since.is_none(), "ending clears the mark");
    assert!(mm_core::metrics_global::STREAM_PAUSE_SECONDS.get_sample_count() > observed);
}

/// A marked stream inside the limit is left alone and keeps no in-memory clock.
#[tokio::test]
async fn a_stream_paused_inside_the_limit_keeps_no_clock() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_room, stream) = seed_stream(&db, "paused-inside").await;
    mark_paused(&pool, &stream, 30).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let empty: HashSet<String> = HashSet::new();

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&empty), liveness(Duration::from_secs(600)))
        .await;

    assert!(report.ended_paused.is_empty() && !report.ended.contains(&stream.id), "{report:?}");
    assert_eq!(sweeper.tracked(), 0, "a marked stream keeps no in-memory clock");
    let row = db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap();
    assert_eq!(row.status, "active");

    db.update_stream_status(&StreamId(stream.id.clone()), StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// A marked stream whose source is live again is never ended, however old the mark.
#[tokio::test]
async fn a_paused_stream_whose_source_is_live_again_is_not_ended() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;

    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_room, stream) = seed_stream(&db, "paused-live").await;
    mark_paused(&pool, &stream, 3600).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let live: HashSet<String> = HashSet::from([switch_source_id(&stream.id)]);

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&live), liveness(Duration::from_secs(600)))
        .await;

    assert!(report.ended_paused.is_empty() && !report.ended.contains(&stream.id), "{report:?}");
    assert_eq!(sweeper.tracked(), 0);
    let row = db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap();
    assert_eq!(row.status, "active");

    db.update_stream_status(&StreamId(stream.id.clone()), StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// Shared setup for the pause pins: one stream marked paused `paused_secs` ago.
async fn paused_fixture(
    pool: &PgPool,
    tag: &str,
    paused_secs: i64,
) -> (PgDatabase, Stream, String) {
    let (_stub, base_url) = spawn_stub(StatePutMode::AlwaysOk).await;
    let db = PgDatabase::from_pool(pool.clone());
    let (_room, stream) = seed_stream(&db, tag).await;
    mark_paused(pool, &stream, paused_secs).await;
    (db, stream, base_url)
}

/// An unreadable switch list (`None`) changes nothing: a stream marked past the limit stays,
/// mark kept, no clock.
#[tokio::test]
async fn an_unreadable_switch_list_never_ends_a_paused_stream() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;
    let (db, stream, base_url) = paused_fixture(&pool, "paused-unknown", 601).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), None, liveness(Duration::from_secs(600)))
        .await;

    assert!(report.ended_paused.is_empty() && !report.ended.contains(&stream.id), "{report:?}");
    assert_eq!(sweeper.tracked(), 0);
    let row = db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap();
    assert_eq!(row.status, "active");
    assert!(row.paused_since.is_some(), "the mark is kept");

    db.update_stream_status(&StreamId(stream.id.clone()), StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// With the liveness rule off (no grace) a marked stream is not ended.
#[tokio::test]
async fn a_paused_stream_is_not_ended_while_the_liveness_rule_is_off() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;
    let (db, stream, base_url) = paused_fixture(&pool, "paused-grace-off", 7200).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let empty: HashSet<String> = HashSet::new();
    let policy = SweepPolicy { grace: None, max_broadcast: Some(Duration::from_secs(10 * 3600)) };

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&empty), policy)
        .await;

    assert!(report.ended_paused.is_empty() && !report.ended.contains(&stream.id), "{report:?}");
    let row = db.get_stream(&StreamId(stream.id.clone())).await.unwrap().unwrap();
    assert_eq!(row.status, "active");

    db.update_stream_status(&StreamId(stream.id.clone()), StreamStatus::Ended)
        .await
        .expect("cleanup");
}

/// A marked stream past the duration cap is ended by the cap (over_max_duration), not as paused.
#[tokio::test]
async fn a_paused_stream_past_the_duration_cap_is_reported_as_over_max() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    ensure_migrations(&pool).await;
    let _guard = lifecycle_lock().lock().await;
    quiesce_active_streams(&pool).await;
    let (db, stream, base_url) = paused_fixture(&pool, "paused-over-cap", 7200).await;
    backdate_start(&pool, &stream, 3 * 3600).await;

    let client = hs_client(&base_url);
    let matrix_cfg = test_matrix_config(&base_url);
    let metrics = Metrics::new();
    let ctx = MarkerContext { hs_client: &client, db: &db, matrix: &matrix_cfg, metrics: &metrics };
    let sfu = StubSfu::empty();
    let mut sweeper = StreamSweeper::new();
    let empty: HashSet<String> = HashSet::new();
    let policy = SweepPolicy {
        grace: Some(Duration::from_secs(600)),
        max_broadcast: Some(Duration::from_secs(2 * 3600)),
    };

    let report = sweeper
        .run_once(&end_ctx(ctx, &sfu, None, Some(&pool)), Some(&empty), policy)
        .await;

    assert!(report.over_max_duration.contains(&stream.id), "{report:?}");
    assert!(!report.ended_paused.contains(&stream.id), "{report:?}");
}
