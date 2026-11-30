//! The pause watcher: `switch_source_states_within` against a stub mm-switch, and
//! `pause_watch_tick` against Postgres. Tests share one database and global metrics, so they
//! serialize on a file-level lock and assert on their own stream ids and on metric deltas.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

use mm_api::stream_pause::{SourceState, pause_watch_tick, switch_source_states_within};
use mm_core::metrics_global::{STREAM_PAUSES_TOTAL, STREAM_PAUSE_SECONDS, STREAMS_PAUSED};
use mm_core::switch_client::{SwitchClient, switch_source_id};
use mm_core::types::{PauseReason, RoomId, StreamId, UserId};
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::{Database, PgDatabase};

const SHORT: Duration = Duration::from_millis(300);

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let mut applied = MIGRATIONS.get_or_init(|| Mutex::new(false)).lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool).await.expect("migrations");
        *applied = true;
    }
}

async fn stub(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

async fn new_stream(db: &PgDatabase) -> StreamId {
    let room = db
        .get_or_create_room(&RoomId(format!("!pw-{}:s", Uuid::new_v4().simple())))
        .await
        .expect("room");
    let stream = db
        .create_stream(room.id, &UserId("@pw:s".into()), Some("PW"), "audio", None, None, "core")
        .await
        .expect("stream");
    StreamId(stream.id)
}

/// `active` listed live; otherwise a HELD source (`paused: true`, reason `publisher_gone`).
fn states(entries: &[(&StreamId, bool)]) -> HashMap<String, SourceState> {
    entries
        .iter()
        .map(|(id, active)| {
            let state = if *active {
                SourceState { active: true, paused: false, pause_reason: None }
            } else {
                held("publisher_gone")
            };
            (switch_source_id(&id.0), state)
        })
        .collect()
}

fn held(reason: &str) -> SourceState {
    SourceState { active: false, paused: true, pause_reason: Some(reason.to_string()) }
}

/// The `if_unreadable` text the reader is given.
const NO_READ: &str = "test round";

fn publisher_gone_total() -> u64 {
    STREAM_PAUSES_TOTAL.with_label_values(&["publisher_gone"]).get()
}

#[tokio::test]
async fn a_held_listed_source_marks_publisher_gone() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let before = publisher_gone_total();
    let now = Utc::now();

    let report = pause_watch_tick(&db, Some(&states(&[(&id, false)])), now).await;
    assert_eq!(report.marked, vec![id.0.clone()]);
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!(row.pause_reason.as_deref(), Some("publisher_gone"));
    assert_eq!(row.paused_since.unwrap().timestamp_micros(), now.timestamp_micros());
    assert_eq!(publisher_gone_total(), before + 1);

    // Still inactive next round: nothing new, no second count.
    let again = pause_watch_tick(&db, Some(&states(&[(&id, false)])), Utc::now()).await;
    assert!(again.marked.is_empty());
    assert_eq!(publisher_gone_total(), before + 1, "counted only when set now");
    let mine = db.list_paused_streams(1000).await.unwrap();
    assert_eq!(STREAMS_PAUSED.get(), mine.len() as i64);
}

#[tokio::test]
async fn a_host_mark_keeps_its_reason_while_the_source_is_inactive() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let since = Utc::now() - chrono::Duration::seconds(30);
    assert!(db.mark_stream_paused(&id, PauseReason::Host, since).await.unwrap());
    let before = publisher_gone_total();

    let report = pause_watch_tick(&db, Some(&states(&[(&id, false)])), Utc::now()).await;
    assert!(report.marked.is_empty() && report.cleared.is_empty());
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!(row.pause_reason.as_deref(), Some("host"));
    assert_eq!(row.paused_since.unwrap().timestamp_micros(), since.timestamp_micros());
    assert_eq!(publisher_gone_total(), before);
}

#[tokio::test]
async fn a_connecting_source_is_not_marked() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let before = publisher_gone_total();
    let host_before = STREAM_PAUSES_TOTAL.with_label_values(&["host"]).get();

    // Listed inactive and NOT held: a publisher still negotiating (or an older switch).
    let connecting = HashMap::from([(
        switch_source_id(&id.0),
        SourceState { active: false, paused: false, pause_reason: None },
    )]);
    let report = pause_watch_tick(&db, Some(&connecting), Utc::now()).await;
    assert!(report.marked.is_empty() && report.cleared.is_empty());
    assert!(db.get_stream(&id).await.unwrap().unwrap().paused_since.is_none());
    assert_eq!(publisher_gone_total(), before);
    assert_eq!(STREAM_PAUSES_TOTAL.with_label_values(&["host"]).get(), host_before);
}

#[tokio::test]
async fn a_source_held_for_the_host_marks_host() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let host_before = STREAM_PAUSES_TOTAL.with_label_values(&["host"]).get();
    let before = publisher_gone_total();

    let listed = HashMap::from([(switch_source_id(&id.0), held("host"))]);
    let report = pause_watch_tick(&db, Some(&listed), Utc::now()).await;
    assert_eq!(report.marked, vec![id.0.clone()]);
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!(row.pause_reason.as_deref(), Some("host"));
    assert_eq!(STREAM_PAUSES_TOTAL.with_label_values(&["host"]).get(), host_before + 1);
    assert_eq!(publisher_gone_total(), before);
}

