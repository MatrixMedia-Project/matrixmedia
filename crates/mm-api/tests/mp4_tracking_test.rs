//! Following the MP4 of a recording: it is asked for again when a restart of mm-switch cut it
//! off, a long conversion is waited for, and following ends when nothing can come any more.
//! Against a real Postgres (`just test-db`), with a stand-in mm-switch that plays a script.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use mm_api::mp4_tracker::{Pace, resume_pending, track_mp4_transcode};
use mm_core::switch_client::SwitchClient;
use mm_db::test_support::require_or_try_pool;
use serde_json::json;
use sqlx::PgPool;

/// What mm-switch answers, in order; the last answer is repeated.
#[derive(Default)]
struct Script {
    status: VecDeque<&'static str>,
    convert: VecDeque<(u16, &'static str)>,
    /// The recordings that were asked about, and those whose MP4 was asked for.
    polled: Vec<String>,
    converted: Vec<String>,
}

type Shared = Arc<Mutex<Script>>;

fn next<T: Copy>(answers: &mut VecDeque<T>) -> T {
    if answers.len() > 1 { answers.pop_front().unwrap() } else { answers[0] }
}

async fn status(State(script): State<Shared>, Path(id): Path<String>) -> Response {
    let mut script = script.lock().unwrap();
    script.polled.push(id.clone());
    match next(&mut script.status) {
        "no answer" => StatusCode::BAD_GATEWAY.into_response(),
        done @ ("ready" | "failed") => {
            axum::Json(json!({ "id": id, "status": done, "size_bytes": 42, "duration_ms": 7 })).into_response()
        }
        other => axum::Json(json!({ "id": id, "status": other })).into_response(),
    }
}

async fn convert(State(script): State<Shared>, Path(id): Path<String>) -> Response {
    let mut script = script.lock().unwrap();
    script.converted.push(id);
    let (status, body) = next(&mut script.convert);
    (StatusCode::from_u16(status).unwrap(), body).into_response()
}

async fn switch(status_answers: &[&'static str], convert_answers: &[(u16, &'static str)]) -> (Shared, Arc<SwitchClient>) {
    let script = Arc::new(Mutex::new(Script {
        status: status_answers.iter().copied().collect(),
        convert: convert_answers.iter().copied().collect(),
        ..Script::default()
    }));
    let app = axum::Router::new()
        .route("/api/recordings/{id}/mp4", axum::routing::get(status).post(convert))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (script, Arc::new(SwitchClient::new(&url)))
}

/// Starting up takes up every pending recording in the database, so tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn db() -> Option<(PgPool, tokio::sync::MutexGuard<'static, ()>)> {
    let turn = TURN.lock().await;
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    sqlx::query("UPDATE mm_recordings SET mp4_status = 'none' WHERE mp4_status = 'pending'")
        .execute(&pool)
        .await
        .unwrap();
    Some((pool, turn))
}

macro_rules! db_or_skip {
    () => {{
        let Some(db) = db().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        db
    }};
}

async fn recording(pool: &PgPool, status: &str) -> String {
    let id = format!("{}_rec1", uuid::Uuid::new_v4());
    sqlx::query(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type,
                                    storage_key, mp4_status)
         VALUES ($1, $1, 1, '@h:x', $2, 'video', '/data/recordings/' || $1 || '.webm', 'pending')",
    )
    .bind(&id)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// `mp4_status`, size and duration.
