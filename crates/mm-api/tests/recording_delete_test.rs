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
use axum::routing::{delete, get};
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
    /// The connection breaks when these are to be deleted.
    broken: HashSet<String>,
    /// No answer at all.
    hangs: bool,
    asked: usize,
}

type Shared = Arc<Mutex<Disk>>;

async fn delete_files(State(disk): State<Shared>, Path(id): Path<String>) -> Response {
    if disk.lock().unwrap().hangs {
        disk.lock().unwrap().asked += 1;
        std::future::pending::<()>().await;
    }
    let mut disk = disk.lock().unwrap();
    disk.asked += 1;
    if disk.broken.contains(&id) {
        drop(disk);
        // Ends the connection without an answer.
        std::panic::resume_unwind(Box::new("broken"));
    }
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
        .route("/health", get(|| async { "{}" }))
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

    async fn admin_post(&self, path: &str, body: serde_json::Value) -> serde_json::Value {
        let resp = self.s.admin_post(path, body).await;
        assert_eq!(resp.0, StatusCode::OK, "{}", resp.1);
        resp.1
    }

    /// Time passes for the requests that were tried.
    async fn later(&self, minutes: i32) {
        sqlx::query(
            "UPDATE mm_recording_file_deletions SET last_attempt_at = last_attempt_at - make_interval(mins => $1)",
        )
        .bind(minutes)
        .execute(&self.s.pool)
        .await
        .unwrap();
    }

    async fn pass(&self) {
        recording_files::delete_pending(&self.s.pool, &self.switch).await;
    }

    async fn sql(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(&self.s.pool).await.unwrap();
    }

    fn asked(&self) -> usize {
        std::mem::take(&mut self.disk.lock().unwrap().asked)
    }
}

const DAY: i32 = 24 * 60;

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

        rig.later(DAY).await;
        rig.pass().await;
        assert_eq!(rig.failed_tries(&r).await, Some(2), "{refusal}");
        assert!(rig.on_disk(&r));

        rig.refuse(None);
        rig.later(DAY).await;
        rig.pass().await;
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
    rig.later(DAY).await;
    recording_files::delete_pending(&rig.s.pool, &SwitchClient::new("http://127.0.0.1:9")).await;
    let tries = [rig.failed_tries(&a).await, rig.failed_tries(&b).await];
    assert_eq!(tries.iter().flatten().sum::<i32>(), 3, "{tries:?}");

    rig.refuse(None);
    rig.later(DAY).await;
    rig.pass().await;
    assert!(!rig.on_disk(&a) && !rig.on_disk(&b));
}

/// Files that cannot be deleted today are not asked for every minute, and never given up.
#[tokio::test]
async fn the_waits_between_the_tries_grow_up_to_a_few_hours() {
    let rig = rig_or_skip!();
    let r = rig.recording().await;
    rig.refuse(Some(StatusCode::CONFLICT));
    rig.host_deletes(&r).await;
    rig.settled(&r, Some(1)).await;
    for (tries, minutes) in [(1, 5), (2, 10), (3, 20), (4, 40), (7, 320), (8, 360), (9, 360), (5000, 360)] {
        rig.sql(&format!(
            "UPDATE mm_recording_file_deletions SET attempts = {tries}, last_attempt_at = now()"
        ))
        .await;
        rig.asked();
        rig.later(minutes - 1).await;
        rig.pass().await;
        assert_eq!(rig.asked(), 0, "after {tries} tries and {} minutes", minutes - 1);
        rig.later(2).await;
        rig.pass().await;
        assert_eq!(rig.asked(), 1, "after {tries} tries and {} minutes", minutes + 1);
        assert_eq!(rig.failed_tries(&r).await, Some(tries + 1));
    }
}

/// One pass does a limited number, and those that failed before come last.
#[tokio::test]
async fn many_requests_that_fail_do_not_hold_up_a_new_one() {
    let rig = rig_or_skip!();
    let r = rig.recording().await;
    rig.sql(&format!(
        "INSERT INTO mm_recording_file_deletions (recording_id, requested_at, attempts, last_attempt_at)
         SELECT 'stuck_rec' || n, now() - interval '9 days', 9, now() - interval '1 day'
           FROM generate_series(1, 1000) n;
         UPDATE mm_recordings SET status = 'deleted' WHERE id = '{0}';
         INSERT INTO mm_recording_file_deletions (recording_id) VALUES ('{0}')",
        r.id
    ))
    .await;
    rig.pass().await;
    assert!(!rig.on_disk(&r));
    let asked = rig.asked();
    assert!((2..500).contains(&asked), "{asked} in one pass");
}

