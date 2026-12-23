//! A recording is stored with the strictest tier that applies when it starts, so that it is
//! never freer than its stream or its creator's defaults, and a gate changed later reaches it.
//! Through the real routes and a real Postgres (`just test-db`), with a stand-in mm-switch
//! and SFU.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::SwitchClient;
use mm_db::Database;
use mm_db::models::Stream;
use mm_db::test_support::require_or_try_pool;
use mm_sfu::{
    CreateRoomRequest, EgressInfo, EgressStatus, LocalRecordingRequest, ParticipantInfo,
    ParticipantPermissions, RoomStats, SfuAdapter, SfuError, SfuRoom, SfuToken,
};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool};

/// Counts the recordings started on either media server, and the milliseconds a start takes.
#[derive(Clone, Default)]
struct Starts(Arc<AtomicUsize>, Arc<AtomicU64>);

impl Starts {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    async fn start(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.1.load(Ordering::SeqCst))).await;
    }
}

/// An SFU that only starts recordings.
struct RecordingSfu(Starts);

#[async_trait::async_trait]
impl SfuAdapter for RecordingSfu {
    fn name(&self) -> &str {
        "recording-stub"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom { sfu_room_id: req.name.clone(), name: req.name, num_participants: 0 })
    }
    async fn delete_room(&self, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _: &SfuRoom,
        _: &ParticipantInfo,
        _: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken { token: "t".into(), url: "ws://stub".into() })
    }
    async fn remove_participant(&self, _: &str, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(vec![])
    }
    async fn room_stats(&self, id: &str) -> Result<RoomStats, SfuError> {
        Ok(RoomStats {
            sfu_room_id: id.to_string(),
            num_participants: 0,
            num_publishers: 0,
            num_subscribers: 0,
        })
    }
    async fn start_local_recording(
        &self,
        req: LocalRecordingRequest,
    ) -> Result<EgressInfo, SfuError> {
        self.0.start().await;
        Ok(EgressInfo {
            egress_id: format!("EG_{}", uuid::Uuid::new_v4().simple()),
            status: EgressStatus::Active,
            room_name: req.room_name,
            started_at: None,
            output_url: None,
        })
    }
}

/// Which media server carries the stream.
#[derive(Clone, Copy, Debug)]
enum Path {
    Switch,
    LiveKit,
}

async fn server(path: Path, pool: Option<PgPool>) -> Option<(ApiServer, Starts)> {
    let starts = Starts::default();
    let switch = match path {
        Path::Switch => {
            let started = starts.clone();
            let record = move || async move {
                started.start().await;
                StatusCode::OK
            };
            let app = axum::Router::new()
                .route("/api/sources/{id}/record", axum::routing::post(record));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Some(Arc::new(SwitchPool::new(Arc::new(SwitchClient::new(&url)))))
        }
        Path::LiveKit => None,
    };
    let sfu = RecordingSfu(starts.clone());
    let server = api_server::start_custom(
        |_| {},
        |state| {
            state.sfu = Box::new(sfu);
            state.switch_pool = switch;
            if let Some(pool) = pool {
                state.db_pool = pool;
            }
        },
    )
    .await?;
    Some((server, starts))
}

