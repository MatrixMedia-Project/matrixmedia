//! Public discovery catalogue (V070, task C1 / TWITCH-41).
//!
//! Free functions over a PgPool, following the `ingest_db` pattern.
//! Only public, discoverable resources are ever written here; writers
//! are responsible for that gate (`live_entry_for_stream` enforces the
//! stream-side half: not discoverable or E2EE-on means no entry; the
//! room-side half is `local_room_listed`: only a listed channel's streams,
//! recordings and hosts are catalogued). `visibility_gate_sql` re-applies
//! the host, room, stream and recording gates at query time.

use chrono::{DateTime, Utc};
use mm_core::error::MMError;
use sqlx::PgPool;

use crate::models::{CatalogueEntry, Stream};
use crate::monetization_db::TIER_TO_WATCH;

fn db_err(e: sqlx::Error) -> MMError {
    MMError::Internal(format!("catalogue db error: {e}"))
}

/// The catalogue entry for a local stream, or `None` when the stream
/// must never be catalogued (unlisted, or E2EE enabled). Its tier is the stream's own; the
/// caller adds the gate on it (`monetization_db::tier_to_watch`).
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
    clear_tombstone(pool, entry).await
}

/// Drop the key's tombstone: a re-published item must not be deleted
/// again on a peer that pulls the same delta.
async fn clear_tombstone(pool: &PgPool, entry: &CatalogueEntry) -> Result<(), MMError> {
    sqlx::query(
        "DELETE FROM mm_catalogue_tombstones
         WHERE origin_server = $1 AND kind = $2 AND resource_id = $3",
    )
    .bind(&entry.origin_server)
    .bind(&entry.kind)
    .bind(&entry.resource_id)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Like `upsert_entry`, but writes (and bumps `updated_at`) only when a
/// compared column differs, so back-fill and reconcile runs do not make
/// peers re-pull unchanged rows. `viewer_count` is not compared. A
/// `None` thumbnail never overwrites a stored one. Returns `true` when
/// a row was inserted or changed; a write also clears the key's
/// tombstone.
pub async fn upsert_entry_if_changed(
    pool: &PgPool,
    entry: &CatalogueEntry,
) -> Result<bool, MMError> {
    let res = sqlx::query(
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
            thumbnail_hint = COALESCE(EXCLUDED.thumbnail_hint,
                                      mm_public_catalogue.thumbnail_hint),
            viewer_count = EXCLUDED.viewer_count,
            provenance = EXCLUDED.provenance,
            updated_at = now()
         WHERE (mm_public_catalogue.room_id, mm_public_catalogue.host_user_id,
                mm_public_catalogue.title, mm_public_catalogue.category_slug,
                mm_public_catalogue.tags, mm_public_catalogue.language,
                mm_public_catalogue.content_rating,
                mm_public_catalogue.min_tier_level, mm_public_catalogue.status,
                mm_public_catalogue.thumbnail_hint,
                mm_public_catalogue.provenance)
               IS DISTINCT FROM
               (EXCLUDED.room_id, EXCLUDED.host_user_id, EXCLUDED.title,
                EXCLUDED.category_slug, EXCLUDED.tags, EXCLUDED.language,
                EXCLUDED.content_rating, EXCLUDED.min_tier_level,
                EXCLUDED.status,
                COALESCE(EXCLUDED.thumbnail_hint,
                         mm_public_catalogue.thumbnail_hint),
                EXCLUDED.provenance)",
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
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    clear_tombstone(pool, entry).await?;
    Ok(true)
}

/// Bring the tier that search shows for the stream or recording `id` in line with what is
/// stored now: a live stream shows what a viewer needs ([`TIER_TO_WATCH`]), a recording its own.
/// For a stream its recordings are looked at too. Never adds or removes a row. Returns how
/// many were changed.
pub async fn sync_tiers(
    pool: &PgPool,
    origin: &str,
    id: &str,
    gates_count: bool,
) -> Result<u64, MMError> {
    sqlx::query(&format!(
        "UPDATE mm_public_catalogue c SET min_tier_level = n.tier, updated_at = now()
           FROM (SELECT 'live' AS kind, s.id, {TIER_TO_WATCH} AS tier
                   FROM mm_streams s WHERE s.id = $3
                 UNION ALL
                 SELECT 'vod', r.id, r.min_tier_level
                   FROM mm_recordings r WHERE r.id = $3 OR r.stream_id = $3) n
          WHERE c.origin_server = $2 AND c.kind = n.kind AND c.resource_id = n.id
            AND c.min_tier_level IS DISTINCT FROM n.tier"
    ))
    .bind(gates_count)
    .bind(origin)
    .bind(id)
    .execute(pool)
    .await
    .map(|done| done.rows_affected())
    .map_err(db_err)
}

/// The catalogue entry for a finished local recording (kind=vod), or
/// `None` when the stream must never be catalogued (unlisted or E2EE).
pub fn vod_entry(
    origin: &str,
    stream: &Stream,
    recording_id: &str,
    title: Option<&str>,
    min_tier_level: Option<i32>,
    room_id: &str,
    category_slug: Option<String>,
    thumbnail_hint: Option<String>,
) -> Option<CatalogueEntry> {
    if !stream.discoverable || stream.e2ee_enabled {
        return None;
    }
    Some(CatalogueEntry {
        origin_server: origin.to_string(),
        kind: "vod".to_string(),
        resource_id: recording_id.to_string(),
        room_id: Some(room_id.to_string()),
        host_user_id: Some(stream.host_user_id.clone()),
        title: title.map(str::to_string).or_else(|| stream.title.clone()),
        category_slug,
        tags: stream.tags.clone(),
        language: stream.language.clone(),
        content_rating: stream.content_rating.clone(),
        min_tier_level,
        status: "available".to_string(),
        thumbnail_hint,
        viewer_count: 0,
        provenance: "local".to_string(),
        updated_at: Utc::now(),
    })
}

fn base_entry(origin: &str, kind: &str, resource_id: &str) -> CatalogueEntry {
    CatalogueEntry {
        origin_server: origin.to_string(),
        kind: kind.to_string(),
        resource_id: resource_id.to_string(),
        room_id: None,
        host_user_id: None,
        title: None,
        category_slug: None,
        tags: Vec::new(),
        language: None,
        content_rating: "general".to_string(),
        min_tier_level: None,
        status: "available".to_string(),
        thumbnail_hint: None,
        viewer_count: 0,
        provenance: "local".to_string(),
        updated_at: Utc::now(),
    }
}

/// A creator (kind=creator) entry; `resource_id` is the user id.
pub fn creator_entry(origin: &str, user_id: &str, display_name: &str) -> CatalogueEntry {
    CatalogueEntry {
        host_user_id: Some(user_id.to_string()),
        title: Some(display_name.to_string()),
        ..base_entry(origin, "creator", user_id)
    }
}

/// A channel/room (kind=room) entry; same shape as the ones
/// `federation_catalog::pull_public_rooms` writes for peers.
pub fn room_entry(origin: &str, room_id: &str, name: &str) -> CatalogueEntry {
    CatalogueEntry {
        room_id: Some(room_id.to_string()),
        title: Some(name.to_string()),
        ..base_entry(origin, "room", room_id)
    }
}

/// A category (kind=category) entry; `resource_id` is the slug.
pub fn category_entry(origin: &str, slug: &str, name: &str) -> CatalogueEntry {
    CatalogueEntry {
        category_slug: Some(slug.to_string()),
        title: Some(name.to_string()),
        ..base_entry(origin, "category", slug)
    }
}

/// Which rows a reconcile reads.
#[derive(Debug, Clone, Copy)]
pub enum RowFilter<'a> {
    All,
    User(&'a str),
    Recording(&'a str),
}

/// A finished recording that may become a `vod` row, with its stream.
#[derive(Debug, Clone)]
pub struct EligibleRecording {
    pub recording_id: String,
    pub recording_title: Option<String>,
    pub recording_min_tier_level: Option<i32>,
    pub matrix_room_id: String,
    pub stream: Stream,
}

/// Ready, visible recordings of discoverable, non-E2EE streams whose host is
/// not suspended, in a room that is a listed channel of `origin` (its local
/// `kind=room` row exists: public directory, public join rule, not encrypted,
/// MatrixMedia on).
pub async fn eligible_recordings(
    pool: &PgPool,
    origin: &str,
    filter: RowFilter<'_>,
) -> Result<Vec<EligibleRecording>, MMError> {
    use sqlx::Row;
    let (user, rec): (Option<&str>, Option<&str>) = match filter {
        RowFilter::All => (None, None),
        RowFilter::User(u) => (Some(u), None),
        RowFilter::Recording(r) => (None, Some(r)),
    };
    let rows = sqlx::query(
        "SELECT s.*, r.id AS rec_id, r.title AS rec_title, r.min_tier_level AS rec_min_tier_level,
                m.matrix_room_id AS rec_matrix_room_id
         FROM mm_recordings r
         JOIN mm_streams s ON s.id = r.stream_id
         JOIN mm_rooms m ON m.id = s.room_id
         WHERE r.status = 'ready' AND NOT r.hidden AND s.discoverable AND NOT s.e2ee_enabled
           AND NOT EXISTS (SELECT 1 FROM mm_user_moderation u
                           WHERE u.user_id = s.host_user_id AND u.suspended)
           AND NOT EXISTS (SELECT 1 FROM mm_room_config c
                           WHERE c.matrix_room_id = m.matrix_room_id AND NOT c.mm_enabled)
           AND NOT EXISTS (SELECT 1 FROM mm_blocked_channels b WHERE b.room_id = m.matrix_room_id)
           AND EXISTS (SELECT 1 FROM mm_public_catalogue ch
                       WHERE ch.origin_server = $3 AND ch.kind = 'room'
                         AND ch.resource_id = m.matrix_room_id)
           AND ($1::text IS NULL OR s.host_user_id = $1)
           AND ($2::text IS NULL OR r.id = $2)",
    )
    .bind(user)
    .bind(rec)
    .bind(origin)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            Ok(EligibleRecording {
                recording_id: row.try_get("rec_id")?,
                recording_title: row.try_get("rec_title")?,
                recording_min_tier_level: row.try_get("rec_min_tier_level")?,
                matrix_room_id: row.try_get("rec_matrix_room_id")?,
                stream: Stream::from_pg_row(row)?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(db_err)
}

/// `(user_id, profile display name)` of every user who may have a creator row:
/// creator profiles plus hosts of a discoverable, non-E2EE stream in a listed
/// channel of `origin` (see `eligible_recordings`), minus suspended users. A
/// `Recording` filter names no creator.
pub async fn eligible_creators(
    pool: &PgPool,
    origin: &str,
    filter: RowFilter<'_>,
) -> Result<Vec<(String, Option<String>)>, MMError> {
    let user = match filter {
        RowFilter::All => None,
        RowFilter::User(u) => Some(u),
        RowFilter::Recording(_) => return Ok(Vec::new()),
    };
    sqlx::query_as(
        "SELECT u.user_id, p.display_name
         FROM (SELECT user_id FROM mm_creator_profiles
               UNION
               SELECT s.host_user_id FROM mm_streams s
               JOIN mm_rooms m ON m.id = s.room_id
               WHERE s.discoverable AND NOT s.e2ee_enabled
                 AND NOT EXISTS (SELECT 1 FROM mm_room_config c
                                 WHERE c.matrix_room_id = m.matrix_room_id AND NOT c.mm_enabled)
                 AND EXISTS (SELECT 1 FROM mm_public_catalogue ch
                             WHERE ch.origin_server = $2 AND ch.kind = 'room'
                               AND ch.resource_id = m.matrix_room_id)) u
         LEFT JOIN mm_creator_profiles p ON p.user_id = u.user_id
         WHERE NOT EXISTS (SELECT 1 FROM mm_user_moderation m
                           WHERE m.user_id = u.user_id AND m.suspended)
           AND ($1::text IS NULL OR u.user_id = $1)",
    )
    .bind(user)
    .bind(origin)
    .fetch_all(pool)
    .await
    .map_err(db_err)
}

/// Ids of the streams that are live now (`status = 'active'`) and may have a live
/// row: discoverable and not E2EE (what `live_entry_for_stream` checks).
pub async fn listed_active_stream_ids(
    pool: &PgPool,
) -> Result<std::collections::HashSet<String>, MMError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM mm_streams
         WHERE status = 'active' AND discoverable AND NOT e2ee_enabled",
    )
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Local `vod` rows hosted by `user_id`.
pub async fn local_vod_ids_of_host(
    pool: &PgPool,
    origin: &str,
    user_id: &str,
) -> Result<std::collections::HashSet<String>, MMError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT resource_id FROM mm_public_catalogue
         WHERE origin_server = $1 AND kind = 'vod' AND provenance = 'local' AND host_user_id = $2",
    )
    .bind(origin)
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Resource ids of the catalogue rows of one kind for an origin.
pub async fn local_ids(
    pool: &PgPool,
    origin: &str,
    kind: &str,
) -> Result<std::collections::HashSet<String>, MMError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT resource_id FROM mm_public_catalogue
         WHERE origin_server = $1 AND kind = $2",
    )
    .bind(origin)
    .bind(kind)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Matrix room ids of every MatrixMedia room (`mm_rooms`).
pub async fn local_matrix_room_ids(
    pool: &PgPool,
) -> Result<std::collections::HashSet<String>, MMError> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT matrix_room_id FROM mm_rooms")
        .fetch_all(pool)
        .await
        .map_err(db_err)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Rooms whose MatrixMedia switch is off (`mm_room_config.mm_enabled = false`), and
/// those that an operator has blocked. A room without a config row counts as enabled.
pub async fn mm_disabled_room_ids(
    pool: &PgPool,
) -> Result<std::collections::HashSet<String>, MMError> {
    let rows: Vec<(String,)> =
        sqlx::query_as(
            "SELECT matrix_room_id FROM mm_room_config WHERE NOT mm_enabled
             UNION SELECT room_id FROM mm_blocked_channels",
        )
            .fetch_all(pool)
            .await
            .map_err(db_err)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Is `matrix_room_id` a listed channel of `origin`, i.e. does its local
/// `kind=room` row exist? Channel sync writes that row only for rooms in the
/// public directory with a public join rule, not encrypted, MatrixMedia on;
/// live, vod and stream-host creator rows are written only for such rooms.
pub async fn local_room_listed(
    pool: &PgPool,
    origin: &str,
    matrix_room_id: &str,
) -> Result<bool, MMError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_public_catalogue
                        WHERE origin_server = $1 AND kind = 'room' AND resource_id = $2)",
    )
    .bind(origin)
    .bind(matrix_room_id)
    .fetch_one(pool)
    .await
    .map_err(db_err)
}