#[tokio::test]
async fn a_recording_without_an_answer_does_not_hold_up_the_others() {
    let rig = rig_or_skip!();
    let (a, b, c) = (rig.recording().await, rig.recording().await, rig.recording().await);
    for (n, r) in [&a, &b, &c].into_iter().enumerate() {
        rig.sql(&format!(
            "UPDATE mm_recordings SET status = 'deleted' WHERE id = '{0}';
             INSERT INTO mm_recording_file_deletions (recording_id, requested_at)
             VALUES ('{0}', now() - interval '{1} minutes')",
            r.id,
            10 - n
        ))
        .await;
    }
    rig.disk.lock().unwrap().broken.insert(a.id.clone());
    rig.pass().await;
    assert!(!rig.on_disk(&b) && !rig.on_disk(&c));
    assert_eq!((rig.failed_tries(&a).await, rig.on_disk(&a)), (Some(1), true));
}

/// The loop does not hold up the end of mm-core, whatever it is waiting for.
#[tokio::test]
async fn the_loop_ends_with_the_server() {
    let rig = rig_or_skip!();
    rig.sql("INSERT INTO mm_recording_file_deletions (recording_id) VALUES ('hanging_rec1')").await;
    rig.disk.lock().unwrap().hangs = true;
    let cancel = tokio_util::sync::CancellationToken::new();
    let running =
        tokio::spawn(recording_files::run(rig.s.pool.clone(), rig.switch.clone(), cancel.clone()));
    while rig.asked() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!running.is_finished());
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), running).await.expect("it ends").unwrap();
}

/// Only files of recordings that are deleted, whatever the list says.
#[tokio::test]
async fn the_files_of_a_recording_that_is_there_stay() {
    let rig = rig_or_skip!();
    let r = rig.recording().await;
    rig.sql(&format!("INSERT INTO mm_recording_file_deletions (recording_id) VALUES ('{}')", r.id)).await;
    rig.pass().await;
    assert_eq!((rig.asked(), rig.on_disk(&r)), (0, true));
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

/// However many there are, the answer says how many recordings are gone now.
#[tokio::test]
async fn the_retention_cleanup_deletes_many_at_once() {
    let rig = rig_or_skip!();
    rig.admin_post("/recordings/cleanup", json!({})).await; // what other tests left
    let (one, running) = (rig.recording().await, rig.recording().await);
    rig.sql(&format!(
        "UPDATE mm_recordings SET created_at = now() - interval '9 days', status = 'recording'
          WHERE id = '{1}';
         INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                    storage_key, created_at)
         SELECT '{0}_' || n, '{0}', 1, '@h:x', 'ready', 'video', 'x', now() - interval '2 days'
           FROM generate_series(1, 2300) n;
         INSERT INTO mm_recording_captions (recording_id, lang, kind, status)
         VALUES ('{0}_7', 'en', 'source', 'pending');
         INSERT INTO mm_public_catalogue (origin_server, kind, resource_id, title)
         SELECT '{2}', 'vod', '{0}_' || n, 'x' FROM generate_series(1, 3) n",
        one.id,
        running.id,
        rig.s.state.config().matrix.server_name
    ))
    .await;
    let started = std::time::Instant::now();
    let answer = rig.admin_post("/recordings/cleanup", json!({})).await;
    assert_eq!(answer, json!({ "deleted": 2300, "retention_days": 1 }));
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(rig.status(&one).await, "ready");
    assert_eq!(rig.status(&running).await, "recording", "its stream goes on");
    let (left, captions, listed, exported): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM mm_recordings WHERE stream_id = $1 AND status <> 'deleted'),
                (SELECT count(*) FROM mm_recording_captions
                  WHERE recording_id = $1 || '_7' AND status = 'pending'),
                (SELECT count(*) FROM mm_public_catalogue WHERE resource_id LIKE $1 || '%'),
                (SELECT count(*) FROM mm_catalogue_tombstones WHERE resource_id LIKE $1 || '%')",
    )
    .bind(&one.id)
    .fetch_one(&rig.s.pool)
    .await
    .unwrap();
    assert_eq!((left, captions, listed, exported), (0, 0, 0, 3));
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