macro_rules! server_or_skip {
    ($path:expr) => {{
        let Some(server) = server($path, None).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

async fn defaults(s: &ApiServer, creator: &str, recording: i32) {
    sqlx::query(
        "INSERT INTO mm_creator_defaults (creator_user_id, default_recording_min_tier)
         VALUES ($1, $2)",
    )
    .bind(creator)
    .bind(recording)
    .execute(&s.pool)
    .await
    .expect("creator defaults");
}

async fn gate(s: &ApiServer, kind: &str, id: &str, creator: &str, level: i32) -> uuid::Uuid {
    s.db.create_content_gate(kind, id, creator, level, 120).await.expect("gate").id
}

/// A gate as an older server left it, without any effect on recordings.
async fn bare_gate(pool: impl sqlx::PgExecutor<'_>, kind: &str, id: &str, creator: &str, level: i32) -> uuid::Uuid {
    sqlx::query_scalar(
        "INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(kind)
    .bind(id)
    .bind(creator)
    .bind(level)
    .fetch_one(pool)
    .await
    .expect("gate row")
}

async fn record(s: &ApiServer, stream: &Stream) -> (StatusCode, Value) {
    let path = format!("/streams/{}/record", stream.id);
    s.call("POST", &path, Some(&stream.host_user_id), None).await
}

/// Starts a recording of `stream`; returns its id.
async fn started(s: &ApiServer, stream: &Stream) -> String {
    let (status, body) = record(s, stream).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["recording_id"].as_str().expect("recording id").to_owned()
}

async fn tier(s: &ApiServer, recording: &str) -> Option<i32> {
    s.db.get_recording(recording).await.unwrap().expect("recording").min_tier_level
}

async fn set_status(s: &ApiServer, recording: &str, status: &str) {
    sqlx::query("UPDATE mm_recordings SET status = $2 WHERE id = $1")
        .bind(recording)
        .bind(status)
        .execute(&s.pool)
        .await
        .expect("status");
}

#[tokio::test]
async fn a_recording_gets_the_strictest_tier_that_applies() {
    for path in [Path::Switch, Path::LiveKit] {
        let (s, starts) = server_or_skip!(path);
        // The stream's own tier, its gate, the creator's default for recordings.
        for (column, gated, default, expected) in [
            (None, None, None, None),
            (None, None, Some(0), None),
            (Some(0), None, None, None),
            (None, None, Some(2), Some(2)),
            (None, Some(3), None, Some(3)),
            (Some(1), None, None, Some(1)),
            (Some(1), Some(3), Some(2), Some(3)),
            (Some(4), Some(3), Some(2), Some(4)),
            (Some(1), Some(2), Some(5), Some(5)),
        ] {
            let host = user("host");
            let (_, room) = s.room().await;
            let stream = s.stream(room, &host, column).await;
            if let Some(level) = gated {
                gate(&s, "stream", &stream.id, &host, level).await;
            }
            if let Some(level) = default {
                defaults(&s, &host, level).await;
            }
            let recording = started(&s, &stream).await;
            assert_eq!(
                tier(&s, &recording).await,
                expected,
                "{path:?}: stream {column:?}, gate {gated:?}, default {default:?}"
            );
        }
        assert_eq!(starts.count(), 9, "{path:?}");
    }
}

#[tokio::test]
async fn a_gate_that_is_not_the_hosts_does_not_count() {
    let (s, _) = server_or_skip!(Path::Switch);
    let host = user("host");
    let (_, room) = s.room().await;
    let stream = s.stream(room, &host, Some(1)).await;
    bare_gate(&s.pool, "stream", &stream.id, &user("stranger"), 5).await;
    let recording = started(&s, &stream).await;
    assert_eq!(tier(&s, &recording).await, Some(1));
}

/// An unknown tier is not "free": nothing is recorded, on either media server.
#[tokio::test]
async fn nothing_is_recorded_while_the_tier_cannot_be_read() {
    let Some(pool) = require_or_try_pool().await else {
        eprintln!("MM_DATABASE_URL not set, skipping");
        return;
    };
    for path in [Path::Switch, Path::LiveKit] {
        // A pool that finds another table in place of the creators' defaults, so reading
        // them fails while every other query works.
        let schema = format!("broken_{}", uuid::Uuid::new_v4().simple());
        sqlx::raw_sql(&format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {schema}.mm_creator_defaults (nothing INT)"
        ))
        .execute(&pool)
        .await
        .expect("schema");
        let options = pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", format!("{schema},public"))]);
        let broken = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .expect("broken pool");

        let (s, starts) = server(path, Some(broken.clone())).await.expect("server");
        let host = user("host");
        let (_, room) = s.room().await;
        let stream = s.stream(room, &host, None).await;
        let (status, body) = record(&s, &stream).await;
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_recordings WHERE stream_id = $1")
            .bind(&stream.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        broken.close().await;
        sqlx::raw_sql(&format!("DROP SCHEMA {schema} CASCADE")).execute(&pool).await.expect("drop");

        assert!(status.is_server_error(), "{path:?}: {status} {body}");
        assert_eq!((starts.count(), rows), (0, 0), "{path:?}");
    }
}

/// The host puts a gate on the stream while its recording starts. Whenever that comes, the
/// recording has the tier.
#[tokio::test]
async fn a_gate_that_comes_while_the_recording_starts_counts() {
    for path in [Path::Switch, Path::LiveKit] {
        let (s, starts) = server_or_skip!(path);
        let host = user("host");
        let (_, room) = s.room().await;

        // While the media server starts it.
        let stream = s.stream(room, &host, None).await;
        starts.1.store(300, Ordering::SeqCst);
        let (recording, ()) = tokio::join!(started(&s, &stream), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            gate(&s, "stream", &stream.id, &host, 2).await;
        });
        starts.1.store(0, Ordering::SeqCst);
        assert_eq!(tier(&s, &recording).await, Some(2), "{path:?}");

        // It is being saved while the row is written.
        let stream = s.stream(room, &host, None).await;
        let mut other = s.pool.connect_options().connect().await.expect("connection");
        let gate = format!(
            "BEGIN; INSERT INTO mm_content_gates (content_type, content_id, creator_user_id, min_tier_level)
                    VALUES ('stream', '{}', '{host}', 3)",
            stream.id
        );
        sqlx::raw_sql(&gate).execute(&mut other).await.expect("gate");
        let (recording, ()) = tokio::join!(started(&s, &stream), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            sqlx::raw_sql("COMMIT").execute(&mut other).await.expect("commit");
        });
        assert_eq!(tier(&s, &recording).await, Some(3), "{path:?}");
    }
}

/// The other way round: the row is being written while the gate is saved.
#[tokio::test]
async fn a_gate_that_comes_while_the_row_is_written_counts() {
    let (s, _) = server_or_skip!(Path::Switch);
    let host = user("host");
    let (_, room) = s.room().await;
    let stream = s.stream(room, &host, None).await;
    // The new row waits for whoever has the row of the stream.
    let mut other = s.pool.connect_options().connect().await.expect("connection");
    let lock = format!("BEGIN; SELECT 1 FROM mm_streams WHERE id = '{}' FOR UPDATE", stream.id);
    sqlx::raw_sql(&lock).execute(&mut other).await.expect("lock");
    let (recording, (), ()) = tokio::join!(
        started(&s, &stream),
        async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            gate(&s, "stream", &stream.id, &host, 2).await;
        },
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            sqlx::raw_sql("ROLLBACK").execute(&mut other).await.expect("rollback");
        }
    );
    assert_eq!(tier(&s, &recording).await, Some(2));
}

