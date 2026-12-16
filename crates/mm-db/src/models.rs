use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::PgRow;
use sqlx::sqlite::SqliteRow;

/// A MatrixMedia room, mapped from a Matrix room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: i64,
    pub matrix_room_id: String,
    pub origin_server: Option<String>,
    pub max_participants: i32,
    pub allowed_media_types: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl Room {
    /// Build a `Room` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let created_at_str: String = row.try_get("created_at")?;
        Ok(Self {
            id: row.try_get("id")?,
            matrix_room_id: row.try_get("matrix_room_id")?,
            origin_server: row.try_get("origin_server")?,
            max_participants: row.try_get("max_participants")?,
            allowed_media_types: row.try_get("allowed_media_types")?,
            created_at: parse_datetime(&created_at_str),
        })
    }

    /// Build a `Room` from a PostgreSQL row.
    pub fn from_pg_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            matrix_room_id: row.try_get("matrix_room_id")?,
            origin_server: row.try_get("origin_server")?,
            max_participants: row.try_get("max_participants")?,
            allowed_media_types: row.try_get("allowed_media_types")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

/// A media stream in a room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stream {
    pub id: String,
    pub room_id: i64,
    pub host_user_id: String,
    pub media_type: String,
    pub title: Option<String>,
    pub status: String,
    pub sfu_room_id: Option<String>,
    pub participant_count: i32,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// STARTED `com.matrixmedia.stream` state-event id (None for legacy
    /// rows created before V020). Clients use it to anchor the
    /// stream-comments thread.
    pub state_event_id: Option<String>,
    /// Persisted `com.steegler.matrixmedia.feed.broadcast.started` timeline
    /// event id. Added by V023 and populated when the AS bot publishes the
    /// `broadcast.started` event. `broadcast.ended` uses it to populate
    /// `m.relates_to` so feed consumers can pair the two events.
    pub feed_started_event_id: Option<String>,
    pub e2ee_enabled: bool,
    pub e2ee_algorithm: Option<String>,
    pub e2ee_key_id: Option<String>,
    pub e2ee_key_generation: Option<u32>,
    /// Minimum subscription tier required to view this stream (V026).
    /// `None` = free / no gate (the pre-V026 behavior); `Some(n)` =
    /// requires an active subscription at level >= n. Enforcement is a
    /// later stage; this field is only persisted + echoed here.
    pub min_tier_level: Option<i32>,
    /// Terminal `com.matrixmedia.stream` state-event id written by the
    /// finalize path on stream end (V031). `None` for live streams and
    /// legacy rows ended before V031.
    pub ended_event_id: Option<String>,
    /// Monotonic publish counter for the room marker (V031): 1 at create,
    /// incremented on every republish for the same stream id (resume,
    /// terminal event). Legacy rows read back as 1.
    pub marker_generation: i32,
    /// Standing link-access posture (V058): `"members"` (default — a share
    /// link alone grants nothing) or `"public"` (a live share grant for
    /// this stream is honored). Legacy rows read back as `"members"`.
    pub link_access: String,
    /// Anonymous-paywall price in sats (V059). `None` = no price set (the
    /// pre-V059 behavior); `Some(n)` with `n > 0` = share-link viewers
    /// must pay `n` sats. Legacy rows read back as `None`.
    pub paywall_price_sats: Option<i64>,
    /// The media path state the stream was fixed in when it started (V066):
    /// `"core"`, `"relay_after_threshold"` or `"relay_entry"`. Written once, at
    /// create; a later change of the `fleet.media_path` setting never touches it.
    /// Legacy rows read back as `"core"`.
    #[serde(default = "default_media_path")]
    pub media_path: String,
    /// When this stream's relays were stopped (V067). `None` while they run, and
    /// for rows from a database without the column.
    #[serde(default)]
    pub relays_stopped_at: Option<DateTime<Utc>>,
    /// Discovery category (V069). `None` = uncategorised.
    #[serde(default)]
    pub category_id: Option<uuid::Uuid>,
    /// Discovery tags (V069), normalised lowercase, at most 5.
    #[serde(default)]
    pub tags: Vec<String>,
    /// BCP-47 language tag (V069).
    #[serde(default)]
    pub language: Option<String>,
    /// Content rating (V069): `"general"` or `"mature"`.
    #[serde(default = "default_content_rating")]
    pub content_rating: String,
    /// A moderator forced the rating (V069); the creator cannot change it.
    #[serde(default)]
    pub rating_forced: bool,
    /// Owner discoverability switch (V070): false = unlisted, never
    /// written to the public catalogue / announced.
    #[serde(default = "default_discoverable")]
    pub discoverable: bool,
    /// The host's "Allow Lightning tips" switch (V079), set at go-live: false =
    /// `POST /donations` refuses the Lightning rail for this stream.
    #[serde(default = "default_allow_lightning_tips")]
    pub allow_lightning_tips: bool,
    /// Since when the stream is paused (V068). `None` while it is not. A paused stream
    /// keeps `status = "active"`.
    #[serde(default)]
    pub paused_since: Option<DateTime<Utc>>,
    /// Why it is paused: `"host"` or `"publisher_gone"`. `None` while not paused.
    #[serde(default)]
    pub pause_reason: Option<String>,
}

