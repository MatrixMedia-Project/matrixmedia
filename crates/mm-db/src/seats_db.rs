//! Viewers' seats on live broadcasts: reading them and giving back those whose viewer is
//! gone. The step of mm-core's pool sync that decides who is gone is `mm_api::seats`; taking a
//! seat is [`Database::take_seat`](crate::Database::take_seat).
//!
//! Whoever changes the number of seats taken locks the stream's row first ([`lock_stream`])
//! and counts after ([`recount`]). Then joins, leaves and this module take turns, and the
//! number stored is the number of seats.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

/// A viewer's seat on a live broadcast. Never the host's.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ViewerSeat {
    pub id: String,
    pub stream_id: String,
    pub user_id: String,
    pub joined_at: DateTime<Utc>,
    /// The broadcast is marked paused.
    pub paused: bool,
    /// The viewer can be on a relay: the broadcast is stored in a relay state, or its relays
    /// were stopped (which stores it as `core` while its last viewers move off them).
    pub on_relays: bool,
}

/// What a stream's row says about its seats, read under its lock.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub(crate) struct LockedStream {
    pub active: bool,
    pub paused: bool,
    /// How many seats there are, the host's included.
    pub seats: i32,
}

/// Lock the stream's row until the transaction ends; `None` when there is no such stream.
///
/// A statement of its own: PostgreSQL gives every statement the data as of its start, so a
/// count in the statement that waits for the lock would miss the seat it waited for.
/// `NO KEY`, because inserting a seat takes a `KEY SHARE` lock on the same row.
pub(crate) async fn lock_stream(
    tx: &mut PgConnection,
    stream_id: &str,
) -> Result<Option<LockedStream>, sqlx::Error> {
    sqlx::query_as(
        "SELECT s.status = 'active' AS active, s.paused_since IS NOT NULL AS paused,
                r.max_participants AS seats
           FROM mm_streams s JOIN mm_rooms r ON r.id = s.room_id
          WHERE s.id = $1
            FOR NO KEY UPDATE OF s",
    )
    .bind(stream_id)
    .fetch_optional(tx)
    .await
}

/// Whether a new viewer would find a seat right now. Nothing is held.
pub async fn has_free_seat(pool: &PgPool, stream_id: &str) -> Result<bool, sqlx::Error> {
    let free: Option<bool> = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM mm_participants
                  WHERE stream_id = s.id AND left_at IS NULL) < r.max_participants
           FROM mm_streams s JOIN mm_rooms r ON r.id = s.room_id
          WHERE s.id = $1",
    )
    .bind(stream_id)
    .fetch_optional(pool)
    .await?;
    Ok(free.unwrap_or(false))
}

/// Store how many seats are taken, and the most there ever were. Under [`lock_stream`].
pub(crate) async fn recount(tx: &mut PgConnection, stream_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE mm_streams
            SET participant_count = taken.n,
                peak_participants = GREATEST(peak_participants, taken.n)
           FROM (SELECT COUNT(*)::INTEGER AS n
                   FROM mm_participants WHERE stream_id = $1 AND left_at IS NULL) taken
          WHERE id = $1",
    )
    .bind(stream_id)
    .execute(tx)
    .await
    .map(|_| ())
}

/// Every viewer's seat on every live broadcast.
pub async fn live_viewer_seats(pool: &PgPool) -> Result<Vec<ViewerSeat>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id, p.stream_id, p.user_id, p.joined_at,
                s.paused_since IS NOT NULL AS paused,
                (s.media_path <> 'core' OR s.relays_stopped_at IS NOT NULL) AS on_relays
           FROM mm_participants p JOIN mm_streams s ON s.id = p.stream_id
          WHERE s.status = 'active' AND p.left_at IS NULL AND p.role = 'viewer'",
    )
    .fetch_all(pool)
    .await
}

/// The user id of everybody who has, or ever had, a seat on the stream.
pub async fn everybody_seated(pool: &PgPool, stream_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT user_id FROM mm_participants WHERE stream_id = $1")
        .bind(stream_id)
        .fetch_all(pool)
        .await
}

/// Free the seats `gone` of one stream; each with how long its viewer has not been seen, which
/// dates the end of the visit. Returns how many were freed.
///
/// Left alone, whatever the caller read before: a viewer who joined again since (`joined_at`
/// has moved on), every seat of a broadcast paused or ended meanwhile, and the host's.
pub async fn give_back(
    pool: &PgPool,
    stream_id: &str,
    gone: &[(&ViewerSeat, Duration)],
) -> Result<u64, sqlx::Error> {
    let ids: Vec<&str> = gone.iter().map(|(s, _)| s.id.as_str()).collect();
    let joined: Vec<DateTime<Utc>> = gone.iter().map(|(s, _)| s.joined_at).collect();
    let unseen: Vec<f64> = gone.iter().map(|(_, unseen)| unseen.as_secs_f64()).collect();

    let mut tx = pool.begin().await?;
    if !lock_stream(&mut tx, stream_id).await?.is_some_and(|s| s.active && !s.paused) {
        return Ok(0);
    }
    let freed = sqlx::query(
        "UPDATE mm_participants p
            SET left_at = GREATEST(p.joined_at, now() - make_interval(secs => g.unseen))
           FROM unnest($2::TEXT[], $3::TIMESTAMPTZ[], $4::FLOAT8[]) AS g(id, joined_at, unseen)
          WHERE p.id = g.id AND p.stream_id = $1 AND p.joined_at = g.joined_at
            AND p.left_at IS NULL AND p.role = 'viewer'",
    )
    .bind(stream_id)
    .bind(ids)
    .bind(joined)
    .bind(unseen)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    recount(&mut tx, stream_id).await?;
    tx.commit().await?;
    Ok(freed)
}

/// The user ids of the share-link guests who had a seat on the stream and hold none now.
pub async fn freed_guest_seats(pool: &PgPool, stream_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT user_id FROM mm_participants
          WHERE stream_id = $1 AND left_at IS NOT NULL AND user_id LIKE 'guest:%'",
    )
    .bind(stream_id)
    .fetch_all(pool)
    .await
}

/// The most seats the stream had at one time, the host's included.
pub async fn peak_participants(pool: &PgPool, stream_id: &str) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT peak_participants FROM mm_streams WHERE id = $1")
        .bind(stream_id)
        .fetch_one(pool)
        .await
}
