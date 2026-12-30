//! Ending a stream, and the ends that are not finished yet (V091). An end writes the stream as
//! ended first and tells everybody after. Whatever stops mm-core in between leaves a row in
//! `mm_unfinished_ends`, from which the next start finishes it (mm-api's `stream_lifecycle`).

use std::time::Duration;

use chrono::{DateTime, Utc};
use mm_core::error::MMError;
use sqlx::PgPool;

/// The rest of an end.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UnfinishedEnd {
    pub stream_id: String,
    pub begun_at: DateTime<Utc>,
    /// The recordings are hidden and not announced.
    pub withhold: bool,
    /// Why the stream ended, for the viewers.
    pub reason: Option<String>,
    /// The messages that are out already ([`note_sent`]).
    pub sent: Vec<String>,
}

fn db_err(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// [`Database::end_stream_if_active`](crate::Database::end_stream_if_active), which in the same
/// statement notes that this end is not finished.
pub async fn end_stream_if_active(
    pool: &PgPool,
    stream_id: &str,
    withhold: bool,
    reason: Option<&str>,
) -> Result<bool, MMError> {
    let noted = sqlx::query(
        "WITH ended AS (
             UPDATE mm_streams SET status = 'ended', ended_at = now(),
                    paused_since = NULL, pause_reason = NULL
              WHERE id = $1 AND status = 'active'
          RETURNING id
         )
         INSERT INTO mm_unfinished_ends (stream_id, withhold, reason)
         SELECT id, $2, $3 FROM ended
         ON CONFLICT (stream_id) DO UPDATE SET
            begun_at = now(), withhold = EXCLUDED.withhold, reason = EXCLUDED.reason, sent = '{}'",
    )
    .bind(stream_id)
    .bind(withhold)
    .bind(reason)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(noted.rows_affected() > 0)
}

/// The message `what` of this end is out.
pub async fn note_sent(pool: &PgPool, stream_id: &str, what: &str) -> Result<(), MMError> {
    sqlx::query("UPDATE mm_unfinished_ends SET sent = array_append(sent, $2) WHERE stream_id = $1")
        .bind(stream_id)
        .bind(what)
        .execute(pool)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Nothing is left to do for this end.
pub async fn finished(pool: &PgPool, stream_id: &str) -> Result<(), MMError> {
    sqlx::query("DELETE FROM mm_unfinished_ends WHERE stream_id = $1")
        .bind(stream_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// The ends that began longer than `ago` and are not finished, oldest first.
pub async fn unfinished(pool: &PgPool, ago: Duration) -> Result<Vec<UnfinishedEnd>, MMError> {
    sqlx::query_as(
        "SELECT stream_id, begun_at, withhold, reason, sent FROM mm_unfinished_ends
          WHERE begun_at < now() - make_interval(secs => $1)
          ORDER BY begun_at",
    )
    .bind(ago.as_secs_f64())
    .fetch_all(pool)
    .await
    .map_err(db_err)
}