fn default_discoverable() -> bool {
    true
}

fn default_allow_lightning_tips() -> bool {
    true
}

/// The choices a host makes at go-live that are stored in the same insert as
/// the stream row, so it never exists, not even for a moment, without them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSwitches {
    /// V070: false = unlisted.
    pub discoverable: bool,
    /// V079: false = no Lightning tips.
    pub allow_lightning_tips: bool,
}

impl Default for StreamSwitches {
    /// What an app that sends neither field gets.
    fn default() -> Self {
        Self {
            discoverable: default_discoverable(),
            allow_lightning_tips: default_allow_lightning_tips(),
        }
    }
}

/// One row of the public discovery catalogue (V070). Only public,
/// discoverable resources ever get a row; see `catalog_db`.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CatalogueEntry {
    pub origin_server: String,
    /// `live` | `vod` | `room` | `creator` | `category`
    pub kind: String,
    pub resource_id: String,
    pub room_id: Option<String>,
    pub host_user_id: Option<String>,
    pub title: Option<String>,
    pub category_slug: Option<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    pub content_rating: String,
    pub min_tier_level: Option<i32>,
    /// `live` | `available` | `stale`
    pub status: String,
    pub thumbnail_hint: Option<String>,
    pub viewer_count: i32,
    /// `local` | `feed` | `directory` | `catalog` | `publicrooms`
    pub provenance: String,
    pub updated_at: DateTime<Utc>,
}

fn default_content_rating() -> String {
    "general".to_string()
}

/// Normalise discovery tags: trim, remove leading `#`s (a `#` inside a
/// tag, as in `c#`, stays), lowercase, drop empties and duplicates, cap
/// at 5 (categories-tags spec).
pub fn normalise_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let t = tag.trim().trim_start_matches('#').trim().to_lowercase();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn default_media_path() -> String {
    "core".to_string()
}

