//! Deleting a recording deletes its files, which are on the media server: at once when it can,
//! and later when it cannot (it is still making the MP4, it is down, it is an older build).
//! Through the real routes and a real Postgres (`just test-db`), with a stand-in mm-switch.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api_server::{ApiServer, user};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::delete;
use mm_api::recording_files;
use mm_api::switch_pool::SwitchPool;
use mm_core::switch_client::SwitchClient;
use mm_db::models::Recording;
use serde_json::json;

/// The recordings folder of a media server.
#[derive(Default)]
struct Disk {
    recordings: HashSet<String>,
    /// Answer every request with this instead of deleting.
    refuse: Option<StatusCode>,
    asked: usize,
}

type Shared = Arc<Mutex<Disk>>;

async fn delete_files(State(disk): State<Shared>, Path(id): Path<String>) -> Response {
    let mut disk = disk.lock().unwrap();
    disk.asked += 1;
    if let Some(status) = disk.refuse {
        return status.into_response();
    }
    let deleted = usize::from(disk.recordings.remove(&id));
    axum::Json(json!({ "id": id, "deleted": deleted })).into_response()
}

/// A pass takes up every request in the database, so tests that share one take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    s: ApiServer,
    disk: Shared,
    switch: Arc<SwitchClient>,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

async fn rig() -> Option<Rig> {
    let turn = TURN.lock().await;
    let disk = Shared::default();
    let app = axum::Router::new()
        .route("/api/recordings/{id}", delete(delete_files))
        .with_state(disk.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let switch = Arc::new(SwitchClient::new(&url));
    let pool = Arc::new(SwitchPool::new(switch.clone()));
    let s = api_server::start_custom(
        |config| config.recording.retention_days = 1,
        |state| state.switch_pool = Some(pool),
    )
    .await?;
    sqlx::query("DELETE FROM mm_recording_file_deletions").execute(&s.pool).await.unwrap();
    Some(Rig { s, disk, switch, _turn: turn })
}

macro_rules! rig_or_skip {
    () => {{
        let Some(rig) = rig().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    /// A finished recording with its files on the media server.
    async fn recording(&self) -> Recording {
        let (_, room) = self.s.room().await;
        let stream = self.s.stream(room, &user("host"), None).await;
        let recording = self.s.recording(&stream, None).await;
        self.disk.lock().unwrap().recordings.insert(recording.id.clone());
        recording
    }

    async fn host_deletes(&self, r: &Recording) {
        let path = format!("/recordings/{}", r.id);
        let (status, body) = self.s.call("DELETE", &path, Some(&r.host_user_id), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    fn on_disk(&self, r: &Recording) -> bool {
        self.disk.lock().unwrap().recordings.contains(&r.id)
    }

    fn refuse(&self, status: Option<StatusCode>) {
        self.disk.lock().unwrap().refuse = status;
    }

    async fn status(&self, r: &Recording) -> String {
        sqlx::query_scalar("SELECT status FROM mm_recordings WHERE id = $1")
            .bind(&r.id)
            .fetch_one(&self.s.pool)
            .await
            .unwrap()
    }

    /// How often deleting the files was tried without success; `None` = nothing left to do.
    async fn failed_tries(&self, r: &Recording) -> Option<i32> {
        sqlx::query_scalar("SELECT attempts FROM mm_recording_file_deletions WHERE recording_id = $1")
            .bind(&r.id)
            .fetch_optional(&self.s.pool)
            .await
            .unwrap()
    }

    /// The files go after the answer, so wait for `tries` to be what is recorded.
    async fn settled(&self, r: &Recording, tries: Option<i32>) {
        for _ in 0..100 {
            if self.failed_tries(r).await == tries {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("tries = {:?}, want {tries:?}", self.failed_tries(r).await);
    }

    async fn admin_post(&self, path: &str, body: serde_json::Value) {
        let resp = self.s.admin_post(path, body).await;
        assert_eq!(resp.0, StatusCode::OK, "{}", resp.1);
    }
}

#[tokio::test]
async fn deleting_a_recording_deletes_its_files() {
    let rig = rig_or_skip!();
    let (mine, other) = (rig.recording().await, rig.recording().await);
    rig.host_deletes(&mine).await;
    rig.settled(&mine, None).await;
    assert_eq!(rig.status(&mine).await, "deleted");
    assert!(!rig.on_disk(&mine));
    assert!(rig.on_disk(&other));
    assert_eq!(rig.status(&other).await, "ready");
}

#[tokio::test]
async fn files_that_cannot_be_deleted_yet_are_deleted_later() {
    let rig = rig_or_skip!();
    for refusal in [
        StatusCode::CONFLICT,              // the MP4 is still being made
        StatusCode::NOT_FOUND,             // a build without the route
        StatusCode::INTERNAL_SERVER_ERROR, // a file could not be deleted
    ] {
        let r = rig.recording().await;
        rig.refuse(Some(refusal));
        rig.host_deletes(&r).await;
        rig.settled(&r, Some(1)).await;
        // Gone for everyone all the same.
        assert_eq!(rig.status(&r).await, "deleted", "{refusal}");

        recording_files::delete_pending(&rig.s.pool, &rig.switch).await;
        assert_eq!(rig.failed_tries(&r).await, Some(2), "{refusal}");
        assert!(rig.on_disk(&r));

        rig.refuse(None);
        recording_files::delete_pending(&rig.s.pool, &rig.switch).await;
        assert_eq!(rig.failed_tries(&r).await, None, "{refusal}");
        assert!(!rig.on_disk(&r), "{refusal}");
    }
}

#[tokio::test]
async fn an_unreachable_media_server_is_asked_again_later() {
    let rig = rig_or_skip!();
    let (a, b) = (rig.recording().await, rig.recording().await);
    rig.refuse(Some(StatusCode::CONFLICT));
    rig.host_deletes(&a).await;
    rig.host_deletes(&b).await;
    rig.settled(&a, Some(1)).await;
    rig.settled(&b, Some(1)).await;

    // Nothing listens on the discard port. One failure is enough to end the pass.
    recording_files::delete_pending(&rig.s.pool, &SwitchClient::new("http://127.0.0.1:9")).await;
    let tries = [rig.failed_tries(&a).await, rig.failed_tries(&b).await];
    assert_eq!(tries.iter().flatten().sum::<i32>(), 3, "{tries:?}");

    rig.refuse(None);
    recording_files::delete_pending(&rig.s.pool, &rig.switch).await;
    assert!(!rig.on_disk(&a) && !rig.on_disk(&b));
}

/// Files of recordings deleted before this existed are the operator's to remove.
#[tokio::test]
async fn recordings_deleted_earlier_are_left_alone() {
    let rig = rig_or_skip!();
    let r = rig.recording().await;
    sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
        .bind(&r.id)
        .execute(&rig.s.pool)
        .await
        .unwrap();
    recording_files::delete_pending(&rig.s.pool, &rig.switch).await;
    assert!(rig.on_disk(&r));
    assert_eq!(rig.disk.lock().unwrap().asked, 0);
}

#[tokio::test]
async fn an_administrator_and_a_moderator_delete_the_files_too() {
    let rig = rig_or_skip!();
    let (a, m) = (rig.recording().await, rig.recording().await);
    let (status, body) = rig.s.admin_delete(&format!("/recordings/{}", a.id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let action = json!({
        "action_type": "delete_recording", "target_type": "recording",
        "target_id": m.id, "reason": "test",
    });
    rig.admin_post("/moderation/actions", action).await;
    for r in [&a, &m] {
        rig.settled(r, None).await;
        assert!(!rig.on_disk(r));
        assert_eq!(rig.status(r).await, "deleted");
    }
}

#[tokio::test]
async fn the_retention_cleanup_deletes_the_files_too() {
    let rig = rig_or_skip!();
    let (old, fresh) = (rig.recording().await, rig.recording().await);
    sqlx::query("UPDATE mm_recordings SET created_at = now() - interval '2 days' WHERE id = $1")
        .bind(&old.id)
        .execute(&rig.s.pool)
        .await
        .unwrap();
    rig.admin_post("/recordings/cleanup", json!({})).await;
    rig.settled(&old, None).await;
    assert!(!rig.on_disk(&old) && rig.on_disk(&fresh));
}

/// A transcription that is running when the recording is deleted must not publish its captions.
#[tokio::test]
async fn deleting_a_recording_ends_its_captions() {
    let rig = rig_or_skip!();
    let r = rig.recording().await;
    sqlx::query(
        "INSERT INTO mm_recording_captions (recording_id, lang, kind, status, storage_key)
         VALUES ($1, 'en', 'source', 'pending', '/data/recordings/x.en.vtt')",
    )
    .bind(&r.id)
    .execute(&rig.s.pool)
    .await
    .unwrap();
    rig.host_deletes(&r).await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM mm_recording_captions WHERE recording_id = $1")
            .bind(&r.id)
            .fetch_one(&rig.s.pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
}