/// Tombstone every row of `origin` hosted by `user_id`, plus the user's
/// creator row. Each goes through `tombstone` so peers learn of it.
/// Returns the number of rows tombstoned.
pub async fn tombstone_host(pool: &PgPool, origin: &str, user_id: &str) -> Result<u64, MMError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, resource_id FROM mm_public_catalogue
         WHERE origin_server = $1
           AND (host_user_id = $2 OR (kind = 'creator' AND resource_id = $2))",
    )
    .bind(origin)
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut n = 0;
    for (kind, resource_id) in &rows {
        tombstone(pool, origin, kind, resource_id).await?;
        n += 1;
    }
    Ok(n)
}

/// Tombstone a channel and everything in it: broadcasts and recordings.
pub async fn tombstone_room(pool: &PgPool, origin: &str, matrix_room_id: &str) -> Result<(), MMError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, resource_id FROM mm_public_catalogue
         WHERE origin_server = $1 AND (room_id = $2 OR (kind = 'room' AND resource_id = $2))",
    )
    .bind(origin)
    .bind(matrix_room_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    for (kind, resource_id) in &rows {
        tombstone(pool, origin, kind, resource_id).await?;
    }
    Ok(())
}

/// Remove an entry (stream ended, hidden, suspended, unlisted) and
/// record a tombstone so catalogue-sync peers learn of the deletion. A key
/// with no row writes no tombstone: an item that was never catalogued (an
/// unlisted or E2EE stream ending) is not exported as deleted.
pub async fn tombstone(
    pool: &PgPool,
    origin_server: &str,
    kind: &str,
    resource_id: &str,
) -> Result<(), MMError> {
    tombstone_all(pool, origin_server, kind, &[resource_id.to_owned()]).await
}