impl Stream {
    /// Build a `Stream` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let started_at_str: String = row.try_get("started_at")?;
        let ended_at_str: Option<String> = row.try_get("ended_at")?;
        let e2ee_enabled_int: i64 = row.try_get("e2ee_enabled").unwrap_or(0);
        let e2ee_key_generation_i64: Option<i64> =
            row.try_get("e2ee_key_generation").unwrap_or(None);
        Ok(Self {
            id: row.try_get("id")?,
            room_id: row.try_get("room_id")?,
            host_user_id: row.try_get("host_user_id")?,
            media_type: row.try_get("media_type")?,
            title: row.try_get("title")?,
            status: row.try_get("status")?,
            sfu_room_id: row.try_get("sfu_room_id")?,
            participant_count: row.try_get("participant_count")?,
            started_at: parse_datetime(&started_at_str),
            ended_at: ended_at_str.as_deref().map(parse_datetime),
            state_event_id: row.try_get("state_event_id").unwrap_or(None),
            feed_started_event_id: row.try_get("feed_started_event_id").unwrap_or(None),
            e2ee_enabled: e2ee_enabled_int != 0,
            e2ee_algorithm: row.try_get("e2ee_algorithm").unwrap_or(None),
            e2ee_key_id: row.try_get("e2ee_key_id").unwrap_or(None),
            e2ee_key_generation: e2ee_key_generation_i64.map(|v| v as u32),
            min_tier_level: row.try_get("min_tier_level").unwrap_or(None),
            ended_event_id: row.try_get("ended_event_id").unwrap_or(None),
            marker_generation: row
                .try_get::<i64, _>("marker_generation")
                .map(|v| v as i32)
                .unwrap_or(1),
            link_access: row
                .try_get("link_access")
                .unwrap_or(None)
                .unwrap_or_else(|| "members".to_string()),
            paywall_price_sats: row.try_get("paywall_price_sats").unwrap_or(None),
            media_path: row
                .try_get("media_path")
                .unwrap_or(None)
                .unwrap_or_else(default_media_path),
            relays_stopped_at: row
                .try_get::<Option<String>, _>("relays_stopped_at")
                .unwrap_or(None)
                .as_deref()
                .map(parse_datetime),
            category_id: row
                .try_get::<Option<String>, _>("category_id")
                .unwrap_or(None)
                .and_then(|s| uuid::Uuid::parse_str(&s).ok()),
            tags: row
                .try_get::<String, _>("tags")
                .ok()
                .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                .unwrap_or_default(),
            language: row.try_get("language").unwrap_or(None),
            content_rating: row
                .try_get("content_rating")
                .unwrap_or(None)
                .unwrap_or_else(default_content_rating),
            rating_forced: row.try_get::<i64, _>("rating_forced").unwrap_or(0) != 0,
            discoverable: row.try_get::<i64, _>("discoverable").unwrap_or(1) != 0,
            allow_lightning_tips: row.try_get::<i64, _>("allow_lightning_tips").unwrap_or(1) != 0,
            paused_since: row
                .try_get::<Option<String>, _>("paused_since")
                .unwrap_or(None)
                .as_deref()
                .map(parse_datetime),
            pause_reason: row.try_get("pause_reason").unwrap_or(None),
        })
    }

    /// Build a `Stream` from a PostgreSQL row.
    pub fn from_pg_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let e2ee_key_generation_i32: Option<i32> =
            row.try_get("e2ee_key_generation").unwrap_or(None);
        Ok(Self {
            id: row.try_get("id")?,
            room_id: row.try_get("room_id")?,
            host_user_id: row.try_get("host_user_id")?,
            media_type: row.try_get("media_type")?,
            title: row.try_get("title")?,
            status: row.try_get("status")?,
            sfu_room_id: row.try_get("sfu_room_id")?,
            participant_count: row.try_get("participant_count")?,
            started_at: row.try_get("started_at")?,
            ended_at: row.try_get("ended_at")?,
            state_event_id: row.try_get("state_event_id").unwrap_or(None),
            feed_started_event_id: row.try_get("feed_started_event_id").unwrap_or(None),
            e2ee_enabled: row.try_get("e2ee_enabled").unwrap_or(false),
            e2ee_algorithm: row.try_get("e2ee_algorithm").unwrap_or(None),
            e2ee_key_id: row.try_get("e2ee_key_id").unwrap_or(None),
            e2ee_key_generation: e2ee_key_generation_i32.map(|v| v as u32),
            min_tier_level: row.try_get("min_tier_level").unwrap_or(None),
            ended_event_id: row.try_get("ended_event_id").unwrap_or(None),
            marker_generation: row.try_get("marker_generation").unwrap_or(1),
            link_access: row
                .try_get("link_access")
                .unwrap_or(None)
                .unwrap_or_else(|| "members".to_string()),
            paywall_price_sats: row.try_get("paywall_price_sats").unwrap_or(None),
            media_path: row
                .try_get("media_path")
                .unwrap_or(None)
                .unwrap_or_else(default_media_path),
            relays_stopped_at: row.try_get("relays_stopped_at").unwrap_or(None),
            category_id: row.try_get("category_id").unwrap_or(None),
            tags: row.try_get("tags").unwrap_or_default(),
            language: row.try_get("language").unwrap_or(None),
            content_rating: row
                .try_get("content_rating")
                .unwrap_or(None)
                .unwrap_or_else(default_content_rating),
            rating_forced: row.try_get("rating_forced").unwrap_or(false),
            discoverable: row.try_get("discoverable").unwrap_or(true),
            allow_lightning_tips: row.try_get("allow_lightning_tips").unwrap_or(true),
            paused_since: row.try_get("paused_since").unwrap_or(None),
            pause_reason: row.try_get("pause_reason").unwrap_or(None),
        })
    }
}

