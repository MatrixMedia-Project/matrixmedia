//! Stopping relay delivery for one stream (the owner's rule for a streamer at the end of
//! their minus allowance).
//!
//! The stream is not ended: it continues from the core. One per-stream marker,
//! `mm_streams.relays_stopped_at`, says so, and everything that would put the stream on a
//! relay reads it:
//! * the pool ([`crate::pool_autoscale::live_media_paths`]) and the relay tree read the
//!   stream as state `core`, so it orders no pool node and no relay joins it;
//! * the relay tree drops every feed row the stream has, even with viewers connected
//!   (`mm_api::pool_sync::plan_feeds`): the relay's switch then tells them to move and
//!   hangs up on them, and their apps reconnect through the core;
//! * viewer placement answers the core, also for a viewer bound to a relay
//!   (`mm_api::switch_proxy::place_viewer`).
//!
//! The stream's stored state (`mm_streams.media_path`) is never rewritten: clearing the
//! marker ([`allow_relays`]) gives the stream back the state it started in.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// Mark an active stream's relays as stopped at `now`. `true` when this call set the
/// marker; `false` when it was already set or the stream is not active (the time of the
/// first stop is kept).
pub async fn stop_relays(pool: &PgPool, stream_id: &str, now: DateTime<Utc>) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE mm_streams SET relays_stopped_at = $2
          WHERE id = $1 AND status = 'active' AND relays_stopped_at IS NULL",
    )
    .bind(stream_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Clear the marker: the stream may use relays again, in the state it started in. `true`
/// when this call cleared it.
pub async fn allow_relays(pool: &PgPool, stream_id: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE mm_streams SET relays_stopped_at = NULL
          WHERE id = $1 AND relays_stopped_at IS NOT NULL",
    )
    .bind(stream_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// The active streams whose relays are stopped.
pub async fn stopped_streams(pool: &PgPool) -> sqlx::Result<HashSet<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM mm_streams WHERE status = 'active' AND relays_stopped_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}

/// How many relays still carry the stream: its rows in `mm_fleet_relay_feeds`. A row goes
/// only once its source on that relay was removed, so 0 means no relay serves it.
pub async fn relays_feeding(pool: &PgPool, stream_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM mm_fleet_relay_feeds WHERE stream_id = $1")
        .bind(stream_id)
        .fetch_one(pool)
        .await
}