/// While a stream is being recorded, a gate on the stream covers the recording too. After the
/// end, the recording has a gate of its own.
#[tokio::test]
async fn a_gate_added_to_the_stream_raises_a_running_recording_only() {
    let (s, _) = server_or_skip!(Path::Switch);
    for (status, before, expected) in [
        ("recording", None, Some(3)),
        ("paused", None, Some(3)),
        ("recording", Some(5), Some(5)),
        ("ready", None, None),
        ("ready", Some(1), Some(1)),
    ] {
        let host = user("host");
        let (_, room) = s.room().await;
        let stream = s.stream(room, &host, before).await;
        let recording = started(&s, &stream).await;
        set_status(&s, &recording, status).await;
        let body = json!({ "content_type": "stream", "content_id": stream.id, "min_tier_level": 3 });
        let (answer, body) = s.call("POST", "/gates", Some(&host), Some(body)).await;
        assert_eq!(answer, StatusCode::OK, "{body}");
        assert_eq!(tier(&s, &recording).await, expected, "{status}, before {before:?}");
    }
}

#[tokio::test]
async fn a_gate_on_a_recording_is_what_viewers_are_checked_against() {
    let (s, _) = server_or_skip!(Path::Switch);
    let host = user("host");
    let member = user("member");
    let (room, room_row) = s.room().await;
    s.joins(&member, &[&room]);
    let stream = s.stream(room_row, &host, None).await;
    let recording = s.recording(&stream, None).await.id;
    let link = async || {
        let (_, list) = s.call("GET", &format!("/rooms/{room}/recordings"), Some(&member), None).await;
        list["recordings"][0]["playback_url"].is_string()
    };
    assert!(link().await, "a free recording has a link");

    for level in [4, 2] {
        let body = json!({ "content_type": "recording", "content_id": recording, "min_tier_level": level });
        assert_eq!(s.call("POST", "/gates", Some(&host), Some(body)).await.0, StatusCode::OK);
        assert_eq!(tier(&s, &recording).await, Some(level));
        assert!(!link().await, "tier {level}");
    }

    let path = format!("/gates/recording/{recording}");
    assert_eq!(s.call("DELETE", &path, Some(&host), None).await.0, StatusCode::OK);
    assert_eq!(tier(&s, &recording).await, None);
    assert!(link().await, "the host opened it again");
}