/// A participant in a stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Participant {
    pub id: String,
    pub stream_id: String,
    pub user_id: String,
    pub role: String,
    pub sfu_participant_id: Option<String>,
    pub joined_at: DateTime<Utc>,
    pub left_at: Option<DateTime<Utc>>,
}

impl Participant {
    /// Build a `Participant` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let joined_at_str: String = row.try_get("joined_at")?;
        let left_at_str: Option<String> = row.try_get("left_at")?;
        Ok(Self {
            id: row.try_get("id")?,
            stream_id: row.try_get("stream_id")?,
            user_id: row.try_get("user_id")?,
            role: row.try_get("role")?,
            sfu_participant_id: row.try_get("sfu_participant_id")?,
            joined_at: parse_datetime(&joined_at_str),
            left_at: left_at_str.as_deref().map(parse_datetime),
        })
    }

    /// Build a `Participant` from a PostgreSQL row.
    pub fn from_pg_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            stream_id: row.try_get("stream_id")?,
            user_id: row.try_get("user_id")?,
            role: row.try_get("role")?,
            sfu_participant_id: row.try_get("sfu_participant_id")?,
            joined_at: row.try_get("joined_at")?,
            left_at: row.try_get("left_at")?,
        })
    }
}

/// A key-value server configuration entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfigEntry {
    pub key: String,
    pub value: String,
    pub updated_at: DateTime<Utc>,
}

impl ServerConfigEntry {
    /// Build a `ServerConfigEntry` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let updated_at_str: String = row.try_get("updated_at")?;
        Ok(Self {
            key: row.try_get("key")?,
            value: row.try_get("value")?,
            updated_at: parse_datetime(&updated_at_str),
        })
    }

    /// Build a `ServerConfigEntry` from a PostgreSQL row.
    pub fn from_pg_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            key: row.try_get("key")?,
            value: row.try_get("value")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// A media asset attached to a stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaAsset {
    pub id: String,
    pub stream_id: Option<String>,
    pub asset_type: String,
    pub storage_key: String,
    pub storage_backend: String,
    pub mime_type: Option<String>,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    pub cdn_url: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl MediaAsset {
    /// Build a `MediaAsset` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let created_at_str: String = row.try_get("created_at")?;
        Ok(Self {
            id: row.try_get("id")?,
            stream_id: row.try_get("stream_id")?,
            asset_type: row.try_get("asset_type")?,
            storage_key: row.try_get("storage_key")?,
            storage_backend: row.try_get("storage_backend")?,
            mime_type: row.try_get("mime_type")?,
            size_bytes: row.try_get("size_bytes")?,
            sha256: row.try_get("sha256")?,
            cdn_url: row.try_get("cdn_url")?,
            created_at: parse_datetime(&created_at_str),
        })
    }
}

/// A recording of a stream session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    /// Unique recording ID (`rec_<uuid>`).
    pub id: String,
    /// The stream this recording belongs to.
    pub stream_id: String,
    /// Internal room ID.
    pub room_id: i64,
    /// Matrix user ID of the stream host.
    pub host_user_id: String,
    /// Current recording status.
    pub status: String,
    /// Media type: `"audio"`, `"video"`, `"screen"`.
    pub media_type: String,
    /// Storage key (e.g. `recordings/{stream_id}/recording.mp4`).
    pub storage_key: String,
    /// Storage backend: `"local"` or `"s3"`.
    pub storage_backend: String,
    /// MXC URL after upload to Matrix content repository.
    pub mxc_url: Option<String>,
    /// Signed CDN URL.
    pub cdn_url: Option<String>,
    /// Duration in milliseconds.
    pub duration_ms: Option<i64>,
    /// File size in bytes.
    pub size_bytes: Option<i64>,
    /// MIME type (e.g. `"audio/ogg"`, `"video/mp4"`).
    pub mime_type: String,
    /// SHA-256 hash of the recording file.
    pub sha256: Option<String>,
    /// Optional human-readable title.
    pub title: Option<String>,
    /// SFU egress ID (for tracking lifecycle).
    pub egress_id: Option<String>,
    /// When the recording was created.
    pub created_at: DateTime<Utc>,
    /// When the recording was completed (processing finished).
    pub completed_at: Option<DateTime<Utc>>,
    /// Minimum subscription tier required to watch this recording (V026).
    /// `None` = free / no gate (the pre-V026 behavior); `Some(n)` =
    /// requires an active subscription at level >= n. Inherited from the
    /// parent stream's gate at creation time. Enforcement is a later
    /// stage; this field is only persisted + echoed here.
    pub min_tier_level: Option<i32>,
    /// MP4 transcode lifecycle (V030): "none" | "pending" | "ready" | "failed".
    /// Independent of `status` — the WebM is playable regardless.
    pub mp4_status: String,
    /// Storage key of the MP4 rendition (e.g. `/data/recordings/{id}.mp4`).
    pub mp4_key: Option<String>,
    /// Standing link-access posture (V058): `"members"` (default — a share
    /// link alone grants nothing) or `"public"` (a live share grant for
    /// this recording is honored). Legacy rows read back as `"members"`.
    pub link_access: String,
    /// Anonymous-paywall price in sats (V059). `None` = no price set (the
    /// pre-V059 behavior); `Some(n)` with `n > 0` = share-link viewers
    /// must pay `n` sats. Legacy rows read back as `None`.
    pub paywall_price_sats: Option<i64>,
}

