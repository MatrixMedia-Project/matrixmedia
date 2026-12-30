//! Whether a creator wants the broadcasts of their encoder recorded, and why the last one was
//! not (V088). No row means "off".

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestRecording {
    pub enabled: bool,
    /// Why the last broadcast was not recorded, and when that was.
    pub problem: Option<(String, DateTime<Utc>)>,
}

pub async fn get(pool: &PgPool, creator: &str) -> sqlx::Result<IngestRecording> {
    let row = sqlx::query(
        "SELECT enabled, problem, problem_at FROM mm_ingest_recording WHERE creator_user_id = $1",
    )
    .bind(creator)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(IngestRecording::default());
    };
    let problem: Option<String> = row.try_get("problem")?;
    let at: Option<DateTime<Utc>> = row.try_get("problem_at")?;
    Ok(IngestRecording { enabled: row.try_get("enabled")?, problem: problem.zip(at) })
}

/// Save the creator's choice. It also puts an older problem away.
pub async fn set(pool: &PgPool, creator: &str, enabled: bool) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_ingest_recording (creator_user_id, enabled) VALUES ($1, $2)
         ON CONFLICT (creator_user_id) DO UPDATE
            SET enabled = EXCLUDED.enabled, problem = NULL, problem_at = NULL, updated_at = now()",
    )
    .bind(creator)
    .bind(enabled)
    .execute(pool)
    .await
    .map(|_| ())
}

/// How the last start went: `None` when it is being recorded. Only for a creator who wants
/// recordings; nobody else asked.
pub async fn note(pool: &PgPool, creator: &str, problem: Option<&str>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_ingest_recording
            SET problem = $2, problem_at = CASE WHEN $2::text IS NULL THEN NULL ELSE now() END
          WHERE creator_user_id = $1 AND enabled",
    )
    .bind(creator)
    .bind(problem)
    .execute(pool)
    .await
    .map(|_| ())
}
