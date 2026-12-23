//! Search shows the tier that a stream or a recording needs, also after its gate changes.
//! Through the real routes and a real Postgres (`just test-db`), with a stub homeserver.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::time::Duration;

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::catalogue;
use mm_db::Database;
use mm_db::models::{Recording, Stream};
use serde_json::json;
use sqlx::{Connection, PgConnection};

/// A host streaming in a listed channel.
struct Rig {
    s: ApiServer,
    channel: String,
    stream: Stream,
}

async fn rig(stream_tier: Option<i32>) -> Option<Rig> {
    let s = api_server::start().await?;
    let (channel, row) = s.room().await;
    let origin = s.state.config().matrix.server_name.clone();
    let listed = mm_db::catalog_db::room_entry(&origin, &channel, "a channel");
    mm_db::catalog_db::upsert_entry(&s.pool, &listed).await.expect("list the channel");
    let stream = s.stream(row, &user("host"), stream_tier).await;
    Some(Rig { s, channel, stream })
}

macro_rules! rig_or_skip {
    ($tier:expr) => {{
        let Some(rig) = rig($tier).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    async fn starts(&self) {
        catalogue::on_stream_started(&self.s.state, &self.stream, &self.channel).await;
    }

    /// A recording in search.
    async fn recording(&self, tier: Option<i32>) -> Recording {
        let r = self.s.recording(&self.stream, tier).await;
        let scope = catalogue::ReconcileScope::Recording(r.id.clone());
        catalogue::reconcile(&self.s.state, scope, false).await.expect("reconcile");
        r
    }

    /// The tier search has for a stream or recording; the outer `None` is "not in search".
    async fn shown(&self, kind: &str, id: &str) -> Option<Option<i32>> {
        sqlx::query_scalar(
            "SELECT min_tier_level FROM mm_public_catalogue WHERE kind = $1 AND resource_id = $2",
        )
        .bind(kind)
        .bind(id)
        .fetch_optional(&self.s.pool)
        .await
        .expect("search")
    }

    async fn gate(&self, kind: &str, id: &str, level: i32) {
        let body = json!({ "content_type": kind, "content_id": id, "min_tier_level": level });
        let (status, body) =
            self.s.call("POST", "/gates", Some(&self.stream.host_user_id), Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn remove_gate(&self, kind: &str, id: &str) {
        let path = format!("/gates/{kind}/{id}");
        let (status, body) = self.s.call("DELETE", &path, Some(&self.stream.host_user_id), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn admin_removes_gate(&self, id: &str) {
        let gate: String =
            sqlx::query_scalar("SELECT id::text FROM mm_content_gates WHERE content_id = $1")
                .bind(id)
                .fetch_one(&self.s.pool)
                .await
                .expect("a gate");
        let (status, body) = self.s.admin_delete(&format!("/content-gates/{gate}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn the_gate_of_a_live_stream_is_shown_in_search() {
    let rig = rig_or_skip!(Some(1));
    let id = rig.stream.id.clone();
    // What a creator's default tier leaves when the stream is created.
    rig.s.db.create_content_gate("stream", &id, &rig.stream.host_user_id, 2, 120).await.unwrap();
    rig.starts().await;
    assert_eq!(rig.shown("live", &id).await, Some(Some(2)), "at the start");

    rig.gate("stream", &id, 4).await;
    assert_eq!(rig.shown("live", &id).await, Some(Some(4)), "raised");
    let (status, body) = rig
        .s
        .call(
            "PATCH",
            &format!("/streams/{id}"),
            Some(&rig.stream.host_user_id),
            Some(json!({ "title": "another title" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rig.shown("live", &id).await, Some(Some(4)), "after an edit of the title");

    rig.remove_gate("stream", &id).await;
    assert_eq!(rig.shown("live", &id).await, Some(Some(1)), "the stream's own tier is left");
    rig.gate("stream", &id, 3).await;
    rig.admin_removes_gate(&id).await;
    assert_eq!(rig.shown("live", &id).await, Some(Some(1)), "removed by an administrator");
}

/// An unlisted stream stays out of search, whatever happens to its gate.
#[tokio::test]
async fn a_gate_brings_nothing_into_search() {
    let rig = rig_or_skip!(None);
    let recording = rig.s.recording(&rig.stream, None).await;
    rig.gate("stream", &rig.stream.id, 2).await;
    rig.gate("recording", &recording.id, 2).await;
    rig.remove_gate("stream", &rig.stream.id).await;
    assert_eq!(rig.shown("live", &rig.stream.id).await, None);
    assert_eq!(rig.shown("vod", &recording.id).await, None);
}

#[tokio::test]
async fn the_gate_of_a_recording_is_shown_in_search() {
    let rig = rig_or_skip!(None);
    let id = rig.recording(None).await.id;
    assert_eq!(rig.shown("vod", &id).await, Some(None));
    rig.gate("recording", &id, 2).await;
    assert_eq!(rig.shown("vod", &id).await, Some(Some(2)));
    rig.gate("recording", &id, 1).await;
    assert_eq!(rig.shown("vod", &id).await, Some(Some(1)), "lowered");
    rig.remove_gate("recording", &id).await;
    assert_eq!(rig.shown("vod", &id).await, Some(None));
    rig.gate("recording", &id, 3).await;
    rig.admin_removes_gate(&id).await;
    assert_eq!(rig.shown("vod", &id).await, Some(None), "removed by an administrator");
}

/// A gate on a running stream raises the recording that is being made, and that is the tier
/// search has for it after the end. A part that was finished before keeps its own.
#[tokio::test]
async fn a_gate_on_a_stream_reaches_its_open_recording() {
    let rig = rig_or_skip!(None);
    let finished = rig.recording(None).await;
    let open = format!("{}_rec2", rig.stream.id);
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key)
         SELECT $1, id, room_id, host_user_id, 'recording', 'video', 'x' FROM mm_streams WHERE id = $2",
    )
    .bind(&open)
    .bind(&rig.stream.id)
    .execute(&rig.s.pool)
    .await
    .unwrap();
    rig.gate("stream", &rig.stream.id, 2).await;
    assert_eq!(rig.shown("vod", &finished.id).await, Some(None));
    let path = format!("/streams/{}/end", rig.stream.id);
    let (status, body) = rig.s.call("POST", &path, Some(&rig.stream.host_user_id), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rig.shown("vod", &open).await, Some(Some(2)));
    assert_eq!(rig.shown("vod", &finished.id).await, Some(None));
}

/// The host puts a gate on a recording while the end of its stream still tells the channel.
#[tokio::test]
async fn a_gate_that_comes_during_the_end_is_shown_in_search() {
    let rig = rig_or_skip!(None);
    let id = rig.s.recording(&rig.stream, None).await.id;
    let release = rig.s.homeserver.hold("feed.recording.available");
    let path = format!("/streams/{}/end", rig.stream.id);
    let end = rig.s.call("POST", &path, Some(&rig.stream.host_user_id), None);
    let gate = async {
        for _ in 0..250 {
            if !rig.s.homeserver.recorded().iter().any(|r| r.path.contains("feed.recording.available")) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        rig.gate("recording", &id, 2).await;
        release.send(true).unwrap();
    };
    let ((status, body), ()) = tokio::join!(end, gate);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rig.shown("vod", &id).await, Some(Some(2)));
}

/// A connection of the test itself: the pool has none to spare while a writer waits.
async fn own_connection() -> PgConnection {
    let url = std::env::var("MM_DATABASE_URL").expect("the tests run with a database");
    PgConnection::connect(&url).await.expect("connect")
}

/// Wait until somebody waits for what `tx` has locked.
async fn somebody_waits_for(tx: &mut PgConnection) {
    for _ in 0..250 {
        let waits: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        if waits {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nobody waits");
}

/// The host saves a gate after the tier was read for the entry in search, and before the entry
/// is there.
#[tokio::test]
async fn a_gate_that_comes_while_the_entry_of_a_stream_is_written_is_shown() {
    for edit in [false, true] {
        let rig = rig_or_skip!(None);
        let id = rig.stream.id.clone();
        // An entry that never comes to be: the real one waits for it, and nobody else sees it.
        let mut own = own_connection().await;
        let mut tx = own.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO mm_public_catalogue (origin_server, kind, resource_id, status, provenance)
             VALUES ($1, 'live', $2, 'live', 'local')",
        )
        .bind(&rig.s.state.config().matrix.server_name)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .unwrap();
        let write = async {
            if edit {
                let title = json!({ "title": "another title" });
                let path = format!("/streams/{id}");
                let host = rig.stream.host_user_id.as_str();
                let (status, body) = rig.s.call("PATCH", &path, Some(host), Some(title)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            } else {
                rig.starts().await;
            }
        };
        let gate = async {
            somebody_waits_for(&mut tx).await;
            rig.gate("stream", &id, 3).await;
            tx.rollback().await.unwrap();
        };
        tokio::join!(write, gate);
        assert_eq!(rig.shown("live", &id).await, Some(Some(3)), "edit {edit}");
    }
}

/// A reconcile reads the tiers of all recordings and then writes one entry after the other.
#[tokio::test]
async fn a_gate_that_comes_during_a_reconcile_is_shown() {
    let rig = rig_or_skip!(None);
    let first = rig.recording(None).await.id;
    let second = format!("{}_rec2", rig.stream.id);
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key)
         SELECT $1, stream_id, room_id, host_user_id, 'ready', 'video', 'x' FROM mm_recordings WHERE id = $2",
    )
    .bind(&second)
    .bind(&first)
    .execute(&rig.s.pool)
    .await
    .unwrap();
    let scope = || catalogue::ReconcileScope::User(rig.stream.host_user_id.clone());
    catalogue::reconcile(&rig.s.state, scope(), false).await.expect("reconcile");
    // Whichever of the two is written first: the other one is gated while it waits.
    for (held, gated) in [(&first, &second), (&second, &first)] {
        assert_eq!(rig.shown("vod", gated).await, Some(None));
        let mut own = own_connection().await;
        let mut tx = own.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM mm_public_catalogue WHERE resource_id = $1 FOR UPDATE")
            .bind(held)
            .execute(&mut *tx)
            .await
            .unwrap();
        let gate = async {
            somebody_waits_for(&mut tx).await;
            rig.gate("recording", gated, 2).await;
            tx.rollback().await.unwrap();
        };
        let (report, ()) =
            tokio::join!(catalogue::reconcile(&rig.s.state, scope(), false), gate);
        report.expect("reconcile");
        assert_eq!(rig.shown("vod", gated).await, Some(Some(2)));
    }
}