/// One caption track for a recording (V057): a WebVTT sibling in one
/// language, `source` or `translated`. The file lives next to the recording
/// (e.g. `/data/recordings/{id}.en.vtt`) and is served by nginx on the
/// existing `/_mm/recordings/` route as `text/vtt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionTrack {
    /// mm-core `mm_recordings.id` this track belongs to.
    pub recording_id: String,
    /// BCP-47-ish language tag, e.g. `en`. Lowercase by convention.
    pub lang: String,
    /// `source` (transcribed) or `translated`.
    pub kind: String,
    /// `pending` | `ready` | `failed`. Only `ready` rows may be served.
    pub status: String,
    /// Storage key of the .vtt file, e.g. `/data/recordings/{id}.en.vtt`.
    pub storage_key: Option<String>,
    /// Per-language recording summary, once the summarisation step lands.
    pub summary_text: Option<String>,
}

impl Recording {
    /// Build a `Recording` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let created_at_str: String = row.try_get("created_at")?;
        let completed_at_str: Option<String> = row.try_get("completed_at")?;
        Ok(Self {
            id: row.try_get("id")?,
            stream_id: row.try_get("stream_id")?,
            room_id: row.try_get("room_id")?,
            host_user_id: row.try_get("host_user_id")?,
            status: row.try_get("status")?,
            media_type: row.try_get("media_type")?,
            storage_key: row.try_get("storage_key")?,
            storage_backend: row.try_get("storage_backend")?,
            mxc_url: row.try_get("mxc_url")?,
            cdn_url: row.try_get("cdn_url")?,
            duration_ms: row.try_get("duration_ms")?,
            size_bytes: row.try_get("size_bytes")?,
            mime_type: row.try_get("mime_type")?,
            sha256: row.try_get("sha256")?,
            title: row.try_get("title")?,
            egress_id: row.try_get("egress_id")?,
            created_at: parse_datetime(&created_at_str),
            completed_at: completed_at_str.as_deref().map(parse_datetime),
            min_tier_level: row.try_get("min_tier_level").unwrap_or(None),
            mp4_status: row
                .try_get("mp4_status")
                .unwrap_or_else(|_| "none".to_string()),
            mp4_key: row.try_get("mp4_key").unwrap_or(None),
            link_access: row
                .try_get("link_access")
                .unwrap_or(None)
                .unwrap_or_else(|| "members".to_string()),
            paywall_price_sats: row.try_get("paywall_price_sats").unwrap_or(None),
        })
    }

    /// Build a `Recording` from a PostgreSQL row.
    pub fn from_pg_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            stream_id: row.try_get("stream_id")?,
            room_id: row.try_get("room_id")?,
            host_user_id: row.try_get("host_user_id")?,
            status: row.try_get("status")?,
            media_type: row.try_get("media_type")?,
            storage_key: row.try_get("storage_key")?,
            storage_backend: row.try_get("storage_backend")?,
            mxc_url: row.try_get("mxc_url")?,
            cdn_url: row.try_get("cdn_url")?,
            duration_ms: row.try_get("duration_ms")?,
            size_bytes: row.try_get("size_bytes")?,
            mime_type: row.try_get("mime_type")?,
            sha256: row.try_get("sha256")?,
            title: row.try_get("title")?,
            egress_id: row.try_get("egress_id")?,
            created_at: row.try_get("created_at")?,
            completed_at: row.try_get("completed_at")?,
            min_tier_level: row.try_get("min_tier_level").unwrap_or(None),
            mp4_status: row
                .try_get("mp4_status")
                .unwrap_or_else(|_| "none".to_string()),
            mp4_key: row.try_get("mp4_key").unwrap_or(None),
            link_access: row
                .try_get("link_access")
                .unwrap_or(None)
                .unwrap_or_else(|| "members".to_string()),
            paywall_price_sats: row.try_get("paywall_price_sats").unwrap_or(None),
        })
    }
}