/// Removing the gate of a stream does not open what was recorded behind it.
#[tokio::test]
async fn a_gate_removed_from_the_stream_leaves_its_recordings_alone() {
    let (s, _) = server_or_skip!(Path::Switch);
    let host = user("host");
    let (_, room) = s.room().await;
    let stream = s.stream(room, &host, None).await;
    gate(&s, "stream", &stream.id, &host, 2).await;
    let recording = started(&s, &stream).await;
    let path = format!("/gates/stream/{}", stream.id);
    assert_eq!(s.call("DELETE", &path, Some(&host), None).await.0, StatusCode::OK);
    assert_eq!(tier(&s, &recording).await, Some(2));
}

/// An operator who removes the host's gate opens the recording. Removing a row that somebody
/// else left must not: the tier on the recording is then the host's own.
#[tokio::test]
async fn an_operator_opens_a_recording_only_by_removing_the_hosts_gate() {
    let (s, _) = server_or_skip!(Path::Switch);
    for (whose, expected) in [("host", None), ("stranger", Some(2))] {
        let host = user("host");
        let (_, room) = s.room().await;
        let stream = s.stream(room, &host, None).await;
        let recording = s.recording(&stream, Some(2)).await.id;
        let creator = if whose == "host" { host.clone() } else { user("stranger") };
        let id = bare_gate(&s.pool, "recording", &recording, &creator, 1).await;
        let path = format!("/content-gates/{id}");
        assert_eq!(s.admin_delete(&path).await.0, StatusCode::OK);
        assert_eq!(s.admin_delete(&path).await.0, StatusCode::NOT_FOUND);
        assert_eq!(tier(&s, &recording).await, expected, "{whose}");
    }
}

/// From the creator's default to the viewer's answer: a member sees the recording without a
/// link, a subscriber gets one.
#[tokio::test]
async fn a_recording_made_under_a_default_tier_is_for_subscribers() {
    let (s, _) = server_or_skip!(Path::Switch);
    let host = user("host");
    let (room, room_row) = s.room().await;
    defaults(&s, &host, 2).await;
    let stream = s.stream(room_row, &host, None).await;
    let recording = started(&s, &stream).await;
    set_status(&s, &recording, "ready").await;

    let member = user("member");
    let subscriber = user("subscriber");
    s.joins(&member, &[&room]);
    s.joins(&subscriber, &[&room]);
    s.subscribe(&subscriber, &host, &room, 2).await;
    for (who, entitled) in [(&member, false), (&subscriber, true)] {
        let (_, list) = s.call("GET", &format!("/rooms/{room}/recordings"), Some(who), None).await;
        let row = &list["recordings"][0];
        assert_eq!(row["id"], recording.as_str(), "{who}");
        assert_eq!(row["playback_url"].is_string(), entitled, "{who}");
        let (status, _) = s.call("GET", &format!("/recordings/{recording}"), Some(who), None).await;
        assert_eq!(status.is_success(), entitled, "{who}: {status}");
    }
}

