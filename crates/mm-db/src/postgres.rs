use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;

use mm_core::error::MMError;
use mm_core::types::{
    ParticipantId, ParticipantRole, PauseReason, RoomId, StreamId, StreamStatus, UserId,
};

use crate::Database;
use crate::models::{
    CaptionTrack, ContentCategory, ContentGate, CreatorBlock, CreatorFollow, CreatorProfile,
    Donation, DonationStatus, FollowRoom, InteractionSummary, MockUser, Participant, Recording,
    RecordingStatus, Room,
    ServerConfigEntry, Stream, StreamSwitches, SubscriptionTier, TrendingEntry, UserInteraction,
};
use crate::models::{Subscription, SubscriptionStatus};

/// PostgreSQL-backed database implementation.
///
/// Replaces both `SqliteDatabase` (core tables) and `PgMonetizationDb`
/// (monetization + discovery tables) with a single unified implementation.
pub struct PgDatabase {
    pool: sqlx::PgPool,
}

impl PgDatabase {
    /// Default pool ceiling when `MM_PG_MAX_CONNS` is unset.
    ///
    /// Matches the previous hardcoded value, so an operator who sets nothing sees no
    /// change in behaviour.
    const DEFAULT_MAX_CONNS: u32 = 20;

    /// Create a new PostgreSQL database connection pool.
    ///
    /// The ceiling is read from `MM_PG_MAX_CONNS`. It was hardcoded at 20, which is both
    /// too low for a busy instance and too high for a small VPS sharing Postgres with
    /// Synapse — and, being invisible, was the last thing an operator would think to
    /// check when connections started queueing.
    pub async fn new(database_url: &str) -> Result<Self, MMError> {
        let max_conns = Self::max_conns_from_env();

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(max_conns)
            .min_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .max_lifetime(std::time::Duration::from_secs(1800))
            .connect(database_url)
            .await
            .map_err(|e| MMError::Database(format!("PostgreSQL connect failed: {e}")))?;

        tracing::info!(max_connections = max_conns, "PostgreSQL pool ready");

        Ok(Self { pool })
    }

    /// Read `MM_PG_MAX_CONNS`, falling back to the default.
    ///
    /// A garbage or zero value logs and falls back rather than failing startup: a typo in
    /// a tuning knob must not be the reason a server refuses to boot.
    fn max_conns_from_env() -> u32 {
        match std::env::var("MM_PG_MAX_CONNS") {
            Err(_) => Self::DEFAULT_MAX_CONNS,
            Ok(raw) => match raw.trim().parse::<u32>() {
                Ok(n) if n > 0 => n,
                _ => {
                    tracing::warn!(
                        value = %raw,
                        default = Self::DEFAULT_MAX_CONNS,
                        "MM_PG_MAX_CONNS is not a positive integer; using the default"
                    );
                    Self::DEFAULT_MAX_CONNS
                }
            },
        }
    }

    /// Construct from an existing pool (e.g. tests that share a pool for
    /// migrations + assertions).
    pub fn from_pool(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }

    /// Expose the underlying PgPool for services that need direct access
    /// (e.g. EntitlementService, TrendingEngine).
    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    /// Run all PostgreSQL migrations (V001-V007).
    pub async fn run_migrations(&self) -> Result<(), MMError> {
        crate::run_pg_migrations(&self.pool)
            .await
            .map_err(|e| MMError::Database(format!("PG migration failed: {e}")))
    }

    /// Re-compute participant_count from the actual number of active
    /// participants and update the stream row.
    async fn sync_participant_count(&self, stream_id: &StreamId) -> Result<(), MMError> {
        let row = sqlx::query(
            "SELECT COUNT(*) as cnt FROM mm_participants WHERE stream_id = $1 AND left_at IS NULL",
        )
        .bind(&stream_id.0)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        let count: i64 = row.try_get("cnt").map_err(db_err)?;

        sqlx::query("UPDATE mm_streams SET participant_count = $1 WHERE id = $2")
            .bind(count as i32)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;

        Ok(())
    }
}

/// Map a `sqlx::Error` to `MMError::Database`.
fn db_err(e: sqlx::Error) -> MMError {
    MMError::Database(format!("{e}"))
}

/// Role enum to its lowercase string representation.
fn role_str(role: ParticipantRole) -> &'static str {
    match role {
        ParticipantRole::Host => "host",
        ParticipantRole::Viewer => "viewer",
    }
}

/// Stream status enum to its lowercase string representation.
fn status_str(status: StreamStatus) -> &'static str {
    match status {
        StreamStatus::Active => "active",
        StreamStatus::Ended => "ended",
    }
}

#[async_trait]
impl Database for PgDatabase {
    // -----------------------------------------------------------------------
    // Migrations
    // -----------------------------------------------------------------------

    async fn migrate(&self) -> Result<(), MMError> {
        self.run_migrations().await
    }

    // -----------------------------------------------------------------------
    // Health
    // -----------------------------------------------------------------------

