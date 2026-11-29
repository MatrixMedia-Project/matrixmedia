//! The ladder's drain to the core, against a real database.
//!
//! The drain marks the stream (`mm_streams.relays_stopped_at`) and is done only once no
//! relay carries it any more: the pool sync drops the stream's feed rows (and with them
//! its sources on the relays) on its next pass, and the ladder retries until then.
//!
//! Tested through the database half of `StateLadderActuator::drain_to_origin` and
//! `resume_relays` (`drain_relays`, `resume_relays_of`), because the actuator itself needs
//! a full `SharedState` (30+ fields).

use chrono::{SubsecRound, Utc};
use mm_api::ladder_actuator::{drain_relays, resume_relays_of};
use mm_core::types::{RoomId, StreamId, UserId};
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::{Database, PgDatabase};
use sqlx::PgPool;

async fn active_stream(pool: &PgPool) -> String {
    let db = PgDatabase::from_pool(pool.clone());
    let room = db
        .get_or_create_room(&RoomId(format!(
            "!drain-{}:localhost",
            uuid::Uuid::new_v4()
        )))
        .await
        .expect("create room");
    db.create_stream(
        room.id,
        &UserId("@host:localhost".to_string()),
        Some("Drain fixture"),
        "video",
        None,
        None,
        "relay_after_threshold",
    )
    .await
    .expect("create stream")
    .id
}

async fn marker(pool: &PgPool, id: &str) -> Option<chrono::DateTime<Utc>> {
    PgDatabase::from_pool(pool.clone())
        .get_stream(&StreamId(id.to_string()))
        .await
        .expect("read stream")
        .expect("the stream exists")
        .relays_stopped_at
}

#[tokio::test]
async fn the_drain_marks_the_stream_and_reports_done_only_when_no_relay_carries_it() {
    let Some(pool) = try_pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    mm_db::run_pg_migrations(&pool).await.expect("migrate");
    let id = active_stream(&pool).await;
    let node = format!("drain-{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_fleet_relay_feeds (stream_id, node_id, feeder_node_id, depth)
         VALUES ($1, $2, NULL, 1)",
    )
    .bind(&id)
    .bind(&node)
    .execute(&pool)
    .await
    .expect("feed row");

    // One relay still carries it: marked, not done.
    let now = Utc::now().trunc_subsecs(6);
    let err = drain_relays(&pool, &id, now)
        .await
        .expect_err("a relay still carries the stream");
    assert!(err.contains("1 relay(s) still carry"), "{err}");
    assert_eq!(
        err,
        "1 relay(s) still carry this stream; they are released on the next pool sync"
    );
    assert_eq!(marker(&pool, &id).await, Some(now));

    // The pool sync dropped the row: done, and done again (idempotent; the first stop's
    // time is kept).
    sqlx::query("DELETE FROM mm_fleet_relay_feeds WHERE stream_id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .expect("drop the row");
    assert_eq!(drain_relays(&pool, &id, now).await, Ok(()));
    assert_eq!(
        drain_relays(&pool, &id, now + chrono::Duration::minutes(1)).await,
        Ok(())
    );
    assert_eq!(marker(&pool, &id).await, Some(now));

    // Resumed: the marker is gone, and resuming again changes nothing.
    assert_eq!(resume_relays_of(&pool, &id).await, Ok(()));
    assert_eq!(marker(&pool, &id).await, None);
    assert_eq!(resume_relays_of(&pool, &id).await, Ok(()));
    assert_eq!(marker(&pool, &id).await, None);

    let status: String = sqlx::query_scalar("SELECT status FROM mm_streams WHERE id = $1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .expect("status");
    assert_eq!(status, "active", "the drain never ends the stream");
    let path: String = sqlx::query_scalar("SELECT media_path FROM mm_streams WHERE id = $1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .expect("media_path");
    assert_eq!(
        path, "relay_after_threshold",
        "the stored state is never rewritten"
    );

    sqlx::query("UPDATE mm_streams SET status = 'ended' WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .expect("end");
}
