//! OBS overlay tokens + event queue (V074, TWITCH-58/59).
//!
//! One token per creator, hash-only at rest (V061 ingest-key precedent):
//! the plaintext is returned once by the create/rotate API call and exists
//! nowhere in the database. The token authenticates only the overlay SSE
//! stream for its own creator; it carries no Matrix credentials and cannot
//! read chat or any room.

use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

/// Human-facing token prefix; the full token is `mm_overlay_` + 64 hex.
pub const TOKEN_PREFIX: &str = "mm_overlay_";
const DISPLAY_PREFIX_LEN: usize = 19; // `mm_overlay_` + 8 hex
pub const DEFAULT_KINDS: &str = "tip,subscription,test";

#[derive(Debug, Clone, PartialEq)]
pub struct OverlayTokenRow {
    pub creator_user_id: String,
    pub token_prefix: String,
    pub room_id: Option<String>,
    pub kinds: String,
    pub settings: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
    pub revoked_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedToken {
    pub plaintext: String,
    pub token_hash: String,
    pub token_prefix: String,
}

pub fn generate_token() -> GeneratedToken {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let plaintext = format!("{TOKEN_PREFIX}{}", hex_encode(&bytes));
    let token_prefix = plaintext[..DISPLAY_PREFIX_LEN].to_string();
    GeneratedToken {
        token_hash: hash_token(&plaintext),
        plaintext,
        token_prefix,
    }
}

pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex_encode(&h.finalize())
}

pub fn mask(token_prefix: &str) -> String {
    format!("{token_prefix}\u{2026}")
}

pub fn is_well_formed(token: &str) -> bool {
    token.len() == TOKEN_PREFIX.len() + 64
        && token.starts_with(TOKEN_PREFIX)
        && token[TOKEN_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn row_to_token(r: &sqlx::postgres::PgRow) -> OverlayTokenRow {
    OverlayTokenRow {
        creator_user_id: r.try_get("creator_user_id").unwrap_or_default(),
        token_prefix: r.try_get("token_prefix").unwrap_or_default(),
        room_id: r.try_get("room_id").unwrap_or(None),
        kinds: r
            .try_get("kinds")
            .unwrap_or_else(|_| DEFAULT_KINDS.to_string()),
        settings: r
            .try_get("settings")
            .unwrap_or(serde_json::Value::Null),
        created_at: r
            .try_get("created_at")
            .unwrap_or_else(|_| chrono::Utc::now()),
        last_used_at: r.try_get("last_used_at").unwrap_or(None),
        revoked_at: r.try_get("revoked_at").unwrap_or(None),
    }
}

const TOKEN_COLS: &str =
    "creator_user_id, token_prefix, room_id, kinds, settings, created_at, last_used_at, revoked_at";

pub async fn get_for_creator(
    pool: &PgPool,
    creator_user_id: &str,
) -> Result<Option<OverlayTokenRow>, sqlx::Error> {
    let row = sqlx::query(&format!(
        "SELECT {TOKEN_COLS} FROM mm_overlay_tokens WHERE creator_user_id = $1"
    ))
    .bind(creator_user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_token))
}

/// Create the creator's token or atomically replace it (rotation clears
/// revocation; the old hash stops resolving as soon as this commits).
pub async fn upsert_token(
    pool: &PgPool,
    creator_user_id: &str,
    token: &GeneratedToken,
    room_id: Option<&str>,
) -> Result<OverlayTokenRow, sqlx::Error> {
    let row = sqlx::query(&format!(
        "INSERT INTO mm_overlay_tokens (id, creator_user_id, token_hash, token_prefix, room_id)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (creator_user_id) DO UPDATE
            SET token_hash = EXCLUDED.token_hash,
                token_prefix = EXCLUDED.token_prefix,
                room_id = COALESCE(EXCLUDED.room_id, mm_overlay_tokens.room_id),
                revoked_at = NULL,
                last_used_at = NULL,
                updated_at = now()
         RETURNING {TOKEN_COLS}"
    ))
    .bind(uuid::Uuid::new_v4())
    .bind(creator_user_id)
    .bind(&token.token_hash)
    .bind(&token.token_prefix)
    .bind(room_id)
    .fetch_one(pool)
    .await?;
    Ok(row_to_token(&row))
}

/// Idempotent revoke; `false` when no token ever existed.
pub async fn revoke(pool: &PgPool, creator_user_id: &str) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE mm_overlay_tokens SET revoked_at = now(), updated_at = now()
         WHERE creator_user_id = $1 AND revoked_at IS NULL",
    )
    .bind(creator_user_id)
    .execute(pool)
    .await?
    .rows_affected();
    if n > 0 {
        return Ok(true);
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_overlay_tokens WHERE creator_user_id = $1)",
    )
    .bind(creator_user_id)
    .fetch_one(pool)
    .await?;
    Ok(exists)
}