#[tokio::test]
async fn a_held_source_without_a_reason_marks_publisher_gone() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let listed = HashMap::from([(
        switch_source_id(&id.0),
        SourceState { active: false, paused: true, pause_reason: None },
    )]);
    pause_watch_tick(&db, Some(&listed), Utc::now()).await;
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!(row.pause_reason.as_deref(), Some("publisher_gone"));
}

#[tokio::test]
async fn an_active_source_clears_the_mark_and_observes_the_length() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let since = Utc::now() - chrono::Duration::seconds(40);
    assert!(db.mark_stream_paused(&id, PauseReason::PublisherGone, since).await.unwrap());
    let observed = STREAM_PAUSE_SECONDS.get_sample_count();
    let sum = STREAM_PAUSE_SECONDS.get_sample_sum();

    let report = pause_watch_tick(&db, Some(&states(&[(&id, true)])), since + chrono::Duration::seconds(40)).await;
    assert_eq!(report.cleared, vec![id.0.clone()]);
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert!(row.paused_since.is_none() && row.pause_reason.is_none());
    assert_eq!(STREAM_PAUSE_SECONDS.get_sample_count(), observed + 1);
    let added = STREAM_PAUSE_SECONDS.get_sample_sum() - sum;
    assert!((added - 40.0).abs() < 0.5, "observed {added}s");
    let mine = db.list_paused_streams(1000).await.unwrap();
    assert_eq!(STREAMS_PAUSED.get(), mine.len() as i64);
}

#[tokio::test]
async fn an_unreadable_round_changes_nothing() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let id = new_stream(&db).await;
    let since = Utc::now() - chrono::Duration::seconds(10);
    db.mark_stream_paused(&id, PauseReason::PublisherGone, since).await.unwrap();
    let gauge = STREAMS_PAUSED.get();

    let report = pause_watch_tick(&db, None, Utc::now()).await;
    assert!(report.marked.is_empty() && report.cleared.is_empty());
    let row = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!(row.pause_reason.as_deref(), Some("publisher_gone"));
    assert_eq!(STREAMS_PAUSED.get(), gauge, "the gauge is set only on a readable round");
}

#[tokio::test]
async fn a_stream_missing_from_the_list_is_neither_marked_nor_cleared() {
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let plain = new_stream(&db).await;
    let paused = new_stream(&db).await;
    let since = Utc::now() - chrono::Duration::seconds(10);
    db.mark_stream_paused(&paused, PauseReason::PublisherGone, since).await.unwrap();
    let other = new_stream(&db).await;

    let report = pause_watch_tick(&db, Some(&states(&[(&other, true)])), Utc::now()).await;
    assert!(!report.marked.contains(&plain.0) && !report.cleared.contains(&paused.0));
    assert!(db.get_stream(&plain).await.unwrap().unwrap().paused_since.is_none());
    assert_eq!(
        db.get_stream(&paused).await.unwrap().unwrap().paused_since.map(|t: DateTime<Utc>| t.timestamp_micros()),
        Some(since.timestamp_micros())
    );
}

#[tokio::test]
async fn a_non_webrtc_or_ad_source_is_ignored() {
    let url = stub(Router::new().route(
        "/api/sources",
        get(|| async {
            axum::Json(json!({"sources": [
                {"id": "stream-a", "type": "webrtc", "active": false},
                {"id": "stream-b", "type": "webrtc", "active": true},
                {"id": "stream-e", "type": "webrtc", "active": false, "paused": true, "pause_reason": "host"},
                {"id": "stream-c", "type": "livekit", "active": false},
                {"id": "stream-d", "type": "file", "active": false},
            ]}))
        }),
    ))
    .await;
    let map = switch_source_states_within(Some(&SwitchClient::new(&url)), Duration::from_secs(5), NO_READ)
        .await
        .expect("readable");
    let idle = |active| SourceState { active, paused: false, pause_reason: None };
    assert_eq!(
        map,
        HashMap::from([
            ("stream-a".to_string(), idle(false)),
            ("stream-b".to_string(), idle(true)),
            ("stream-e".to_string(), held("host")),
        ])
    );

    // An ad source (not `stream-{id}`) listed inactive marks nothing.
    let Some(pool) = try_pool().await else { return };
    ensure_migrations(&pool).await;
    let _g = lock().lock().await;
    let db = PgDatabase::from_pool(pool);
    let before = publisher_gone_total();
    let ad = HashMap::from([("ad-123".to_string(), held("publisher_gone"))]);
    let report = pause_watch_tick(&db, Some(&ad), Utc::now()).await;
    assert!(report.marked.is_empty());
    assert_eq!(publisher_gone_total(), before);
}

#[tokio::test]
async fn the_reader_returns_none_on_401_and_on_timeout() {
    let url = stub(Router::new().route(
        "/api/sources",
        get(|| async { (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))) }),
    ))
    .await;
    assert_eq!(
        switch_source_states_within(Some(&SwitchClient::new(&url)), Duration::from_secs(5), NO_READ).await,
        None
    );

    let url = stub(Router::new().route(
        "/api/sources",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            axum::Json(json!({"sources": []}))
        }),
    ))
    .await;
    let started = Instant::now();
    assert_eq!(switch_source_states_within(Some(&SwitchClient::new(&url)), SHORT, NO_READ).await, None);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(switch_source_states_within(None, SHORT, NO_READ).await, None);
}