    async fn health_check(&self) -> Result<(), MMError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|e| MMError::Database(format!("health check failed: {e}")))?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Rooms
    // -----------------------------------------------------------------------

    async fn get_or_create_room(&self, matrix_room_id: &RoomId) -> Result<Room, MMError> {
        let mid = &matrix_room_id.0;

        // Single round-trip: upsert + RETURNING.
        // ON CONFLICT uses a no-op update so RETURNING works for both cases.
        let row = sqlx::query(
            "INSERT INTO mm_rooms (matrix_room_id) VALUES ($1)
             ON CONFLICT (matrix_room_id) DO UPDATE SET matrix_room_id = EXCLUDED.matrix_room_id
             RETURNING *",
        )
        .bind(mid)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        Room::from_pg_row(&row).map_err(db_err)
    }

    async fn get_room(&self, room_id: i64) -> Result<Option<Room>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_rooms WHERE id = $1")
            .bind(room_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Room::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn get_room_by_matrix_id(
        &self,
        matrix_room_id: &RoomId,
    ) -> Result<Option<Room>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_rooms WHERE matrix_room_id = $1")
            .bind(&matrix_room_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Room::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    // -----------------------------------------------------------------------
    // Streams
    // -----------------------------------------------------------------------

    async fn create_stream_with_switches(
        &self,
        room_id: i64,
        host_user_id: &UserId,
        title: Option<&str>,
        media_type: &str,
        sfu_room_id: Option<&str>,
        min_tier_level: Option<i32>,
        media_path: &str,
        switches: StreamSwitches,
    ) -> Result<Stream, MMError> {
        let id = Uuid::new_v4().to_string();

        // Single round-trip with RETURNING.
        let row = sqlx::query(
            "INSERT INTO mm_streams (id, room_id, host_user_id, media_type, title, status, participant_count, sfu_room_id, min_tier_level, media_path, discoverable, allow_lightning_tips)
             VALUES ($1, $2, $3, $4, $5, 'active', 0, $6, $7, $8, $9, $10)
             RETURNING *",
        )
        .bind(&id)
        .bind(room_id)
        .bind(&host_user_id.0)
        .bind(media_type)
        .bind(title)
        .bind(sfu_room_id)
        .bind(min_tier_level)
        .bind(media_path)
        .bind(switches.discoverable)
        .bind(switches.allow_lightning_tips)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        Stream::from_pg_row(&row).map_err(db_err)
    }

    async fn set_stream_state_event_id(
        &self,
        stream_id: &StreamId,
        state_event_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET state_event_id = $1 WHERE id = $2")
            .bind(state_event_id)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_stream_feed_started_event_id(
        &self,
        stream_id: &StreamId,
        feed_started_event_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET feed_started_event_id = $1 WHERE id = $2")
            .bind(feed_started_event_id)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_stream_ended_event_id(
        &self,
        stream_id: &StreamId,
        ended_event_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET ended_event_id = $1 WHERE id = $2")
            .bind(ended_event_id)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_stream_current_state_event_id(
        &self,
        stream_id: &StreamId,
        event_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET current_state_event_id = $1 WHERE id = $2")
            .bind(event_id)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_stream_current_ended_event_id(
        &self,
        stream_id: &StreamId,
        event_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET current_ended_event_id = $1 WHERE id = $2")
            .bind(event_id)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn get_stream_current_event_ids(
        &self,
        stream_id: &StreamId,
    ) -> Result<(Option<String>, Option<String>), MMError> {
        let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT current_state_event_id, current_ended_event_id FROM mm_streams WHERE id = $1",
        )
        .bind(&stream_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.unwrap_or((None, None)))
    }

    async fn get_room_marker(
        &self,
        matrix_room_id: &str,
    ) -> Result<Option<(String, String)>, MMError> {
        sqlx::query_as("SELECT event_id, content_hash FROM mm_room_marker WHERE matrix_room_id = $1")
            .bind(matrix_room_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    async fn set_room_marker(
        &self,
        matrix_room_id: &str,
        event_id: &str,
        content_hash: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_room_marker (matrix_room_id, event_id, content_hash, written_at) VALUES ($1, $2, $3, now()) \
             ON CONFLICT (matrix_room_id) DO UPDATE SET event_id = EXCLUDED.event_id, \
             content_hash = EXCLUDED.content_hash, written_at = now()",
        )
        .bind(matrix_room_id)
        .bind(event_id)
        .bind(content_hash)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_room_marker_pin(&self, matrix_room_id: &str) -> Result<Option<String>, MMError> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT pin_hash FROM mm_room_marker WHERE matrix_room_id = $1")
                .bind(matrix_room_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(row.and_then(|r| r.0))
    }

    async fn set_room_marker_pin(
        &self,
        matrix_room_id: &str,
        pin_hash: &str,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_room_marker SET pin_hash = $2 WHERE matrix_room_id = $1")
            .bind(matrix_room_id)
            .bind(pin_hash)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn record_event_namespace(&self, namespace: &str, profile: &str) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_event_namespace_history (namespace, profile) VALUES ($1, $2) \
             ON CONFLICT (namespace) DO NOTHING",
        )
        .bind(namespace)
        .bind(profile)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn list_event_namespaces(&self) -> Result<Vec<(String, String)>, MMError> {
        sqlx::query_as(
            "SELECT namespace, profile FROM mm_event_namespace_history \
             ORDER BY first_written_at, namespace",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn bump_stream_marker_generation(
        &self,
        stream_id: &StreamId,
    ) -> Result<i32, MMError> {
        let generation: i32 = sqlx::query_scalar(
            "UPDATE mm_streams SET marker_generation = marker_generation + 1 \
             WHERE id = $1 RETURNING marker_generation",
        )
        .bind(&stream_id.0)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(generation)
    }

    async fn get_stream(&self, stream_id: &StreamId) -> Result<Option<Stream>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_streams WHERE id = $1")
            .bind(&stream_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Stream::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn get_active_stream(&self, room_id: i64) -> Result<Option<Stream>, MMError> {
        let maybe_row = sqlx::query(
            "SELECT * FROM mm_streams WHERE room_id = $1 AND status = 'active' ORDER BY started_at DESC LIMIT 1",
        )
        .bind(room_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Stream::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn update_stream_status(
        &self,
        stream_id: &StreamId,
        status: StreamStatus,
    ) -> Result<(), MMError> {
        let status_text = status_str(status);

        if status == StreamStatus::Ended {
            sqlx::query("UPDATE mm_streams SET status = $1, ended_at = now(), \
                 paused_since = NULL, pause_reason = NULL WHERE id = $2")
                .bind(status_text)
                .bind(&stream_id.0)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
        } else {
            sqlx::query("UPDATE mm_streams SET status = $1 WHERE id = $2")
                .bind(status_text)
                .bind(&stream_id.0)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
        }

        Ok(())
    }

    async fn update_stream_metadata(
        &self,
        stream_id: &StreamId,
        category_id: Option<uuid::Uuid>,
        tags: Vec<String>,
        language: Option<String>,
        content_rating: Option<String>,
        discoverable: Option<bool>,
    ) -> Result<bool, MMError> {
        // The switch's previous value comes from a locked read of the row in the same
        // statement (`prev`), so "changed" is exact even when edits overlap.
        if let Some(rating) = &content_rating {
            let updated: Option<(bool, bool)> = sqlx::query_as(
                "UPDATE mm_streams s
                 SET category_id = $1, tags = $2, language = $3, content_rating = $4,
                     discoverable = COALESCE($6, s.discoverable)
                 FROM (SELECT id, discoverable FROM mm_streams WHERE id = $5 FOR UPDATE) prev
                 WHERE s.id = prev.id AND s.rating_forced = FALSE
                 RETURNING prev.discoverable, s.discoverable",
            )
            .bind(category_id)
            .bind(&tags)
            .bind(&language)
            .bind(rating)
            .bind(&stream_id.0)
            .bind(discoverable)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
            if let Some((before, after)) = updated {
                return Ok(before != after);
            }
            // Either the stream is missing, or its rating is forced.
            let exists: Option<(bool,)> =
                sqlx::query_as("SELECT rating_forced FROM mm_streams WHERE id = $1")
                    .bind(&stream_id.0)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(db_err)?;
            return match exists {
                Some((true,)) => Err(MMError::api(
                    mm_core::error::ErrorCode::Forbidden,
                    "content rating is forced by a moderator",
                )),
                Some((false,)) => Ok(false),
                None => Err(MMError::api(
                    mm_core::error::ErrorCode::NotFound,
                    "stream not found",
                )),
            };
        }
        let updated: Option<(bool, bool)> = sqlx::query_as(
            "UPDATE mm_streams s SET category_id = $1, tags = $2, language = $3,
                 discoverable = COALESCE($5, s.discoverable)
             FROM (SELECT id, discoverable FROM mm_streams WHERE id = $4 FOR UPDATE) prev
             WHERE s.id = prev.id
             RETURNING prev.discoverable, s.discoverable",
        )
        .bind(category_id)
        .bind(&tags)
        .bind(&language)
        .bind(&stream_id.0)
        .bind(discoverable)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(updated.is_some_and(|(before, after)| before != after))
    }

    async fn force_stream_rating(
        &self,
        stream_id: &StreamId,
        content_rating: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_streams SET content_rating = $1, rating_forced = TRUE WHERE id = $2",
        )
        .bind(content_rating)
        .bind(&stream_id.0)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_stream_title(
        &self,
        stream_id: &StreamId,
        title: Option<&str>,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_streams SET title = $1 WHERE id = $2")
            .bind(title)
            .bind(&stream_id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn list_streams(&self, room_id: i64, limit: u32) -> Result<Vec<Stream>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_streams WHERE room_id = $1 ORDER BY started_at DESC LIMIT $2",
        )
        .bind(room_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Stream::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn end_stream_if_active(&self, stream_id: &StreamId) -> Result<bool, MMError> {
        let result = sqlx::query(
            "UPDATE mm_streams SET status = 'ended', ended_at = now(), \
             paused_since = NULL, pause_reason = NULL \
             WHERE id = $1 AND status = 'active'",
        )
        .bind(&stream_id.0)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn mark_stream_paused(
        &self,
        stream_id: &StreamId,
        reason: PauseReason,
        since: DateTime<Utc>,
    ) -> Result<bool, MMError> {
        let result = sqlx::query(
            "UPDATE mm_streams SET paused_since = $2, pause_reason = $3 \
             WHERE id = $1 AND status = 'active' AND paused_since IS NULL",
        )
        .bind(&stream_id.0)
        .bind(since)
        .bind(reason.as_str())
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn clear_stream_pause(
        &self,
        stream_id: &StreamId,
    ) -> Result<Option<DateTime<Utc>>, MMError> {
        // The CTE locks the row and reads the old value; RETURNING of the UPDATE alone
        // would only show the new (NULL) one.
        let row: Option<(Option<DateTime<Utc>>,)> = sqlx::query_as(
            "WITH old AS (SELECT id, paused_since FROM mm_streams \
                           WHERE id = $1 AND paused_since IS NOT NULL FOR UPDATE) \
             UPDATE mm_streams s SET paused_since = NULL, pause_reason = NULL \
               FROM old WHERE s.id = old.id \
             RETURNING old.paused_since",
        )
        .bind(&stream_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|(t,)| t))
    }

    async fn list_paused_streams(&self, limit: u32) -> Result<Vec<Stream>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_streams WHERE status = 'active' AND paused_since IS NOT NULL \
             ORDER BY paused_since ASC LIMIT $1",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Stream::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn list_all_active_streams(&self, limit: u32) -> Result<Vec<Stream>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_streams WHERE status = 'active' ORDER BY started_at DESC LIMIT $1",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Stream::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn list_active_streams_visible_to(
        &self,
        user_id: &UserId,
        joined_matrix_room_ids: &[String],
        limit: u32,
    ) -> Result<Vec<(Stream, String)>, MMError> {
        let rows = sqlx::query(
            "SELECT s.*, r.matrix_room_id FROM mm_streams s \
             JOIN mm_rooms r ON r.id = s.room_id \
             WHERE s.status = 'active' \
               AND (s.host_user_id = $1 OR r.matrix_room_id = ANY($2)) \
             ORDER BY (s.host_user_id = $1) DESC, s.started_at DESC \
             LIMIT $3",
        )
        .bind(&user_id.0)
        .bind(joined_matrix_room_ids)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| {
                let stream = Stream::from_pg_row(r).map_err(db_err)?;
                let matrix_room_id: String = r.try_get("matrix_room_id").map_err(db_err)?;
                Ok((stream, matrix_room_id))
            })
            .collect()
    }

    // -----------------------------------------------------------------------
    // E2EE keys
    // -----------------------------------------------------------------------

    async fn set_stream_e2ee_key(
        &self,
        stream_id: &str,
        key_id: &str,
        key_generation: u32,
        key_b64: &str,
        algorithm: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_streams
               SET e2ee_enabled = true,
                   e2ee_algorithm = $1,
                   e2ee_key_id = $2,
                   e2ee_key_generation = $3,
                   e2ee_key_b64 = $4
             WHERE id = $5",
        )
        .bind(algorithm)
        .bind(key_id)
        .bind(key_generation as i32)
        .bind(key_b64)
        .bind(stream_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "INSERT INTO mm_e2ee_key_history
               (stream_id, generation, key_id, key_b64, algorithm)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (stream_id, generation) DO UPDATE
               SET key_id = EXCLUDED.key_id,
                   key_b64 = EXCLUDED.key_b64,
                   algorithm = EXCLUDED.algorithm",
        )
        .bind(stream_id)
        .bind(key_generation as i32)
        .bind(key_id)
        .bind(key_b64)
        .bind(algorithm)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(())
    }

    async fn get_stream_e2ee_key(
        &self,
        stream_id: &str,
    ) -> Result<Option<(String, u32, String, String)>, MMError> {
        let maybe_row = sqlx::query(
            "SELECT e2ee_key_id, e2ee_key_generation, e2ee_key_b64, e2ee_algorithm
               FROM mm_streams
              WHERE id = $1 AND e2ee_enabled = true",
        )
        .bind(stream_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;

        let Some(row) = maybe_row else {
            return Ok(None);
        };

        let key_id: Option<String> = row.try_get("e2ee_key_id").map_err(db_err)?;
        let key_generation: Option<i32> = row.try_get("e2ee_key_generation").map_err(db_err)?;
        let key_b64: Option<String> = row.try_get("e2ee_key_b64").map_err(db_err)?;
        let algorithm: Option<String> = row.try_get("e2ee_algorithm").map_err(db_err)?;

        match (key_id, key_generation, key_b64, algorithm) {
            (Some(kid), Some(gen_), Some(kb64), Some(alg)) => {
                Ok(Some((kid, gen_ as u32, kb64, alg)))
            }
            _ => Ok(None),
        }
    }

    async fn rotate_stream_e2ee_key(
        &self,
        stream_id: &str,
        new_key_id: &str,
        new_generation: u32,
        new_key_b64: &str,
        algorithm: &str,
    ) -> Result<(), MMError> {
        self.set_stream_e2ee_key(
            stream_id,
            new_key_id,
            new_generation,
            new_key_b64,
            algorithm,
        )
        .await
    }

    // -----------------------------------------------------------------------
    // Participants
    // -----------------------------------------------------------------------

    async fn add_participant(
        &self,
        stream_id: &StreamId,
        user_id: &UserId,
        role: ParticipantRole,
        sfu_participant_id: Option<&str>,
    ) -> Result<Participant, MMError> {
        let id = Uuid::new_v4().to_string();
        let role_text = role_str(role);

        // ON CONFLICT: update the existing row (rejoin scenario).
        // Single round-trip with RETURNING.
        let row = sqlx::query(
            "INSERT INTO mm_participants (id, stream_id, user_id, role, sfu_participant_id)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT(stream_id, user_id) DO UPDATE SET
               role = EXCLUDED.role,
               sfu_participant_id = EXCLUDED.sfu_participant_id,
               joined_at = now(),
               left_at = NULL
             RETURNING *",
        )
        .bind(&id)
        .bind(&stream_id.0)
        .bind(&user_id.0)
        .bind(role_text)
        .bind(sfu_participant_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        // Sync participant count.
        self.sync_participant_count(stream_id).await?;

        Participant::from_pg_row(&row).map_err(db_err)
    }

    async fn remove_participant(
        &self,
        stream_id: &StreamId,
        participant_id: &ParticipantId,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_participants SET left_at = now() WHERE stream_id = $1 AND id = $2 AND left_at IS NULL",
        )
        .bind(&stream_id.0)
        .bind(&participant_id.0)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        // Sync the participant count.
        self.sync_participant_count(stream_id).await?;

        Ok(())
    }

    async fn list_participants(&self, stream_id: &StreamId) -> Result<Vec<Participant>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_participants WHERE stream_id = $1 AND left_at IS NULL ORDER BY joined_at ASC",
        )
        .bind(&stream_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Participant::from_pg_row(r).map_err(db_err))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Recordings
    // -----------------------------------------------------------------------

    async fn create_recording(&self, recording: &Recording) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_recordings (
                id, stream_id, room_id, host_user_id, status, media_type,
                storage_key, storage_backend, mxc_url, cdn_url, duration_ms,
                size_bytes, mime_type, sha256, title, egress_id, created_at, completed_at,
                min_tier_level
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                $7, $8, $9, $10, $11,
                $12, $13, $14, $15, $16, $17, $18,
                $19
             )",
        )
        .bind(&recording.id)
        .bind(&recording.stream_id)
        .bind(recording.room_id)
        .bind(&recording.host_user_id)
        .bind(&recording.status)
        .bind(&recording.media_type)
        .bind(&recording.storage_key)
        .bind(&recording.storage_backend)
        .bind(&recording.mxc_url)
        .bind(&recording.cdn_url)
        .bind(recording.duration_ms)
        .bind(recording.size_bytes)
        .bind(&recording.mime_type)
        .bind(&recording.sha256)
        .bind(&recording.title)
        .bind(&recording.egress_id)
        .bind(recording.created_at)
        .bind(recording.completed_at)
        .bind(recording.min_tier_level)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(())
    }

    async fn get_recording(&self, recording_id: &str) -> Result<Option<Recording>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_recordings WHERE id = $1 AND hidden = false")
            .bind(recording_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Recording::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn get_recordings_for_stream(&self, stream_id: &str) -> Result<Vec<Recording>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_recordings WHERE stream_id = $1 ORDER BY created_at DESC LIMIT 100",
        )
        .bind(stream_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn get_recordings_for_room(&self, room_id: i64) -> Result<Vec<Recording>, MMError> {
        let rows = sqlx::query(
            "SELECT * FROM mm_recordings WHERE room_id = $1 AND hidden = false ORDER BY created_at DESC LIMIT 100",
        )
        .bind(room_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn get_ready_caption_tracks(
        &self,
        recording_ids: &[String],
    ) -> Result<Vec<CaptionTrack>, MMError> {
        if recording_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT recording_id, lang, kind, status, storage_key, summary_text \
             FROM mm_recording_captions \
             WHERE recording_id = ANY($1) AND status = 'ready' AND storage_key IS NOT NULL",
        )
        .bind(recording_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| {
                Ok(CaptionTrack {
                    recording_id: r.try_get("recording_id")?,
                    lang: r.try_get("lang")?,
                    kind: r.try_get("kind")?,
                    status: r.try_get("status")?,
                    storage_key: r.try_get("storage_key")?,
                    summary_text: r.try_get("summary_text")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(db_err)
    }

    async fn update_recording_status(
        &self,
        recording_id: &str,
        status: RecordingStatus,
    ) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_recordings SET status = $1 WHERE id = $2")
            .bind(status.as_str())
            .bind(recording_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn update_recording_completed(
        &self,
        recording_id: &str,
        duration_ms: i64,
        size_bytes: i64,
        sha256: &str,
        mxc_url: Option<&str>,
        cdn_url: Option<&str>,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_recordings
               SET status = 'ready',
                   duration_ms = $1,
                   size_bytes = $2,
                   sha256 = $3,
                   mxc_url = $4,
                   cdn_url = $5,
                   completed_at = now()
             WHERE id = $6",
        )
        .bind(duration_ms)
        .bind(size_bytes)
        .bind(sha256)
        .bind(mxc_url)
        .bind(cdn_url)
        .bind(recording_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn delete_recording(&self, recording_id: &str) -> Result<(), MMError> {
        sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
            .bind(recording_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn list_recordings(
        &self,
        limit: i64,
        before_id: Option<&str>,
    ) -> Result<Vec<Recording>, MMError> {
        let rows = match before_id {
            Some(before) => sqlx::query(
                "SELECT * FROM mm_recordings
                       WHERE created_at < (SELECT created_at FROM mm_recordings WHERE id = $1)
                       ORDER BY created_at DESC
                       LIMIT $2",
            )
            .bind(before)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query("SELECT * FROM mm_recordings ORDER BY created_at DESC LIMIT $1")
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?,
        };

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn get_recording_by_egress_id(
        &self,
        egress_id: &str,
    ) -> Result<Option<Recording>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_recordings WHERE egress_id = $1")
            .bind(egress_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(Recording::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn list_room_recordings(
        &self,
        room_id: i64,
        limit: u32,
        before_id: Option<&str>,
        hosted_by: Option<&str>,
    ) -> Result<Vec<Recording>, MMError> {
        let rows = match before_id {
            Some(before) => sqlx::query(
                "SELECT * FROM mm_recordings
                   WHERE room_id = $1
                     AND status = 'ready'
                     AND hidden = false
                     AND created_at < (SELECT created_at FROM mm_recordings WHERE id = $2)
                     AND ($4 IS NULL OR host_user_id = $4)
                   ORDER BY created_at DESC
                   LIMIT $3",
            )
            .bind(room_id)
            .bind(before)
            .bind(limit as i64)
            .bind(hosted_by)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query(
                "SELECT * FROM mm_recordings
                   WHERE room_id = $1 AND status = 'ready' AND hidden = false
                     AND ($3 IS NULL OR host_user_id = $3)
                   ORDER BY created_at DESC
                   LIMIT $2",
            )
            .bind(room_id)
            .bind(limit as i64)
            .bind(hosted_by)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn list_all_recordings(
        &self,
        limit: u32,
        status_filter: Option<&str>,
    ) -> Result<Vec<Recording>, MMError> {
        let rows = match status_filter {
            Some(status) => sqlx::query(
                "SELECT * FROM mm_recordings
                   WHERE status = $1
                   ORDER BY created_at DESC
                   LIMIT $2",
            )
            .bind(status)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query(
                "SELECT * FROM mm_recordings
                   ORDER BY created_at DESC
                   LIMIT $1",
            )
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn recordings_older_than(
        &self,
        older_than_rfc3339: &str,
    ) -> Result<Vec<Recording>, MMError> {
        // Parse the RFC 3339 string into a proper TIMESTAMPTZ for PG comparison.
        let cutoff: DateTime<Utc> = older_than_rfc3339.parse().unwrap_or(DateTime::UNIX_EPOCH);

        let rows = sqlx::query(
            "SELECT * FROM mm_recordings
               WHERE created_at < $1 AND status != 'deleted'
               ORDER BY created_at ASC
               LIMIT 1000",
        )
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        rows.iter()
            .map(|r| Recording::from_pg_row(r).map_err(db_err))
            .collect()
    }

    async fn set_recording_hidden(&self, recording_id: &str, hidden: bool) -> Result<bool, MMError> {
        let now = hidden.then(chrono::Utc::now);
        let res = sqlx::query("UPDATE mm_recordings SET hidden = $1, hidden_at = $2 WHERE id = $3")
            .bind(hidden)
            .bind(now)
            .bind(recording_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    // -----------------------------------------------------------------------
    // Server Config
    // -----------------------------------------------------------------------

    async fn get_config(&self, key: &str) -> Result<Option<ServerConfigEntry>, MMError> {
        let maybe_row = sqlx::query("SELECT * FROM mm_server_config WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

        match maybe_row {
            Some(row) => Ok(Some(ServerConfigEntry::from_pg_row(&row).map_err(db_err)?)),
            None => Ok(None),
        }
    }

    async fn set_config(&self, key: &str, value: &str) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_server_config (key, value, updated_at)
             VALUES ($1, $2, now())
             ON CONFLICT(key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Monetization: Creator Profiles
    // -----------------------------------------------------------------------

    async fn get_creator_profile(&self, user_id: &str) -> Result<Option<CreatorProfile>, MMError> {
        sqlx::query_as::<_, CreatorProfile>(
            "SELECT id, user_id, display_name, stripe_account_id, onboarding_complete,
                    platform_fee_pct::float8, lightning_address, created_at, updated_at
             FROM mm_creator_profiles WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn create_creator_profile(
        &self,
        user_id: &str,
        display_name: &str,
        platform_fee_pct: f64,
    ) -> Result<CreatorProfile, MMError> {
        sqlx::query_as::<_, CreatorProfile>(
            "INSERT INTO mm_creator_profiles (user_id, display_name, platform_fee_pct)
             VALUES ($1, $2, $3)
             ON CONFLICT (user_id) DO UPDATE SET display_name = EXCLUDED.display_name
             RETURNING id, user_id, display_name, stripe_account_id, onboarding_complete,
                       platform_fee_pct::float8, lightning_address, created_at, updated_at",
        )
        .bind(user_id)
        .bind(display_name)
        .bind(platform_fee_pct)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn set_creator_stripe_account(
        &self,
        user_id: &str,
        stripe_account_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_creator_profiles SET stripe_account_id = $1, updated_at = now()
             WHERE user_id = $2",
        )
        .bind(stripe_account_id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn set_creator_onboarding_complete(
        &self,
        stripe_account_id: &str,
        complete: bool,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_creator_profiles SET onboarding_complete = $1, updated_at = now()
             WHERE stripe_account_id = $2",
        )
        .bind(complete)
        .bind(stripe_account_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn set_creator_lightning_address(
        &self,
        user_id: &str,
        lightning_address: Option<&str>,
    ) -> Result<Option<CreatorProfile>, MMError> {
        sqlx::query_as::<_, CreatorProfile>(
            "UPDATE mm_creator_profiles
             SET lightning_address = $1, updated_at = now()
             WHERE user_id = $2
             RETURNING id, user_id, display_name, stripe_account_id, onboarding_complete,
                       platform_fee_pct::float8, lightning_address, created_at, updated_at",
        )
        .bind(lightning_address)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    // -----------------------------------------------------------------------
    // Monetization: Donations
    // -----------------------------------------------------------------------

    async fn create_donation(&self, donation: &Donation) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_donations
                (id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                 currency, message, tier, pin_duration_secs, stripe_session_id,
                 status, idempotency_key, bolt11, payment_hash, is_mock)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(donation.id)
        .bind(&donation.stream_id)
        .bind(&donation.donor_user_id)
        .bind(&donation.recipient_user_id)
        .bind(donation.amount_cents)
        .bind(&donation.currency)
        .bind(&donation.message)
        .bind(&donation.tier)
        .bind(donation.pin_duration_secs)
        .bind(&donation.stripe_session_id)
        .bind(&donation.status)
        .bind(&donation.idempotency_key)
        .bind(&donation.bolt11)
        .bind(&donation.payment_hash)
        .bind(donation.is_mock)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_donation(&self, donation_id: uuid::Uuid) -> Result<Option<Donation>, MMError> {
        sqlx::query_as::<_, Donation>(
            "SELECT id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                    currency, message, tier, pin_duration_secs, stripe_session_id,
                    stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock
             FROM mm_donations WHERE id = $1",
        )
        .bind(donation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    // DESIGN(L6): See MonetizationDb::update_donation_status doc comment for
    // rationale on using stripe_session_id as the lookup key.
    async fn update_donation_status(
        &self,
        stripe_session_id: &str,
        status: DonationStatus,
        payment_intent_id: Option<&str>,
    ) -> Result<Option<Donation>, MMError> {
        sqlx::query_as::<_, Donation>(
            "UPDATE mm_donations
             SET status = $1, stripe_payment_intent_id = COALESCE($2, stripe_payment_intent_id)
             WHERE stripe_session_id = $3
             RETURNING id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                       currency, message, tier, pin_duration_secs, stripe_session_id,
                       stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock",
        )
        .bind(status.as_str())
        .bind(payment_intent_id)
        .bind(stripe_session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_donation_feed(
        &self,
        stream_id: &str,
        limit: i64,
        after: Option<DateTime<Utc>>,
    ) -> Result<Vec<Donation>, MMError> {
        let query = if let Some(after_ts) = after {
            sqlx::query_as::<_, Donation>(
                "SELECT id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                        currency, message, tier, pin_duration_secs, stripe_session_id,
                        stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock
                 FROM mm_donations
                 WHERE stream_id = $1 AND status = 'succeeded' AND created_at > $2
                 ORDER BY created_at DESC LIMIT $3",
            )
            .bind(stream_id)
            .bind(after_ts)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query_as::<_, Donation>(
                "SELECT id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                        currency, message, tier, pin_duration_secs, stripe_session_id,
                        stripe_payment_intent_id, status, idempotency_key, created_at, bolt11, payment_hash, is_mock
                 FROM mm_donations
                 WHERE stream_id = $1 AND status = 'succeeded'
                 ORDER BY created_at DESC LIMIT $2",
            )
            .bind(stream_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        };
        query.map_err(db_err)
    }

    async fn record_webhook_event(
        &self,
        stripe_event_id: &str,
        event_type: &str,
    ) -> Result<bool, MMError> {
        // Use a transaction with an advisory lock to prevent race conditions.
        // pg_advisory_xact_lock serializes all concurrent processing of the
        // same event_id -- subsequent callers block until the first commits.
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(stripe_event_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        let result = sqlx::query(
            "INSERT INTO mm_webhook_log (stripe_event_id, event_type)
             VALUES ($1, $2)
             ON CONFLICT (stripe_event_id) DO NOTHING",
        )
        .bind(stripe_event_id)
        .bind(event_type)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    // -----------------------------------------------------------------------
    // Monetization: Subscription Tiers
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    async fn create_tier(
        &self,
        creator_user_id: &str,
        name: &str,
        price_cents: i64,
        tier_level: i32,
        description: Option<&str>,
        perks_json: Option<&serde_json::Value>,
        badge_url: Option<&str>,
    ) -> Result<SubscriptionTier, MMError> {
        let default_perks = serde_json::Value::Array(vec![]);
        let perks = perks_json.unwrap_or(&default_perks);
        sqlx::query_as::<_, SubscriptionTier>(
            "INSERT INTO mm_subscription_tiers
                (creator_user_id, name, price_cents, tier_level, description, perks_json, badge_url)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             RETURNING id, creator_user_id, room_id, name, description, price_cents, currency,
                       tier_level, perks_json, badge_url, is_active, stripe_price_id,
                       permissions, created_at, updated_at",
        )
        .bind(creator_user_id)
        .bind(name)
        .bind(price_cents)
        .bind(tier_level)
        .bind(description)
        .bind(perks)
        .bind(badge_url)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_tier(&self, id: uuid::Uuid) -> Result<Option<SubscriptionTier>, MMError> {
        sqlx::query_as::<_, SubscriptionTier>(
            "SELECT id, creator_user_id, room_id, name, description, price_cents, currency,
                    tier_level, perks_json, badge_url, is_active, stripe_price_id,
                    permissions, created_at, updated_at
             FROM mm_subscription_tiers WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_creator_tiers(
        &self,
        creator_user_id: &str,
    ) -> Result<Vec<SubscriptionTier>, MMError> {
        sqlx::query_as::<_, SubscriptionTier>(
            "SELECT id, creator_user_id, room_id, name, description, price_cents, currency,
                    tier_level, perks_json, badge_url, is_active, stripe_price_id,
                    permissions, created_at, updated_at
             FROM mm_subscription_tiers
             WHERE creator_user_id = $1
             ORDER BY tier_level ASC",
        )
        .bind(creator_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn create_subscription_tier(
        &self,
        creator_user_id: &str,
        room_id: Option<&str>,
        tier_level: i32,
        name: &str,
        price_cents: i64,
        perks_json: Option<&serde_json::Value>,
        description: Option<&str>,
        badge_url: Option<&str>,
    ) -> Result<SubscriptionTier, MMError> {
        let default_perks = serde_json::Value::Array(vec![]);
        let perks = perks_json.unwrap_or(&default_perks);
        sqlx::query_as::<_, SubscriptionTier>(
            "INSERT INTO mm_subscription_tiers
                (creator_user_id, room_id, name, price_cents, tier_level, description,
                 perks_json, badge_url)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             RETURNING id, creator_user_id, room_id, name, description, price_cents, currency,
                       tier_level, perks_json, badge_url, is_active, stripe_price_id,
                       permissions, created_at, updated_at",
        )
        .bind(creator_user_id)
        .bind(room_id)
        .bind(name)
        .bind(price_cents)
        .bind(tier_level)
        .bind(description)
        .bind(perks)
        .bind(badge_url)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn list_tiers_for_room(
        &self,
        creator_user_id: &str,
        room_id: Option<&str>,
    ) -> Result<Vec<SubscriptionTier>, MMError> {
        // Room-specific tiers fully override the creator-default ladder for
        // that room. If none exist for (creator, room), fall back to the
        // creator-default ladder (room_id IS NULL). When room_id is None the
        // caller wants the default ladder directly, so EXISTS is false and we
        // take the fallback branch.
        let has_room_specific: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM mm_subscription_tiers
                 WHERE creator_user_id = $1 AND room_id IS NOT DISTINCT FROM $2
                   AND room_id IS NOT NULL AND is_active = true
             )",
        )
        .bind(creator_user_id)
        .bind(room_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        let rows = if has_room_specific {
            sqlx::query_as::<_, SubscriptionTier>(
                "SELECT id, creator_user_id, room_id, name, description, price_cents, currency,
                        tier_level, perks_json, badge_url, is_active, stripe_price_id,
                        permissions, created_at, updated_at
                 FROM mm_subscription_tiers
                 WHERE creator_user_id = $1 AND room_id IS NOT DISTINCT FROM $2
                   AND is_active = true
                 ORDER BY tier_level ASC",
            )
            .bind(creator_user_id)
            .bind(room_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query_as::<_, SubscriptionTier>(
                "SELECT id, creator_user_id, room_id, name, description, price_cents, currency,
                        tier_level, perks_json, badge_url, is_active, stripe_price_id,
                        permissions, created_at, updated_at
                 FROM mm_subscription_tiers
                 WHERE creator_user_id = $1 AND room_id IS NULL AND is_active = true
                 ORDER BY tier_level ASC",
            )
            .bind(creator_user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?
        };
        Ok(rows)
    }

    async fn delete_subscription_tier(&self, tier_id: uuid::Uuid) -> Result<(), MMError> {
        sqlx::query("DELETE FROM mm_subscription_tiers WHERE id = $1")
            .bind(tier_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn ensure_spectator_tier(
        &self,
        creator_user_id: &str,
        room_id: &str,
    ) -> Result<(), MMError> {
        // The unique index from V025 is a *partial* expression index
        // (creator_user_id, COALESCE(room_id,''), tier_level) WHERE
        // creator_user_id IS NOT NULL, which makes ON CONFLICT inference
        // brittle. Use an idempotent NOT EXISTS guard instead; a rare
        // concurrent double-insert surfaces as a unique violation, which we
        // treat as success (the row now exists either way).
        let perms = serde_json::to_value(mm_core::permissions::TierPermissions::spectator_default())
            .map_err(|e| MMError::Database(e.to_string()))?;
        let res = sqlx::query(
            "INSERT INTO mm_subscription_tiers
                (creator_user_id, room_id, tier_level, name, price_cents, currency,
                 perks_json, permissions, is_active)
             SELECT $1, $2, 0, 'Spectator', 0, 'usd', '[]'::jsonb, $3, true
             WHERE NOT EXISTS (
                 SELECT 1 FROM mm_subscription_tiers
                 WHERE creator_user_id = $1
                   AND COALESCE(room_id, '') = $2
                   AND tier_level = 0
             )",
        )
        .bind(creator_user_id)
        .bind(room_id)
        .bind(perms)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            // Unique-violation from a concurrent insert: the row exists now.
            Err(sqlx::Error::Database(ref dbe)) if dbe.code().as_deref() == Some("23505") => Ok(()),
            Err(e) => Err(db_err(e)),
        }
    }

    async fn update_tier(
        &self,
        id: uuid::Uuid,
        name: Option<&str>,
        description: Option<&str>,
        perks_json: Option<&serde_json::Value>,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_subscription_tiers
             SET name = COALESCE($1, name),
                 description = COALESCE($2, description),
                 perks_json = COALESCE($3, perks_json),
                 updated_at = now()
             WHERE id = $4",
        )
        .bind(name)
        .bind(description)
        .bind(perks_json)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn deactivate_tier(&self, id: uuid::Uuid) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_subscription_tiers SET is_active = false, updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Monetization: Subscriptions
    // -----------------------------------------------------------------------

    async fn create_subscription(
        &self,
        subscriber_user_id: &str,
        creator_user_id: &str,
        tier_id: uuid::Uuid,
        stripe_subscription_id: Option<&str>,
        current_period_end: DateTime<Utc>,
    ) -> Result<Subscription, MMError> {
        // H5 fix: Use ON CONFLICT to handle race where two concurrent subscribe
        // requests for the same (subscriber, creator) pair would otherwise cause
        // a unique constraint violation (500 error). Instead, gracefully upsert.
        sqlx::query_as::<_, Subscription>(
            "INSERT INTO mm_subscriptions
                (subscriber_user_id, creator_user_id, tier_id, stripe_subscription_id,
                 current_period_end)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (subscriber_user_id, creator_user_id, COALESCE(room_id, ''))
             DO UPDATE SET tier_id = EXCLUDED.tier_id,
                           status = 'active',
                           stripe_subscription_id = EXCLUDED.stripe_subscription_id,
                           current_period_end = EXCLUDED.current_period_end,
                           updated_at = now()
             RETURNING id, subscriber_user_id, creator_user_id, room_id, tier_id, status,
                       stripe_subscription_id, current_period_end, cancelled_at,
                       created_at, updated_at, is_mock",
        )
        .bind(subscriber_user_id)
        .bind(creator_user_id)
        .bind(tier_id)
        .bind(stripe_subscription_id)
        .bind(current_period_end)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_subscription(
        &self,
        subscriber_user_id: &str,
        creator_user_id: &str,
    ) -> Result<Option<Subscription>, MMError> {
        sqlx::query_as::<_, Subscription>(
            "SELECT id, subscriber_user_id, creator_user_id, room_id, tier_id, status,
                    stripe_subscription_id, current_period_end, cancelled_at,
                    created_at, updated_at, is_mock
             FROM mm_subscriptions
             WHERE subscriber_user_id = $1 AND creator_user_id = $2",
        )
        .bind(subscriber_user_id)
        .bind(creator_user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn update_subscription_status(
        &self,
        id: uuid::Uuid,
        status: SubscriptionStatus,
    ) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_subscriptions SET status = $1, updated_at = now()
             WHERE id = $2",
        )
        .bind(status.as_str())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn cancel_subscription(&self, id: uuid::Uuid) -> Result<(), MMError> {
        sqlx::query(
            "UPDATE mm_subscriptions
             SET status = 'cancelled', cancelled_at = now(), updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_user_subscriptions(
        &self,
        subscriber_user_id: &str,
    ) -> Result<Vec<Subscription>, MMError> {
        sqlx::query_as::<_, Subscription>(
            "SELECT id, subscriber_user_id, creator_user_id, room_id, tier_id, status,
                    stripe_subscription_id, current_period_end, cancelled_at,
                    created_at, updated_at, is_mock
             FROM mm_subscriptions
             WHERE subscriber_user_id = $1
             ORDER BY created_at DESC
             LIMIT 200",
        )
        .bind(subscriber_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    // -----------------------------------------------------------------------
    // Monetization: Content Gates
    // -----------------------------------------------------------------------

    async fn create_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
        creator_user_id: &str,
        min_tier_level: i32,
        preview_seconds: i32,
    ) -> Result<ContentGate, MMError> {
        sqlx::query_as::<_, ContentGate>(
            "INSERT INTO mm_content_gates
                (content_type, content_id, creator_user_id, min_tier_level, preview_seconds)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (content_type, content_id) DO UPDATE
                SET min_tier_level = EXCLUDED.min_tier_level,
                    preview_seconds = EXCLUDED.preview_seconds
             RETURNING id, content_type, content_id, creator_user_id, min_tier_level,
                       preview_seconds, created_at",
        )
        .bind(content_type)
        .bind(content_id)
        .bind(creator_user_id)
        .bind(min_tier_level)
        .bind(preview_seconds)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
    ) -> Result<Option<ContentGate>, MMError> {
        sqlx::query_as::<_, ContentGate>(
            "SELECT id, content_type, content_id, creator_user_id, min_tier_level,
                    preview_seconds, created_at
             FROM mm_content_gates
             WHERE content_type = $1 AND content_id = $2",
        )
        .bind(content_type)
        .bind(content_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn delete_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "DELETE FROM mm_content_gates
             WHERE content_type = $1 AND content_id = $2",
        )
        .bind(content_type)
        .bind(content_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Discovery & Recommendations
    // -----------------------------------------------------------------------

    async fn record_interaction(
        &self,
        user_id: &str,
        stream_id: &str,
        action_type: &str,
        view_duration: Option<i32>,
    ) -> Result<UserInteraction, MMError> {
        // Idempotent: repeat taps (or like off/on toggles, which re-POST)
        // must not inflate counts. The V046 unique key enforces one row
        // per (user, stream, action); a conflict returns the existing row.
        sqlx::query(
            "INSERT INTO mm_user_interactions (user_id, stream_id, action_type, view_duration_secs)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (user_id, stream_id, action_type) DO NOTHING",
        )
        .bind(user_id)
        .bind(stream_id)
        .bind(action_type)
        .bind(view_duration)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        sqlx::query_as::<_, UserInteraction>(
            "SELECT id, user_id, stream_id, action_type, view_duration_secs, created_at
             FROM mm_user_interactions
             WHERE user_id = $1 AND stream_id = $2 AND action_type = $3",
        )
        .bind(user_id)
        .bind(stream_id)
        .bind(action_type)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn interaction_summary(
        &self,
        user_id: &str,
        stream_id: &str,
    ) -> Result<InteractionSummary, MMError> {
        let counts = sqlx::query(
            "SELECT action_type, COUNT(*) AS n FROM mm_user_interactions
             WHERE stream_id = $1 GROUP BY action_type",
        )
        .bind(stream_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut summary = InteractionSummary::default();
        for row in counts {
            use sqlx::Row;
            let action: String = row.try_get("action_type").map_err(db_err)?;
            let n: i64 = row.try_get("n").map_err(db_err)?;
            match action.as_str() {
                "view" => summary.views = n,
                "like" => summary.likes = n,
                "share" => summary.shares = n,
                _ => {}
            }
        }
        summary.liked_by_me = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM mm_user_interactions
             WHERE user_id = $1 AND stream_id = $2 AND action_type = 'like')",
        )
        .bind(user_id)
        .bind(stream_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(summary)
    }

    /// V047 sandbox: true only for an explicitly enabled row.
    async fn mock_payments_enabled(&self, user_id: &str) -> Result<bool, MMError> {
        sqlx::query_scalar::<_, bool>(
            "SELECT COALESCE((SELECT enabled FROM mm_mock_users WHERE user_id = $1), FALSE)",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn mock_auto_settle(&self, user_id: &str) -> Result<bool, MMError> {
        sqlx::query_scalar::<_, bool>(
            "SELECT COALESCE((SELECT auto_settle FROM mm_mock_users WHERE user_id = $1 AND enabled), FALSE)",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn set_mock_payments(
        &self,
        user_id: &str,
        enabled: bool,
        auto_settle: bool,
        updated_by: &str,
    ) -> Result<MockUser, MMError> {
        sqlx::query_as::<_, MockUser>(
            "INSERT INTO mm_mock_users (user_id, enabled, auto_settle, updated_by, updated_at)
             VALUES ($1, $2, $3, $4, now())
             ON CONFLICT (user_id) DO UPDATE SET
                enabled = EXCLUDED.enabled,
                auto_settle = EXCLUDED.auto_settle,
                updated_by = EXCLUDED.updated_by,
                updated_at = now()
             RETURNING user_id, enabled, auto_settle, updated_by, updated_at",
        )
        .bind(user_id)
        .bind(enabled)
        .bind(auto_settle)
        .bind(updated_by)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn list_mock_users(&self) -> Result<Vec<MockUser>, MMError> {
        sqlx::query_as::<_, MockUser>(
            "SELECT user_id, enabled, auto_settle, updated_by, updated_at
             FROM mm_mock_users ORDER BY user_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn seed_mock_user(&self, user_id: &str) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_mock_users (user_id, enabled, auto_settle, updated_by, updated_at)
             VALUES ($1, TRUE, FALSE, 'config-seed', now())
             ON CONFLICT (user_id) DO NOTHING",
        )
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn record_audit_event(
        &self,
        event_type: &str,
        user_id: Option<&str>,
        details: serde_json::Value,
    ) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_security_audit (event_type, user_id, details)
             VALUES ($1, $2, $3)",
        )
        .bind(event_type)
        .bind(user_id)
        .bind(details)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn follow_creator(
        &self,
        user_id: &str,
        creator_user_id: &str,
    ) -> Result<CreatorFollow, MMError> {
        sqlx::query_as::<_, CreatorFollow>(
            "INSERT INTO mm_creator_follows (user_id, creator_user_id)
             VALUES ($1, $2)
             ON CONFLICT (user_id, creator_user_id) DO UPDATE SET user_id = EXCLUDED.user_id
             RETURNING id, user_id, creator_user_id, created_at",
        )
        .bind(user_id)
        .bind(creator_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn unfollow_creator(&self, user_id: &str, creator_user_id: &str) -> Result<(), MMError> {
        sqlx::query(
            "DELETE FROM mm_creator_follows
             WHERE user_id = $1 AND creator_user_id = $2",
        )
        .bind(user_id)
        .bind(creator_user_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn get_followed_creators(&self, user_id: &str) -> Result<Vec<CreatorFollow>, MMError> {
        sqlx::query_as::<_, CreatorFollow>(
            "SELECT id, user_id, creator_user_id, created_at
             FROM mm_creator_follows
             WHERE user_id = $1
             ORDER BY created_at DESC
             LIMIT 500",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_creator_followers(
        &self,
        creator_user_id: &str,
    ) -> Result<Vec<CreatorFollow>, MMError> {
        sqlx::query_as::<_, CreatorFollow>(
            "SELECT id, user_id, creator_user_id, created_at
             FROM mm_creator_follows
             WHERE creator_user_id = $1
             ORDER BY created_at ASC
             LIMIT 5000",
        )
        .bind(creator_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn upsert_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
        room_id: &str,
    ) -> Result<FollowRoom, MMError> {
        sqlx::query_as::<_, FollowRoom>(
            "INSERT INTO mm_follow_rooms (follower_user_id, creator_user_id, room_id)
             VALUES ($1, $2, $3)
             ON CONFLICT (follower_user_id, creator_user_id)
             DO UPDATE SET room_id = EXCLUDED.room_id
             RETURNING follower_user_id, creator_user_id, room_id, created_at",
        )
        .bind(follower_user_id)
        .bind(creator_user_id)
        .bind(room_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
    ) -> Result<Option<FollowRoom>, MMError> {
        sqlx::query_as::<_, FollowRoom>(
            "SELECT follower_user_id, creator_user_id, room_id, created_at
             FROM mm_follow_rooms
             WHERE follower_user_id = $1 AND creator_user_id = $2",
        )
        .bind(follower_user_id)
        .bind(creator_user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn delete_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "DELETE FROM mm_follow_rooms
             WHERE follower_user_id = $1 AND creator_user_id = $2",
        )
        .bind(follower_user_id)
        .bind(creator_user_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn block_user(
        &self,
        creator_user_id: &str,
        blocked_user_id: &str,
    ) -> Result<CreatorBlock, MMError> {
        sqlx::query_as::<_, CreatorBlock>(
            "INSERT INTO mm_creator_blocks (creator_user_id, blocked_user_id)
             VALUES ($1, $2)
             ON CONFLICT (creator_user_id, blocked_user_id)
             DO UPDATE SET creator_user_id = EXCLUDED.creator_user_id
             RETURNING creator_user_id, blocked_user_id, created_at",
        )
        .bind(creator_user_id)
        .bind(blocked_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn unblock_user(
        &self,
        creator_user_id: &str,
        blocked_user_id: &str,
    ) -> Result<(), MMError> {
        sqlx::query(
            "DELETE FROM mm_creator_blocks
             WHERE creator_user_id = $1 AND blocked_user_id = $2",
        )
        .bind(creator_user_id)
        .bind(blocked_user_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn is_blocked_by(&self, creator_user_id: &str, user_id: &str) -> Result<bool, MMError> {
        let row: Option<(bool,)> = sqlx::query_as(
            "SELECT TRUE FROM mm_creator_blocks
             WHERE creator_user_id = $1 AND blocked_user_id = $2",
        )
        .bind(creator_user_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.is_some())
    }

    async fn get_notify_history_visible(&self, creator_user_id: &str) -> Result<bool, MMError> {
        let row: Option<(bool,)> = sqlx::query_as(
            "SELECT history_visible FROM mm_creator_notify_prefs
             WHERE creator_user_id = $1",
        )
        .bind(creator_user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|r| r.0).unwrap_or(true))
    }

    async fn set_notify_history_visible(
        &self,
        creator_user_id: &str,
        history_visible: bool,
    ) -> Result<(), MMError> {
        sqlx::query(
            "INSERT INTO mm_creator_notify_prefs (creator_user_id, history_visible)
             VALUES ($1, $2)
             ON CONFLICT (creator_user_id)
             DO UPDATE SET history_visible = EXCLUDED.history_visible, updated_at = now()",
        )
        .bind(creator_user_id)
        .bind(history_visible)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn update_trending_cache(
        &self,
        period: &str,
        entries: &[TrendingEntry],
    ) -> Result<(), MMError> {
        // Use a transaction so the delete + batch insert are atomic.
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        sqlx::query("DELETE FROM mm_trending_cache WHERE period = $1")
            .bind(period)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        // Batch insert all entries using UNNEST for a single round-trip.
        if !entries.is_empty() {
            let stream_ids: Vec<&str> = entries.iter().map(|e| e.stream_id.as_str()).collect();
            let scores: Vec<f64> = entries.iter().map(|e| e.trending_score).collect();
            let timestamps: Vec<DateTime<Utc>> = entries.iter().map(|e| e.calculated_at).collect();

            sqlx::query(
                "INSERT INTO mm_trending_cache (stream_id, period, trending_score, calculated_at)
                 SELECT unnest($1::text[]), $2, unnest($3::float8[]), unnest($4::timestamptz[])",
            )
            .bind(&stream_ids)
            .bind(period)
            .bind(&scores)
            .bind(&timestamps)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn get_trending(&self, period: &str, limit: i64) -> Result<Vec<TrendingEntry>, MMError> {
        sqlx::query_as::<_, TrendingEntry>(
            "SELECT id, stream_id, period, trending_score, calculated_at
             FROM mm_trending_cache
             WHERE period = $1
             ORDER BY trending_score DESC
             LIMIT $2",
        )
        .bind(period)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn get_categories(&self) -> Result<Vec<ContentCategory>, MMError> {
        sqlx::query_as::<_, ContentCategory>(
            "SELECT id, name, description, icon_url, display_order, slug, external_id
             FROM mm_content_categories
             ORDER BY display_order ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    async fn list_creators(&self, limit: i64, offset: i64) -> Result<Vec<CreatorProfile>, MMError> {
        sqlx::query_as::<_, CreatorProfile>(
            "SELECT id, user_id, display_name, stripe_account_id, onboarding_complete,
                    platform_fee_pct::float8, lightning_address, created_at, updated_at
             FROM mm_creator_profiles
             WHERE onboarding_complete = true
             ORDER BY display_name ASC
             LIMIT $1 OFFSET $2",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // PgDatabase requires a real PostgreSQL instance, so we only include
    // basic compile-time checks here. Integration tests with PG belong
    // in a separate test suite gated by a `pg-tests` feature/env var.

    #[test]
    fn pg_database_struct_is_send_sync() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<super::PgDatabase>();
    }
}

#[cfg(test)]
mod pool_config_tests {
    use super::PgDatabase;

    /// `max_conns_from_env` is private, so exercise it through the same env var the
    /// operator sets. Serialised into one test because env vars are process-global.
    #[test]
    fn max_conns_honours_env_and_rejects_garbage() {
        // SAFETY: single-threaded within this test; no other test reads this var.
        unsafe {
            std::env::remove_var("MM_PG_MAX_CONNS");
        }
        assert_eq!(PgDatabase::max_conns_from_env(), PgDatabase::DEFAULT_MAX_CONNS);

        unsafe {
            std::env::set_var("MM_PG_MAX_CONNS", "50");
        }
        assert_eq!(PgDatabase::max_conns_from_env(), 50);

        // Zero would build a pool that can never hand out a connection — every query
        // would block until the acquire timeout. Fall back rather than deadlock.
        unsafe {
            std::env::set_var("MM_PG_MAX_CONNS", "0");
        }
        assert_eq!(PgDatabase::max_conns_from_env(), PgDatabase::DEFAULT_MAX_CONNS);

        unsafe {
            std::env::set_var("MM_PG_MAX_CONNS", "not-a-number");
        }
        assert_eq!(PgDatabase::max_conns_from_env(), PgDatabase::DEFAULT_MAX_CONNS);

        unsafe {
            std::env::remove_var("MM_PG_MAX_CONNS");
        }
    }
}
