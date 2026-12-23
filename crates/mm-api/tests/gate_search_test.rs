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