/// [`tombstone`] for many entries of one kind.
pub async fn tombstone_all(
    pool: &PgPool,
    origin_server: &str,
    kind: &str,
    resource_ids: &[String],
) -> Result<(), MMError> {
    sqlx::query(
        "WITH gone AS (
             DELETE FROM mm_public_catalogue
              WHERE origin_server = $1 AND kind = $2 AND resource_id = ANY($3)
          RETURNING resource_id
         )
         INSERT INTO mm_catalogue_tombstones (origin_server, kind, resource_id)
         SELECT $1, $2, resource_id FROM gone
         ON CONFLICT (origin_server, kind, resource_id)
         DO UPDATE SET deleted_at = now()",
    )
    .bind(origin_server)
    .bind(kind)
    .bind(resource_ids)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Tombstones since a timestamp (catalogue delta, F3).
pub async fn list_tombstones_since(
    pool: &PgPool,
    since: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<(String, String, String)>, MMError> {
    sqlx::query_as::<_, (String, String, String)>(
        "SELECT origin_server, kind, resource_id FROM mm_catalogue_tombstones
         WHERE deleted_at > $1 ORDER BY deleted_at ASC LIMIT $2",
    )
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(db_err)
}

/// A peer's persisted pull cursor (epoch when never pulled).
pub async fn peer_cursor(pool: &PgPool, origin_server: &str) -> Result<DateTime<Utc>, MMError> {
    let row: Option<(DateTime<Utc>,)> =
        sqlx::query_as("SELECT last_seen_at FROM mm_catalogue_peers WHERE origin_server = $1")
            .bind(origin_server)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
    Ok(row
        .map(|r| r.0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch")))
}

pub async fn set_peer_cursor(
    pool: &PgPool,
    origin_server: &str,
    seen_at: DateTime<Utc>,
) -> Result<(), MMError> {
    sqlx::query(
        "INSERT INTO mm_catalogue_peers (origin_server, last_seen_at)
         VALUES ($1, $2)
         ON CONFLICT (origin_server) DO UPDATE
         SET last_seen_at = EXCLUDED.last_seen_at, updated_at = now()",
    )
    .bind(origin_server)
    .bind(seen_at)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Entries changed since `since` (the catalogue sync export). Every row passes
/// `visibility_gate_sql` (`local_origin` is this server's name), in SQL, so peers
/// never receive what our own search would not show (a local live or vod row of
/// an unlisted or E2EE stream, a `provenance = 'feed'` row, a suspended host's
/// row), and the page's last row still advances the peer's cursor. A row hidden
/// when a page is read is not sent later unless it changes again.
pub async fn list_since(
    pool: &PgPool,
    local_origin: &str,
    since: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<CatalogueEntry>, MMError> {
    let sql = format!(
        "SELECT origin_server, kind, resource_id, room_id, host_user_id, title,
                category_slug, tags, language, content_rating, min_tier_level,
                status, thumbnail_hint, viewer_count, provenance, updated_at
         FROM mm_public_catalogue
         WHERE updated_at > $1{gate}
         ORDER BY updated_at ASC
         LIMIT $2",
        gate = visibility_gate_sql("mm_public_catalogue", "$3"),
    );
    sqlx::query_as::<_, CatalogueEntry>(&sql)
        .bind(since)
        .bind(limit)
        .bind(local_origin)
        .fetch_all(pool)
        .await
        .map_err(db_err)
}

/// The query-time visibility gates for a catalogue row, as `AND …` conditions
/// to append to a WHERE clause. Every read whose catalogue rows reach a response
/// (search, trending, discovery) applies them, so the surfaces cannot drift apart:
/// - a suspended host never appears, even before the moderation hook's tombstone
///   lands;
/// - our live and vod rows appear only while their room is a listed channel (its
///   local `kind=room` row exists);
/// - our vod rows only while their recording exists, is `ready` and not hidden,
///   and its stream is discoverable and not E2EE (a missing recording or stream
///   row hides it: fail closed), even before a writer's tombstone lands;
/// - our live rows only while their stream exists, is discoverable and is not
///   E2EE (no stream row: hidden, fail closed). The stream's status is not read:
///   a paused stream stays, and an ended one's live row is the end path's to remove;
/// - our live and vod rows not when they are only for people whom their creator has
///   let in (`monetization_db::only_let_in_sql`): the title is not for others either;
/// - a `provenance = 'feed'` row never (a NULL provenance fails closed): feed
///   events carry no privacy flags, so rows the feed mirror wrote before it
///   stopped writing are never trusted.
///
/// `alias` names the catalogue row in the caller's FROM clause and `origin_param`
/// is the placeholder (e.g. `$3`) bound to this server's name. Both are pasted
/// into the SQL as they are: pass string literals only, never input.
pub fn visibility_gate_sql(alias: &str, origin_param: &str) -> String {
    let (a, o) = (alias, origin_param);
    let vod_only_let_in =
        crate::monetization_db::only_let_in_sql("vg_r.host_user_id", "vg_r.min_tier_level");
    let live_only_let_in = crate::monetization_db::stream_only_let_in_sql("vg_s");
    format!(
        "
           AND NOT EXISTS (
               SELECT 1 FROM mm_user_moderation vg_u
               WHERE vg_u.user_id = {a}.host_user_id AND vg_u.suspended
           )
           AND NOT (
               {a}.origin_server = {o} AND {a}.kind IN ('live', 'vod')
               AND NOT EXISTS (
                   SELECT 1 FROM mm_public_catalogue vg_rc
                   WHERE vg_rc.origin_server = {o} AND vg_rc.kind = 'room'
                     AND vg_rc.resource_id = {a}.room_id
               )
           )
           AND NOT (
               {a}.kind = 'vod' AND {a}.origin_server = {o}
               AND NOT EXISTS (
                   SELECT 1 FROM mm_recordings vg_r
                   JOIN mm_streams vg_rs ON vg_rs.id = vg_r.stream_id
                   WHERE vg_r.id = {a}.resource_id
                     AND vg_r.status = 'ready' AND NOT vg_r.hidden
                     AND vg_rs.discoverable AND NOT vg_rs.e2ee_enabled
                     AND NOT {vod_only_let_in}
               )
           )
           AND NOT (
               {a}.kind = 'live' AND {a}.origin_server = {o}
               AND NOT EXISTS (
                   SELECT 1 FROM mm_streams vg_s
                   WHERE vg_s.id = {a}.resource_id
                     AND vg_s.discoverable AND NOT vg_s.e2ee_enabled
                     AND NOT {live_only_let_in}
               )
           )
           AND COALESCE({a}.provenance, 'feed') <> 'feed'"
    )
}

/// One grouped search over the catalogue (S1). Ordering: exact host
/// hits first, then live before VOD, then text rank + trigram
/// similarity, then recency. `requester` applies block gates in SQL:
/// creators who blocked the requester, and creators the requester (as
/// a creator) blocked, never appear. Mature rows are excluded unless
/// `include_mature`.
///
/// `local_origin` is this server's name. Every row passes
/// `visibility_gate_sql`: query-time gates on top of the writers' own. An
/// empty `query` matches every row the filters and gates let through
/// (category pages browse so).
#[allow(clippy::too_many_arguments)]
pub async fn search(
    pool: &PgPool,
    local_origin: &str,
    query: &str,
    kind: Option<&str>,
    category_slug: Option<&str>,
    tag: Option<&str>,
    language: Option<&str>,
    requester_user_id: &str,
    include_mature: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<CatalogueEntry>, MMError> {
    let sql = format!(
        "SELECT origin_server, kind, resource_id, room_id, host_user_id, title,
                category_slug, tags, language, content_rating, min_tier_level,
                status, thumbnail_hint, viewer_count, provenance, updated_at
         FROM mm_public_catalogue
         WHERE ($2::text IS NULL OR kind = $2)
           AND ($3::text IS NULL OR category_slug = $3)
           AND ($4::text IS NULL OR $4 = ANY(tags))
           AND ($5::text IS NULL OR language = $5)
           AND ($7::bool OR content_rating <> 'mature')
           AND NOT EXISTS (
               SELECT 1 FROM mm_creator_blocks b
               WHERE (b.creator_user_id = host_user_id AND b.blocked_user_id = $6)
                  OR (b.creator_user_id = $6 AND b.blocked_user_id = host_user_id)
           )
           {gate}
           AND (
               $1 = ''
               OR host_user_id = $1
               OR room_id = $1
               OR search_tsv @@ websearch_to_tsquery('simple', NULLIF($1, ''))
               OR title ILIKE '%' || $1 || '%'
               OR host_user_id ILIKE '%' || $1 || '%'
               OR similarity(coalesce(title, ''), $1) > 0.15
               OR similarity(coalesce(host_user_id, ''), $1) > 0.2
               -- Transcript/summary search inside VOD (S5 v1: the
               -- in-row caption summaries; full transcript files are
               -- a storage read and stay out of the index query).
               OR (kind = 'vod' AND EXISTS (
                   SELECT 1 FROM mm_recording_captions cap
                   WHERE cap.recording_id = resource_id
                     AND cap.status = 'ready'
                     AND cap.summary_text ILIKE '%' || $1 || '%'
               ))
           )
         ORDER BY
           (host_user_id = $1) DESC,
           (kind = 'live') DESC,
           ts_rank(search_tsv, websearch_to_tsquery('simple', NULLIF($1, ''))) DESC,
           GREATEST(similarity(coalesce(title, ''), $1),
                    similarity(coalesce(host_user_id, ''), $1)) DESC,
           updated_at DESC
         LIMIT $8 OFFSET $9",
        gate = visibility_gate_sql("mm_public_catalogue", "$10"),
    );
    sqlx::query_as::<_, CatalogueEntry>(&sql)
        .bind(query)
        .bind(kind)
        .bind(category_slug)
        .bind(tag)
        .bind(language)
        .bind(requester_user_id)
        .bind(include_mature)
        .bind(limit)
        .bind(offset)
        .bind(local_origin)
        .fetch_all(pool)
        .await
        .map_err(db_err)
}

/// Record feed impressions (R2). First-party only; never leaves the
/// homeserver. `ranker_id` stamps which strategy produced the page.
pub async fn record_impressions(
    pool: &PgPool,
    user_id: &str,
    surface: &str,
    ranker_id: &str,
    resource_ids: &[String],
) -> Result<(), MMError> {
    for (pos, id) in resource_ids.iter().enumerate() {
        sqlx::query(
            "INSERT INTO mm_feed_impressions (user_id, catalogue_id, surface, rank_position, ranker_id)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(user_id)
        .bind(id)
        .bind(surface)
        .bind(pos as i32)
        .bind(ranker_id)
        .execute(pool)
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// CTR per surface over the last `days` (R2 metric): clicks recorded
/// as interactions against shown resources is approximated in v1 by
/// impression counts; watch-time joins mm_user_interactions views.
pub async fn impression_counts(
    pool: &PgPool,
    days: i64,
) -> Result<Vec<(String, i64)>, MMError> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT surface, COUNT(*) FROM mm_feed_impressions
         WHERE shown_at > now() - make_interval(days => $1)
         GROUP BY surface ORDER BY surface",
    )
    .bind(days as f64)
    .fetch_all(pool)
    .await
    .map_err(db_err)
}

/// Prune raw impressions older than `days` (retention, R-D3).
pub async fn prune_impressions(pool: &PgPool, days: i64) -> Result<u64, MMError> {
    let res = sqlx::query(
        "DELETE FROM mm_feed_impressions WHERE shown_at < now() - make_interval(days => $1)",
    )
    .bind(days as f64)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(res.rows_affected())
}

/// Per-user personalisation preference (R3 opt-out). Default on.
pub async fn get_personalisation(pool: &PgPool, user_id: &str) -> Result<bool, MMError> {
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT personalisation FROM mm_user_discovery_prefs WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    Ok(row.map(|r| r.0).unwrap_or(true))
}

pub async fn set_personalisation(
    pool: &PgPool,
    user_id: &str,
    personalisation: bool,
) -> Result<(), MMError> {
    sqlx::query(
        "INSERT INTO mm_user_discovery_prefs (user_id, personalisation)
         VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE
         SET personalisation = EXCLUDED.personalisation, updated_at = now()",
    )
    .bind(user_id)
    .bind(personalisation)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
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