async fn row(pool: &PgPool, id: &str) -> (String, Option<i64>, Option<i64>) {
    sqlx::query_as("SELECT mp4_status, size_bytes, duration_ms FROM mm_recordings WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn pace() -> Pace {
    Pace {
        every: Duration::from_millis(1),
        slow: Duration::from_millis(1),
        misses: 12,
        requests: 3,
        give_up_after: Duration::from_secs(60),
        apart: Duration::from_millis(1),
        ..Pace::default()
    }
}

async fn track(pool: &PgPool, switch: &Arc<SwitchClient>, id: &str, pace: Pace) {
    let tracking = track_mp4_transcode(pool.clone(), switch.clone(), id.to_owned(), pace);
    tokio::time::timeout(Duration::from_secs(20), tracking).await.expect("following ends");
}

const DONE: (Option<i64>, Option<i64>) = (Some(42), Some(7));

#[tokio::test]
async fn an_mp4_that_a_restart_cut_off_is_asked_for_again() {
    let (pool, _turn) = db_or_skip!();
    // Accepted, and there already.
    for answer in [(202, r#"{"status":"pending"}"#), (200, r#"{"status":"ready"}"#)] {
        let (script, switch) = switch(&["pending", "unknown", "pending", "pending", "ready"], &[answer]).await;
        let id = recording(&pool, "ready").await;
        track(&pool, &switch, &id, pace()).await;
        assert_eq!(row(&pool, &id).await, ("ready".into(), DONE.0, DONE.1));
        assert_eq!(script.lock().unwrap().converted, [id], "once: it is being worked on");
    }
}

#[tokio::test]
async fn it_is_asked_for_a_few_times_while_mm_switch_cannot() {
    let (pool, _turn) = db_or_skip!();
    let (script, switch) = switch(
        &["unknown", "unknown", "unknown", "pending", "ready"],
        &[(409, r#"{"error":"recording_in_use"}"#), (500, ""), (202, "")],
    )
    .await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await.0, "ready");
    assert_eq!(script.lock().unwrap().converted.len(), 3);

    let (script, switch) = self::switch(&["unknown"], &[(409, r#"{"error":"recording_in_use"}"#)]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await.0, "failed");
    let script = script.lock().unwrap();
    assert_eq!((script.converted.len(), script.polled.len()), (3, 12));
}

#[tokio::test]
async fn a_recording_without_a_file_fails_at_once() {
    let (pool, _turn) = db_or_skip!();
    let (script, switch) = switch(&["unknown"], &[(404, "{\"error\":\"no_recording\"}\n")]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await.0, "failed");
    assert_eq!(script.lock().unwrap().polled.len(), 1);
}

/// An mm-switch that cannot be asked: its answers are followed as before.
#[tokio::test]
async fn an_older_mm_switch_is_asked_once() {
    let (pool, _turn) = db_or_skip!();
    for answer in [(405, "Method Not Allowed\n"), (404, "404 page not found\n")] {
        let (script, switch) = switch(&["unknown", "unknown", "unknown", "ready"], &[answer]).await;
        let id = recording(&pool, "ready").await;
        track(&pool, &switch, &id, pace()).await;
        assert_eq!(row(&pool, &id).await.0, "ready");
        assert_eq!(script.lock().unwrap().converted.len(), 1);
    }
}

/// A broadcast of many hours is converted for many hours, and others are before it.
#[tokio::test]
async fn a_long_conversion_is_waited_for() {
    let (pool, _turn) = db_or_skip!();
    let mut answers = vec!["pending"; 40];
    // Missing answers in between do not add up.
    for n in [5, 10, 15, 20, 25, 30, 35] {
        answers[n] = "no answer";
        answers[n + 1] = "no answer";
    }
    answers.push("ready");
    let (script, switch) = switch(&answers, &[(500, "")]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await, ("ready".into(), DONE.0, DONE.1));
    assert!(script.lock().unwrap().converted.is_empty());
}

#[tokio::test]
async fn following_ends_without_answers_and_after_a_very_long_time() {
    let (pool, _turn) = db_or_skip!();
    let (script, switch) = switch(&["no answer"], &[(500, "")]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await.0, "failed");
    assert_eq!(script.lock().unwrap().polled.len(), 12);

    let (_, switch) = self::switch(&["pending"], &[(500, "")]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, Pace { give_up_after: Duration::from_millis(100), ..pace() }).await;
    assert_eq!(row(&pool, &id).await.0, "failed");
}

#[tokio::test]
async fn a_failed_conversion_still_tells_size_and_duration() {
    let (pool, _turn) = db_or_skip!();
    let (_, switch) = switch(&["pending", "failed"], &[(500, "")]).await;
    let id = recording(&pool, "ready").await;
    track(&pool, &switch, &id, pace()).await;
    assert_eq!(row(&pool, &id).await, ("failed".into(), DONE.0, DONE.1));
}

#[tokio::test]
async fn a_recording_that_is_deleted_is_not_followed_any_longer() {
    let (pool, _turn) = db_or_skip!();
    let (script, switch) = switch(&["pending"], &[(500, "")]).await;
    let id = recording(&pool, "ready").await;
    let patient = Pace { misses: u32::MAX, ..pace() };
    let tracking = tokio::spawn(track_mp4_transcode(pool.clone(), switch, id.clone(), patient));
    while script.lock().unwrap().polled.is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!tracking.is_finished());
    sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), tracking).await.expect("following ends").unwrap();
}

/// After a restart of mm-core, everything that was pending is followed again: one after the
/// other, since mm-switch is often starting as well.
#[tokio::test]
async fn a_start_takes_up_pending_recordings_one_after_the_other() {
    let (pool, _turn) = db_or_skip!();
    for _ in 0..30 {
        recording(&pool, "ready").await;
    }
    let deleted = recording(&pool, "deleted").await;
    let (script, switch) = switch(&["pending"], &[(500, "")]).await;
    let slow = Pace {
        apart: Duration::from_millis(40),
        give_up_after: Duration::from_millis(300),
        ..pace()
    };
    let followed = |script: &Shared| {
        let mut ids = script.lock().unwrap().polled.clone();
        ids.sort();
        ids.dedup();
        ids
    };
    let start = tokio::spawn(resume_pending(pool.clone(), switch, slow));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let soon = followed(&script).len();
    assert!(soon <= 6, "{soon} at once");
    start.await.unwrap();
    // Each is asked about at least once, however long the database takes for it.
    let asked = async {
        while followed(&script).len() < 30 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), asked).await.expect("all are followed");
    let all = followed(&script);
    assert_eq!(all.len(), 30);
    assert!(!all.contains(&deleted));
    // Their trackers end before the next test has its turn.
    tokio::time::sleep(Duration::from_millis(400)).await;
}