/// Replace kinds/settings without touching the secret. `false` when the
/// creator has no token row.
pub async fn update_config(
    pool: &PgPool,
    creator_user_id: &str,
    kinds: Option<&str>,
    settings: Option<&serde_json::Value>,
    room_id: Option<Option<&str>>,
) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE mm_overlay_tokens SET
            kinds = COALESCE($2, kinds),
            settings = COALESCE($3, settings),
            room_id = CASE WHEN $4 THEN $5 ELSE room_id END,
            updated_at = now()
         WHERE creator_user_id = $1",
    )
    .bind(creator_user_id)
    .bind(kinds)
    .bind(settings)
    .bind(room_id.is_some())
    .bind(room_id.flatten())
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Resolve a presented token to its creator row. Unknown, rotated-away and
/// revoked tokens all return `None` indistinguishably.
pub async fn resolve_token(
    pool: &PgPool,
    presented: &str,
) -> Result<Option<OverlayTokenRow>, sqlx::Error> {
    if !is_well_formed(presented) {
        return Ok(None);
    }
    let row = sqlx::query(&format!(
        "SELECT {TOKEN_COLS} FROM mm_overlay_tokens
         WHERE token_hash = $1 AND revoked_at IS NULL"
    ))
    .bind(hash_token(presented))
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_token))
}

pub async fn touch_last_used(pool: &PgPool, creator_user_id: &str) {
    let _ = sqlx::query(
        "UPDATE mm_overlay_tokens SET last_used_at = now() WHERE creator_user_id = $1",
    )
    .bind(creator_user_id)
    .execute(pool)
    .await;
}

// ── Event queue ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct OverlayEvent {
    pub id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn append_event(
    pool: &PgPool,
    creator_user_id: &str,
    kind: &str,
    payload: &serde_json::Value,
) -> Result<i64, sqlx::Error> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO mm_overlay_events (creator_user_id, kind, payload) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(creator_user_id)
    .bind(kind)
    .bind(payload)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Events for one creator after `after_id`, oldest first, kind-filtered.
pub async fn events_after(
    pool: &PgPool,
    creator_user_id: &str,
    after_id: i64,
    kinds: &[&str],
    limit: i64,
) -> Result<Vec<OverlayEvent>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, kind, payload, created_at FROM mm_overlay_events
         WHERE creator_user_id = $1 AND id > $2 AND kind = ANY($3)
         ORDER BY id ASC LIMIT $4",
    )
    .bind(creator_user_id)
    .bind(after_id)
    .bind(kinds)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| OverlayEvent {
            id: r.try_get("id").unwrap_or_default(),
            kind: r.try_get("kind").unwrap_or_default(),
            payload: r.try_get("payload").unwrap_or(serde_json::Value::Null),
            created_at: r
                .try_get("created_at")
                .unwrap_or_else(|_| chrono::Utc::now()),
        })
        .collect())
}

/// Newest event id for a creator (SSE cursor bootstrap), 0 when none.
pub async fn latest_event_id(pool: &PgPool, creator_user_id: &str) -> Result<i64, sqlx::Error> {
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(id) FROM mm_overlay_events WHERE creator_user_id = $1",
    )
    .bind(creator_user_id)
    .fetch_one(pool)
    .await?;
    Ok(id.unwrap_or(0))
}