/// The search entry of a recording shows the recording's own tier.
#[tokio::test]
async fn the_search_entry_shows_the_recordings_tier() {
    let (s, _) = server_or_skip!(Path::Switch);
    let origin = format!("tier-{}.example", uuid::Uuid::new_v4().simple());
    let host = user("host");
    let (room, room_row) = s.room().await;
    let stream = s.stream(room_row, &host, None).await;
    let recording = s.recording(&stream, Some(3)).await.id;
    let listed = mm_db::catalog_db::room_entry(&origin, &room, "a channel");
    mm_db::catalog_db::upsert_entry(&s.pool, &listed).await.expect("channel");
    let filter = mm_db::catalog_db::RowFilter::Recording(&recording);
    let rows = mm_db::catalog_db::eligible_recordings(&s.pool, &origin, filter).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].recording_min_tier_level, Some(3));
}

const MIGRATION: &str = include_str!("../../mm-db/migrations/V083__recording_tier_backfill.sql");

/// Runs inside a transaction that is rolled back, so other tests never see it.
#[tokio::test]
async fn the_migration_raises_tiers_and_never_lowers_one() {
    let (s, _) = server_or_skip!(Path::Switch);
    let mut cases = Vec::new();
    // status, tier on the recording, on the stream, the stream's gate, the recording's gate,
    // the creator's default and whether it was saved before the recording, expected tier
    for (status, own, stream_tier, stream_gate, own_gate, default, expected) in [
        ("ready", None, None, None, None, None, None),
        ("ready", Some(0), None, None, None, None, Some(0)),
        ("ready", None, Some(2), None, None, None, Some(2)),
        ("ready", None, None, Some(3), None, None, Some(3)),
        ("ready", Some(1), None, None, Some(4), None, Some(4)),
        ("ready", None, None, None, None, Some((2, true)), Some(2)),
        ("ready", None, None, None, None, Some((2, false)), None),
        ("ready", Some(5), Some(1), Some(2), Some(3), Some((4, true)), Some(5)),
        ("recording", None, None, Some(3), None, None, Some(3)),
        ("paused", None, None, Some(3), None, None, Some(3)),
        ("deleted", None, None, Some(3), None, None, None),
    ] {
        let host = user("host");
        let (_, room) = s.room().await;
        let stream = s.stream(room, &host, stream_tier).await;
        let recording = s.recording(&stream, own).await.id;
        set_status(&s, &recording, status).await;
        if let Some(level) = stream_gate {
            bare_gate(&s.pool, "stream", &stream.id, &host, level).await;
        }
        if let Some(level) = own_gate {
            bare_gate(&s.pool, "recording", &recording, &host, level).await;
        }
        if let Some((level, earlier)) = default {
            defaults(&s, &host, level).await;
            let hours = if earlier { -1 } else { 1 };
            sqlx::query(
                "UPDATE mm_creator_defaults SET updated_at = r.created_at + make_interval(hours => $2)
                 FROM mm_recordings r WHERE r.id = $1 AND creator_user_id = r.host_user_id",
            )
            .bind(&recording)
            .bind(hours)
            .execute(&s.pool)
            .await
            .expect("age of the default");
        }
        cases.push((recording, expected));
    }
    let host = user("host");
    let (_, room) = s.room().await;
    let stream = s.stream(room, &host, None).await;
    let recording = s.recording(&stream, None).await.id;
    bare_gate(&s.pool, "stream", &stream.id, &user("stranger"), 5).await;
    cases.push((recording, None));

    let mut tx = s.pool.begin().await.unwrap();
    for run in 1..=2 {
        sqlx::raw_sql(MIGRATION).execute(&mut *tx).await.expect("migration");
        for (i, (recording, expected)) in cases.iter().enumerate() {
            let tier: Option<i32> =
                sqlx::query_scalar("SELECT min_tier_level FROM mm_recordings WHERE id = $1")
                    .bind(recording)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            assert_eq!(tier, *expected, "case {i}, run {run}");
        }
    }
    tx.rollback().await.unwrap();
}