/// Status of a recording.
///
/// Stored as lowercase strings in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordingStatus {
    /// Egress is actively recording.
    Recording,
    /// Egress ended, post-processing in progress.
    Processing,
    /// Recording is ready for playback.
    Ready,
    /// Recording failed.
    Failed,
    /// Soft-deleted.
    Deleted,
}

impl RecordingStatus {
    /// Convert to the lowercase string used in the database.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Processing => "processing",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Deleted => "deleted",
        }
    }

    /// Parse from a database string.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "recording" => Self::Recording,
            "processing" => Self::Processing,
            "ready" => Self::Ready,
            "failed" => Self::Failed,
            "deleted" => Self::Deleted,
            _ => Self::Failed,
        }
    }
}

/// An idempotency entry for replay protection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    pub key: String,
    pub response_json: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl IdempotencyEntry {
    /// Build an `IdempotencyEntry` from a SQLite row.
    pub fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let created_at_str: String = row.try_get("created_at")?;
        let expires_at_str: String = row.try_get("expires_at")?;
        Ok(Self {
            key: row.try_get("key")?,
            response_json: row.try_get("response_json")?,
            created_at: parse_datetime(&created_at_str),
            expires_at: parse_datetime(&expires_at_str),
        })
    }
}

/// A creator's monetization profile (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CreatorProfile {
    pub id: uuid::Uuid,
    pub user_id: String,
    pub display_name: String,
    pub stripe_account_id: Option<String>,
    pub onboarding_complete: bool,
    pub platform_fee_pct: f64,
    pub lightning_address: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A donation record (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Donation {
    pub id: uuid::Uuid,
    pub stream_id: String,
    pub donor_user_id: String,
    pub recipient_user_id: String,
    pub amount_cents: i64,
    pub currency: String,
    pub message: Option<String>,
    pub tier: String,
    pub pin_duration_secs: i32,
    pub stripe_session_id: Option<String>,
    pub stripe_payment_intent_id: Option<String>,
    pub status: String,
    pub idempotency_key: String,
    pub created_at: DateTime<Utc>,
    /// LNURL-pay path: full BOLT11 invoice we handed to the donor. Stored
    /// so the lightning-proof endpoint can re-derive payment_hash without
    /// trusting client-supplied input.
    pub bolt11: Option<String>,
    /// Hex-encoded SHA256 payment hash extracted from [bolt11] at insert
    /// time. The verification endpoint compares `SHA256(preimage)` to this.
    pub payment_hash: Option<String>,
    /// Per-user sandbox marker (V047), set at WRITE time. Mock rows must
    /// never reach real disbursement; clients badge them, never hide them.
    #[serde(default)]
    pub is_mock: bool,
    /// The Stripe account the tip's checkout session lives on: the creator's
    /// own account for a direct charge, `None` for the platform account.
    /// Written with the row, so a webhook for the session never finds the
    /// row without it.
    #[serde(default)]
    pub stripe_account_id: Option<String>,
}

/// Donation status enum (string representation for DB).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DonationStatus {
    Pending,
    Succeeded,
    Failed,
    Refunded,
}

impl DonationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Refunded => "refunded",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "refunded" => Self::Refunded,
            _ => Self::Failed,
        }
    }
}

/// Webhook dedup log entry (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct WebhookLogEntry {
    pub id: uuid::Uuid,
    pub stripe_event_id: String,
    pub event_type: String,
    pub created_at: DateTime<Utc>,
}

