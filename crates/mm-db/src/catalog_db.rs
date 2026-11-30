//! Public discovery catalogue (V070, task C1 / TWITCH-41).
//!
//! Free functions over a PgPool, following the `ingest_db` pattern.
//! Only public, discoverable resources are ever written here; writers
//! are responsible for that gate (`live_entry_for_stream` enforces the
//! stream-side half: not discoverable or E2EE-on means no entry).

use chrono::{DateTime, Utc};
use mm_core::error::MMError;
use sqlx::PgPool;

use crate::models::{CatalogueEntry, Stream};

fn db_err(e: sqlx::Error) -> MMError {
    MMError::Internal(format!("catalogue db error: {e}"))
}

/// The catalogue entry for a local stream, or `None` when the stream
/// must never be catalogued (unlisted, or E2EE enabled).
pub fn live_entry_for_stream(
    origin_server: &str,
    stream: &Stream,
    matrix_room_id: &str,
    category_slug: Option<String>,
) -> Option<CatalogueEntry> {
    if !stream.discoverable || stream.e2ee_enabled {
        return None;
    }
    Some(CatalogueEntry {
        origin_server: origin_server.to_string(),
        kind: "live".to_string(),
        resource_id: stream.id.clone(),
        room_id: Some(matrix_room_id.to_string()),
        host_user_id: Some(stream.host_user_id.clone()),
        title: stream.title.clone(),
        category_slug,
        tags: stream.tags.clone(),
        language: stream.language.clone(),
        content_rating: stream.content_rating.clone(),
        min_tier_level: stream.min_tier_level,
        status: "live".to_string(),
        thumbnail_hint: None,
        viewer_count: stream.participant_count,
        provenance: "local".to_string(),
        updated_at: Utc::now(),
    })
}

/// Insert or replace a catalogue entry.
pub async fn upsert_entry(pool: &PgPool, entry: &CatalogueEntry) -> Result<(), MMError> {
    sqlx::query(
        "INSERT INTO mm_public_catalogue
            (origin_server, kind, resource_id, room_id, host_user_id, title,
             category_slug, tags, language, content_rating, min_tier_level,
             status, thumbnail_hint, viewer_count, provenance, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15, now())
         ON CONFLICT (origin_server, kind, resource_id) DO UPDATE SET
            room_id = EXCLUDED.room_id,
            host_user_id = EXCLUDED.host_user_id,
            title = EXCLUDED.title,
            category_slug = EXCLUDED.category_slug,
            tags = EXCLUDED.tags,
            language = EXCLUDED.language,
            content_rating = EXCLUDED.content_rating,
            min_tier_level = EXCLUDED.min_tier_level,
            status = EXCLUDED.status,
            thumbnail_hint = EXCLUDED.thumbnail_hint,
            viewer_count = EXCLUDED.viewer_count,
            provenance = EXCLUDED.provenance,
            updated_at = now()",
    )
    .bind(&entry.origin_server)
    .bind(&entry.kind)
    .bind(&entry.resource_id)
    .bind(&entry.room_id)
    .bind(&entry.host_user_id)
    .bind(&entry.title)
    .bind(&entry.category_slug)
    .bind(&entry.tags)
    .bind(&entry.language)
    .bind(&entry.content_rating)
    .bind(entry.min_tier_level)
    .bind(&entry.status)
    .bind(&entry.thumbnail_hint)
    .bind(entry.viewer_count)
    .bind(&entry.provenance)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Remove an entry (stream ended, hidden, suspended, unlisted).
pub async fn tombstone(
    pool: &PgPool,
    origin_server: &str,
    kind: &str,
    resource_id: &str,
) -> Result<(), MMError> {
    sqlx::query(
        "DELETE FROM mm_public_catalogue
         WHERE origin_server = $1 AND kind = $2 AND resource_id = $3",
    )
    .bind(origin_server)
    .bind(kind)
    .bind(resource_id)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Entries changed since `since` (catalogue sync + search freshness).
pub async fn list_since(
    pool: &PgPool,
    since: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<CatalogueEntry>, MMError> {
    sqlx::query_as::<_, CatalogueEntry>(
        "SELECT origin_server, kind, resource_id, room_id, host_user_id, title,
                category_slug, tags, language, content_rating, min_tier_level,
                status, thumbnail_hint, viewer_count, provenance, updated_at
         FROM mm_public_catalogue
         WHERE updated_at > $1
         ORDER BY updated_at ASC
         LIMIT $2",
    )
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(db_err)
}

/// Drop live entries whose heartbeat is older than `ttl_secs`
/// (a vanished origin's live streams time out on their own).
pub async fn expire_live(pool: &PgPool, ttl_secs: i64) -> Result<u64, MMError> {
    let res = sqlx::query(
        "DELETE FROM mm_public_catalogue
         WHERE kind = 'live' AND updated_at < now() - make_interval(secs => $1)",
    )
    .bind(ttl_secs as f64)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(res.rows_affected())
}
