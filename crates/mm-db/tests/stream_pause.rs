//! The stream pause mark (V068): `mark_stream_paused`, `clear_stream_pause`,
//! `list_paused_streams`, and the rule that ending a stream clears the mark.
//! Runs against PostgreSQL (`MM_DATABASE_URL`) and an in-memory SQLite.

use std::sync::OnceLock;

use chrono::{Duration, Utc};
use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_core::types::{PauseReason, RoomId, StreamId, UserId};
use mm_db::models::Stream;
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::sqlite::SqliteDatabase;
use mm_db::{Database, PgDatabase};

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

async fn live_stream(db: &dyn Database, tag: &str) -> Stream {
    let room = db
        .get_or_create_room(&RoomId(format!("!pause-{tag}-{}:test", uuid::Uuid::new_v4().simple())))
        .await
        .expect("create room");
    db.create_stream(
        room.id,
        &UserId(format!("@host-{tag}:test")),
        Some("live"),
        "video",
        None,
        None,
        "core",
    )
    .await
    .expect("create stream")
}

/// The mark is set once, cleared once, and listed in between.
async fn set_once_cleared_once_and_listed(db: &dyn Database) {
    let s = live_stream(db, "cycle").await;
    let id = StreamId(s.id.clone());
    let now = Utc::now();
    let t0 = now - Duration::seconds(30);

    assert!(db.mark_stream_paused(&id, PauseReason::Host, t0).await.unwrap());
    assert!(!db
        .mark_stream_paused(&id, PauseReason::PublisherGone, now)
        .await
        .unwrap());

    let r = db.get_stream(&id).await.unwrap().unwrap();
    assert_eq!((r.status.as_str(), r.pause_reason.as_deref()), ("active", Some("host")));
    assert_eq!(r.paused_since.unwrap().timestamp(), t0.timestamp());
    assert!(db.list_paused_streams(1000).await.unwrap().iter().any(|x| x.id == id.0));

    assert_eq!(
        db.clear_stream_pause(&id).await.unwrap().map(|t| t.timestamp()),
        Some(t0.timestamp())
    );
    assert_eq!(db.clear_stream_pause(&id).await.unwrap(), None);
    let r = db.get_stream(&id).await.unwrap().unwrap();
    assert!(r.paused_since.is_none() && r.pause_reason.is_none());
    assert!(!db.list_paused_streams(1000).await.unwrap().iter().any(|x| x.id == id.0));
}

/// Ending clears the mark (both end paths), and an ended stream is never marked.
async fn ended_is_never_marked_and_ending_clears(db: &dyn Database) {
    let now = Utc::now();

    let s = live_stream(db, "end-if-active").await;
    let id = StreamId(s.id.clone());
    assert!(db.mark_stream_paused(&id, PauseReason::Host, now).await.unwrap());
    assert!(db.end_stream_if_active(&id).await.unwrap());
    let r = db.get_stream(&id).await.unwrap().unwrap();
    assert!(r.paused_since.is_none() && r.pause_reason.is_none());
    assert!(!db.mark_stream_paused(&id, PauseReason::Host, now).await.unwrap());
    assert!(db.get_stream(&id).await.unwrap().unwrap().paused_since.is_none());

    let s = live_stream(db, "update-status").await;
    let id = StreamId(s.id.clone());
    assert!(db.mark_stream_paused(&id, PauseReason::PublisherGone, now).await.unwrap());
    db.update_stream_status(&id, mm_core::types::StreamStatus::Ended)
        .await
        .unwrap();
    let r = db.get_stream(&id).await.unwrap().unwrap();
    assert!(r.paused_since.is_none() && r.pause_reason.is_none());
}

#[tokio::test]
async fn the_pause_mark_is_set_once_cleared_once_and_listed() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping the_pause_mark_is_set_once_cleared_once_and_listed");
        return;
    };
    ensure_migrations(&pool).await;
    set_once_cleared_once_and_listed(&PgDatabase::from_pool(pool)).await;
}

#[tokio::test]
async fn an_ended_stream_is_never_marked_and_ending_clears_the_mark() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping an_ended_stream_is_never_marked_and_ending_clears_the_mark");
        return;
    };
    ensure_migrations(&pool).await;
    ended_is_never_marked_and_ending_clears(&PgDatabase::from_pool(pool)).await;
}

#[tokio::test]
async fn sqlite_keeps_the_pause_mark_in_step() {
    let db = SqliteDatabase::new(&format!(
        "sqlite:file:pause_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4().simple()
    ))
    .await
    .expect("sqlite");
    db.migrate().await.expect("migrate");
    set_once_cleared_once_and_listed(&db).await;
    ended_is_never_marked_and_ending_clears(&db).await;
}

#[test]
fn pause_reasons_have_stable_wire_names() {
    assert_eq!(PauseReason::Host.as_str(), "host");
    assert_eq!(PauseReason::PublisherGone.as_str(), "publisher_gone");
}