/// A subscription tier created by a creator (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct SubscriptionTier {
    pub id: uuid::Uuid,
    /// `None` means a platform-default tier available to all creators.
    pub creator_user_id: Option<String>,
    /// `None` means the creator-wide default ladder (applies to every room).
    /// `Some(room_id)` scopes the tier to a single room.
    pub room_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub price_cents: i64,
    pub currency: String,
    pub tier_level: i32,
    pub perks_json: serde_json::Value,
    pub badge_url: Option<String>,
    pub is_active: bool,
    pub stripe_price_id: Option<String>,
    /// Per-tier permissions (V027). Stored as a JSONB blob whose shape is
    /// `mm_core::permissions::TierPermissions`. Defaults to `{}` at the DB
    /// layer; an empty object deserializes (via `#[serde(default)]`) to
    /// all-false. Existing tiers were backfilled with permissive defaults.
    #[serde(default)]
    pub permissions: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A user's subscription to a creator (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Subscription {
    pub id: uuid::Uuid,
    pub subscriber_user_id: String,
    pub creator_user_id: String,
    /// `None` = creator-wide subscription. `Some(room_id)` = room-scoped.
    pub room_id: Option<String>,
    pub tier_id: uuid::Uuid,
    pub status: String,
    pub stripe_subscription_id: Option<String>,
    pub current_period_end: DateTime<Utc>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Per-user sandbox marker (V047), set at WRITE time — see [Donation].
    #[serde(default)]
    pub is_mock: bool,
}

/// One row of the payments-sandbox allowlist (V047). Absent row = REAL
/// provider (fail closed toward real money, never toward mock).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct MockUser {
    pub user_id: String,
    pub enabled: bool,
    pub auto_settle: bool,
    pub updated_by: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Subscription status enum (string representation for DB).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Active,
    Incomplete,
    PastDue,
    Cancelled,
    Expired,
}

impl SubscriptionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Incomplete => "incomplete",
            Self::PastDue => "past_due",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "active" => Self::Active,
            "incomplete" => Self::Incomplete,
            "past_due" => Self::PastDue,
            "cancelled" => Self::Cancelled,
            "expired" => Self::Expired,
            _ => Self::Expired,
        }
    }
}

/// A content gate restricting access to a stream or recording (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ContentGate {
    pub id: uuid::Uuid,
    pub content_type: String,
    pub content_id: String,
    pub creator_user_id: String,
    pub min_tier_level: i32,
    pub preview_seconds: i32,
    pub created_at: DateTime<Utc>,
}

// ===========================================================================
// Phase 7c: Discovery & Recommendations
// ===========================================================================

/// A user interaction signal (view, like, share) on a stream (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct UserInteraction {
    pub id: uuid::Uuid,
    pub user_id: String,
    pub stream_id: String,
    pub action_type: String,
    pub view_duration_secs: Option<i32>,
    pub created_at: DateTime<Utc>,
}

/// Interaction type enum for signal recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InteractionType {
    View,
    Like,
    Share,
}

/// Per-action interaction counts for one stream, plus whether a given
/// user liked it. Backs `GET /streams/{id}/interactions` so clients can
/// render like counts instead of hardcoding zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InteractionSummary {
    pub views: i64,
    pub likes: i64,
    pub shares: i64,
    pub liked_by_me: bool,
}

impl InteractionType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Like => "like",
            Self::Share => "share",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "view" => Some(Self::View),
            "like" => Some(Self::Like),
            "share" => Some(Self::Share),
            _ => None,
        }
    }
}

/// A creator follow relationship (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CreatorFollow {
    pub id: uuid::Uuid,
    pub user_id: String,
    pub creator_user_id: String,
    pub created_at: DateTime<Utc>,
}

/// The hidden personal Matrix room for one (follower, creator) pair (V065).
/// The user never sees this room in any UI; membership in it IS the follow
/// for notification purposes (follow = join, unfollow = leave).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct FollowRoom {
    pub follower_user_id: String,
    pub creator_user_id: String,
    pub room_id: String,
    pub created_at: DateTime<Utc>,
}

/// A streamer-side block (V065): the blocked user cannot follow the
/// creator and receives no follow-room updates.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CreatorBlock {
    pub creator_user_id: String,
    pub blocked_user_id: String,
    pub created_at: DateTime<Utc>,
}

/// A cached trending entry (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct TrendingEntry {
    pub id: uuid::Uuid,
    pub stream_id: String,
    pub period: String,
    pub trending_score: f64,
    pub calculated_at: DateTime<Utc>,
}

