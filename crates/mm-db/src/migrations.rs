//! Embedded SQL migrations for MatrixMedia.
//!
//! Migrations are applied in order on startup via `Database::migrate()`.
//! In production, the `mm-server migrate` subcommand can be used
//! to run migrations separately (e.g. in an init container).

/// Initial schema: rooms, streams, participants, server config, idempotency, media assets.
pub const V001_INITIAL: &str = r#"
CREATE TABLE IF NOT EXISTS mm_rooms (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    matrix_room_id  TEXT    NOT NULL UNIQUE,
    origin_server   TEXT,
    max_participants INTEGER NOT NULL DEFAULT 50,
    allowed_media_types TEXT,
    created_at      TEXT    NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS mm_streams (
    id                TEXT    PRIMARY KEY,
    room_id           INTEGER NOT NULL REFERENCES mm_rooms(id),
    host_user_id      TEXT    NOT NULL,
    media_type        TEXT    NOT NULL DEFAULT 'audio',
    title             TEXT,
    status            TEXT    NOT NULL DEFAULT 'active',
    sfu_room_id       TEXT,
    participant_count INTEGER NOT NULL DEFAULT 0,
    started_at        TEXT    NOT NULL DEFAULT (datetime('now')),
    ended_at          TEXT,
    state_event_id    TEXT
);

CREATE TABLE IF NOT EXISTS mm_participants (
    id                  TEXT    PRIMARY KEY,
    stream_id           TEXT    NOT NULL REFERENCES mm_streams(id),
    user_id             TEXT    NOT NULL,
    role                TEXT    NOT NULL DEFAULT 'viewer',
    sfu_participant_id  TEXT,
    joined_at           TEXT    NOT NULL DEFAULT (datetime('now')),
    left_at             TEXT,
    UNIQUE(stream_id, user_id)
);

CREATE TABLE IF NOT EXISTS mm_server_config (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS mm_idempotency (
    key           TEXT PRIMARY KEY,
    response_json TEXT NOT NULL,
    created_at    TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS mm_media_assets (
    id              TEXT PRIMARY KEY,
    stream_id       TEXT REFERENCES mm_streams(id),
    asset_type      TEXT NOT NULL,
    storage_key     TEXT NOT NULL,
    storage_backend TEXT NOT NULL DEFAULT 'local',
    mime_type       TEXT,
    size_bytes      INTEGER,
    sha256          TEXT,
    cdn_url         TEXT,
    created_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_streams_room_status ON mm_streams(room_id, status);
CREATE INDEX IF NOT EXISTS idx_participants_stream ON mm_participants(stream_id, left_at);
CREATE INDEX IF NOT EXISTS idx_idempotency_expires ON mm_idempotency(expires_at);
"#;

/// Recordings table for stream recording lifecycle.
pub const V002_RECORDINGS: &str = r#"
CREATE TABLE IF NOT EXISTS mm_recordings (
    id              TEXT PRIMARY KEY,
    stream_id       TEXT NOT NULL,
    room_id         INTEGER NOT NULL,
    host_user_id    TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'recording',
    media_type      TEXT NOT NULL,
    storage_key     TEXT NOT NULL,
    storage_backend TEXT NOT NULL DEFAULT 'local',
    mxc_url         TEXT,
    cdn_url         TEXT,
    duration_ms     INTEGER,
    size_bytes      INTEGER,
    mime_type       TEXT NOT NULL DEFAULT 'audio/ogg',
    sha256          TEXT,
    title           TEXT,
    egress_id       TEXT,
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    completed_at    TEXT
);
CREATE INDEX IF NOT EXISTS idx_recordings_stream ON mm_recordings(stream_id);
CREATE INDEX IF NOT EXISTS idx_recordings_room ON mm_recordings(room_id);
CREATE INDEX IF NOT EXISTS idx_recordings_status ON mm_recordings(status);
CREATE INDEX IF NOT EXISTS idx_recordings_egress ON mm_recordings(egress_id);
"#;

/// E2EE: add key columns to streams + key history table.
///
/// SQLite does not support `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`, so
/// the migration runner treats "duplicate column name" errors as a no-op,
/// which keeps migrations idempotent on repeat runs.
pub const V003_E2EE: &str = r#"
ALTER TABLE mm_streams ADD COLUMN e2ee_enabled INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_streams ADD COLUMN e2ee_algorithm TEXT;
ALTER TABLE mm_streams ADD COLUMN e2ee_key_id TEXT;
ALTER TABLE mm_streams ADD COLUMN e2ee_key_generation INTEGER;
ALTER TABLE mm_streams ADD COLUMN e2ee_key_b64 TEXT;

CREATE TABLE IF NOT EXISTS mm_e2ee_key_history (
    stream_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    key_id TEXT NOT NULL,
    key_b64 TEXT NOT NULL,
    algorithm TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (stream_id, generation)
);
"#;

/// Per-content tier gate (V026 parity for the SQLite dev/test backend).
///
/// `min_tier_level` is NULL by default = free, anyone can watch. The
/// Postgres equivalent lives in `migrations/V026__content_tier_gates.sql`.
/// SQLite lacks `ADD COLUMN IF NOT EXISTS`, so the runner treats the
/// "duplicate column name" error as a no-op for idempotency.
pub const V026_CONTENT_TIER_GATES: &str = r#"
ALTER TABLE mm_streams ADD COLUMN min_tier_level INTEGER;
ALTER TABLE mm_recordings ADD COLUMN min_tier_level INTEGER;
"#;

/// Reversible moderation hide flag on recordings (V029 parity for the SQLite
/// dev/test backend).
///
/// The moderation tables (`mm_moderation_reports`, `mm_moderation_actions`,
/// `mm_user_moderation`) are Postgres-only and live solely in
/// `migrations/V029__moderation.sql`; only the `hidden` column is mirrored here
/// because it touches the shared `mm_recordings` table. SQLite lacks
/// `ADD COLUMN IF NOT EXISTS`, so the runner treats the "duplicate column name"
/// error as a no-op for idempotency.
pub const V029_RECORDINGS_HIDDEN: &str = r#"
ALTER TABLE mm_recordings ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
"#;

/// MP4 rendition columns (V030 parity for the SQLite dev/test backend).
///
/// Postgres equivalent: `migrations/V030__recording_mp4.sql` (which also
/// adds a partial index Postgres-only). SQLite lacks
/// `ADD COLUMN IF NOT EXISTS`, so the runner treats the "duplicate column
/// name" error as a no-op for idempotency.
pub const V030_RECORDING_MP4: &str = r#"
ALTER TABLE mm_recordings ADD COLUMN mp4_status TEXT NOT NULL DEFAULT 'none';
ALTER TABLE mm_recordings ADD COLUMN mp4_key TEXT;
"#;

/// Stream marker lifecycle (V031 parity for the SQLite dev/test backend).
///
/// Mirrors `migrations/V031__stream_marker_lifecycle.sql`: the terminal
/// state-event id + the monotonic marker publish counter on `mm_streams`.
/// SQLite lacks `ADD COLUMN IF NOT EXISTS`, so the runner treats the
/// "duplicate column name" error as a no-op for idempotency.
pub const V031_STREAM_MARKER_LIFECYCLE: &str = r#"
ALTER TABLE mm_streams ADD COLUMN ended_event_id TEXT;
ALTER TABLE mm_streams ADD COLUMN marker_generation INTEGER NOT NULL DEFAULT 1;
"#;

/// Share-link standing access posture (V058 parity for the SQLite dev/test
/// backend).
///
/// Only the `link_access` columns are mirrored here: the grants table
/// (`mm_share_grants`) is Postgres-only and lives solely in
/// `migrations/V058__share_links.sql`, like the V029 moderation tables.
/// SQLite lacks `ADD COLUMN IF NOT EXISTS`, so the runner treats the
/// "duplicate column name" error as a no-op for idempotency.
pub const V058_SHARE_LINKS: &str = r#"
ALTER TABLE mm_streams ADD COLUMN link_access TEXT NOT NULL DEFAULT 'members';
ALTER TABLE mm_recordings ADD COLUMN link_access TEXT NOT NULL DEFAULT 'members';
"#;

/// Paywall price columns (V059 parity for the SQLite dev/test backend).
///
/// Only the `paywall_price_sats` columns are mirrored here: the claims
/// table (`mm_paywall_claims`) is Postgres-only and lives solely in
/// `migrations/V059__paywall.sql`, like the V058 grants table. NULL = no
/// price set. SQLite lacks `ADD COLUMN IF NOT EXISTS`, so the runner
/// treats the "duplicate column name" error as a no-op for idempotency.
pub const V059_PAYWALL: &str = r#"
ALTER TABLE mm_streams ADD COLUMN paywall_price_sats INTEGER;
ALTER TABLE mm_recordings ADD COLUMN paywall_price_sats INTEGER;
"#;

/// Return all migrations in order.
/// ADR-0011 event names (V063 parity for the SQLite dev/test backend): the
/// current-name event ids on the stream row and the namespace history.
pub const V063_EVENT_NAMESPACES: &str = r#"
ALTER TABLE mm_streams ADD COLUMN current_state_event_id TEXT;
ALTER TABLE mm_streams ADD COLUMN current_ended_event_id TEXT;
CREATE TABLE IF NOT EXISTS mm_event_namespace_history (
    namespace        TEXT PRIMARY KEY,
    profile          TEXT NOT NULL DEFAULT 'v1',
    first_written_at TEXT NOT NULL
);
"#;

/// ADR-0011 room marker bookkeeping (V064 parity for SQLite).
pub const V064_ROOM_MARKER: &str = r#"
CREATE TABLE IF NOT EXISTS mm_room_marker (
    matrix_room_id TEXT PRIMARY KEY,
    event_id       TEXT NOT NULL,
    content_hash   TEXT NOT NULL,
    written_at     TEXT NOT NULL,
    pin_hash       TEXT
);
"#;

/// Media path state per stream (V066 parity for SQLite). Only the column:
/// `mm_fleet_relay_feeds` is Postgres-only, like the rest of the fleet.
pub const V066_MEDIA_PATH: &str = r#"
ALTER TABLE mm_streams ADD COLUMN media_path TEXT NOT NULL DEFAULT 'core';
"#;

/// When a stream's relays were stopped (V067 parity for SQLite). Only the
/// column: the wallet, notice and account-room tables are Postgres-only.
pub const V067_STREAMER_CREDITS: &str = r#"
ALTER TABLE mm_streams ADD COLUMN relays_stopped_at TEXT;
"#;

/// The stream pause mark (V068 parity for SQLite). Only the columns: the
/// marker table and the index are Postgres-only.
pub const V068_STREAM_PAUSE: &str = r#"
ALTER TABLE mm_streams ADD COLUMN paused_since TEXT;
ALTER TABLE mm_streams ADD COLUMN pause_reason TEXT;
"#;

/// Discovery metadata (V069 parity for SQLite): category/tags/language/
/// rating columns on streams and recordings. Tags are a JSON array in
/// TEXT here; Postgres uses TEXT[].
pub const V069_STREAM_METADATA: &str = r#"
ALTER TABLE mm_streams ADD COLUMN category_id TEXT;
ALTER TABLE mm_streams ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
ALTER TABLE mm_streams ADD COLUMN language TEXT;
ALTER TABLE mm_streams ADD COLUMN content_rating TEXT NOT NULL DEFAULT 'general';
ALTER TABLE mm_streams ADD COLUMN rating_forced INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mm_recordings ADD COLUMN category_id TEXT;
ALTER TABLE mm_recordings ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
ALTER TABLE mm_recordings ADD COLUMN language TEXT;
ALTER TABLE mm_recordings ADD COLUMN content_rating TEXT NOT NULL DEFAULT 'general';
ALTER TABLE mm_recordings ADD COLUMN rating_forced INTEGER NOT NULL DEFAULT 0;
"#;

/// Discoverability switch (V070 parity for SQLite). The catalogue table
/// itself is Postgres-only, like follow rooms.
pub const V070_PUBLIC_CATALOGUE: &str = r#"
ALTER TABLE mm_streams ADD COLUMN discoverable INTEGER NOT NULL DEFAULT 1;
"#;

/// The "Allow Lightning tips" go-live switch (V079 parity for SQLite).
pub const V079_STREAM_ALLOW_LIGHTNING_TIPS: &str = r#"
ALTER TABLE mm_streams ADD COLUMN allow_lightning_tips INTEGER NOT NULL DEFAULT 1;
"#;

/// The most seats a stream had at one time (V087 parity for SQLite).
pub const V087_PEAK_PARTICIPANTS: &str = r#"
ALTER TABLE mm_streams ADD COLUMN peak_participants INTEGER NOT NULL DEFAULT 0;
UPDATE mm_streams SET peak_participants = participant_count
 WHERE peak_participants < participant_count;
"#;

pub fn all_migrations() -> Vec<(&'static str, &'static str)> {
    vec![
        ("V001_initial", V001_INITIAL),
        ("V002_recordings", V002_RECORDINGS),
        ("V003_e2ee", V003_E2EE),
        ("V026_content_tier_gates", V026_CONTENT_TIER_GATES),
        ("V029_recordings_hidden", V029_RECORDINGS_HIDDEN),
        ("V030_recording_mp4", V030_RECORDING_MP4),
        ("V031_stream_marker_lifecycle", V031_STREAM_MARKER_LIFECYCLE),
        ("V058_share_links", V058_SHARE_LINKS),
        ("V059_paywall", V059_PAYWALL),
        ("V063_event_namespaces", V063_EVENT_NAMESPACES),
        ("V064_room_marker", V064_ROOM_MARKER),
        ("V066_media_path", V066_MEDIA_PATH),
        ("V067_streamer_credits", V067_STREAMER_CREDITS),
        ("V068_stream_pause", V068_STREAM_PAUSE),
        ("V069_stream_metadata", V069_STREAM_METADATA),
        ("V070_public_catalogue", V070_PUBLIC_CATALOGUE),
        ("V079_stream_allow_lightning_tips", V079_STREAM_ALLOW_LIGHTNING_TIPS),
        ("V087_peak_participants", V087_PEAK_PARTICIPANTS),
    ]
}