/// A content category for discovery browsing (PostgreSQL).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ContentCategory {
    pub id: uuid::Uuid,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub display_order: i32,
    /// Stable slug so servers can match categories (V069).
    #[serde(default)]
    pub slug: Option<String>,
    /// Optional external taxonomy id (V069).
    #[serde(default)]
    pub external_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_tags_removes_only_leading_hashes() {
        let raw: Vec<String> = ["#C#", "##Music", "# jazz", "lo#fi", "#", "c#"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(normalise_tags(&raw), vec!["c#", "music", "jazz", "lo#fi"]);
    }

    #[test]
    fn test_donation_status_roundtrip() {
        let status = DonationStatus::Succeeded;
        let s = status.as_str();
        assert_eq!(s, "succeeded");
        let back = DonationStatus::from_str(s);
        assert_eq!(back, DonationStatus::Succeeded);
    }

    #[test]
    fn test_donation_status_all_variants() {
        let variants = [
            (DonationStatus::Pending, "pending"),
            (DonationStatus::Succeeded, "succeeded"),
            (DonationStatus::Failed, "failed"),
            (DonationStatus::Refunded, "refunded"),
        ];
        for (variant, expected_str) in &variants {
            assert_eq!(variant.as_str(), *expected_str);
            assert_eq!(DonationStatus::from_str(expected_str), *variant);
        }
    }

    #[test]
    fn test_donation_status_unknown_defaults_to_failed() {
        assert_eq!(DonationStatus::from_str("unknown"), DonationStatus::Failed);
        assert_eq!(DonationStatus::from_str(""), DonationStatus::Failed);
    }

    #[test]
    fn test_subscription_status_roundtrip() {
        let status = SubscriptionStatus::Active;
        let s = status.as_str();
        assert_eq!(s, "active");
        let back = SubscriptionStatus::from_str(s);
        assert_eq!(back, SubscriptionStatus::Active);
    }

    #[test]
    fn test_subscription_status_all_variants() {
        let variants = [
            (SubscriptionStatus::Active, "active"),
            (SubscriptionStatus::Incomplete, "incomplete"),
            (SubscriptionStatus::PastDue, "past_due"),
            (SubscriptionStatus::Cancelled, "cancelled"),
            (SubscriptionStatus::Expired, "expired"),
        ];
        for (variant, expected_str) in &variants {
            assert_eq!(variant.as_str(), *expected_str);
            assert_eq!(SubscriptionStatus::from_str(expected_str), *variant);
        }
    }

    #[test]
    fn test_subscription_status_unknown_defaults_to_expired() {
        assert_eq!(
            SubscriptionStatus::from_str("unknown"),
            SubscriptionStatus::Expired
        );
        assert_eq!(
            SubscriptionStatus::from_str(""),
            SubscriptionStatus::Expired
        );
    }

    #[test]
    fn test_recording_status_roundtrip() {
        let variants = [
            (RecordingStatus::Recording, "recording"),
            (RecordingStatus::Processing, "processing"),
            (RecordingStatus::Ready, "ready"),
            (RecordingStatus::Failed, "failed"),
            (RecordingStatus::Deleted, "deleted"),
        ];
        for (variant, expected_str) in &variants {
            assert_eq!(variant.as_str(), *expected_str);
            assert_eq!(RecordingStatus::from_str(expected_str), *variant);
        }
    }

    #[test]
    fn test_interaction_type_roundtrip() {
        let variants = [
            (InteractionType::View, "view"),
            (InteractionType::Like, "like"),
            (InteractionType::Share, "share"),
        ];
        for (variant, expected_str) in &variants {
            assert_eq!(variant.as_str(), *expected_str);
            assert_eq!(InteractionType::from_str(expected_str), Some(*variant));
        }
    }

    #[test]
    fn test_interaction_type_unknown_returns_none() {
        assert_eq!(InteractionType::from_str("unknown"), None);
        assert_eq!(InteractionType::from_str(""), None);
    }
}

/// Parse a datetime string stored in SQLite.
///
/// Supports RFC 3339 (`2026-04-03T12:00:00+00:00`) and SQLite's
/// `datetime('now')` format (`2026-04-03 12:00:00`).
pub(crate) fn parse_datetime(s: &str) -> DateTime<Utc> {
    // Try RFC 3339 first (our writes use this format).
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.with_timezone(&Utc);
    }
    // Fall back to SQLite's default format produced by datetime('now').
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return naive.and_utc();
    }
    // Last resort: epoch.
    DateTime::UNIX_EPOCH
}
