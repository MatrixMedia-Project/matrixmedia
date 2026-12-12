//! Labelled scoped creator keys (V080, plugin platform Phase 1).
//!
//! Many labelled, scoped, individually revocable keys per creator, beside the
//! single primary stream key in [`crate::ingest_db`] (V061), which stays
//! bit-identical. Resolve consults the primary key first and this table only
//! on a primary miss. Storage follows V061: only the SHA-256 hash of a key is
//! stored ([`ingest_db::hash_key`]); the plaintext leaves the server once, in
//! the create/rotate response.
//!
//! Key shapes: a key whose scopes include [`SCOPE_INGEST_PUBLISH`] is minted by
//! [`ingest_db::generate_key`] (`mm_live_` + 64 hex), so encoders and the WHIP
//! edge see one shape. Any other key is [`LABELLED_NON_INGEST_PREFIX`] + 64
//! lowercase hex, accepted by [`is_well_formed_labelled`].
//!
//! Lifecycle: `active` → `revoked` (revoke) or `expired` (`expires_at` passed;
//! derived, never stored). Rotate replaces the hash in one statement and
//! clears `revoked_at`. Revoked rows are retained and listed; there is no
//! delete. Every function is scoped by the creator except the resolve path,
//! which looks a presented key up by hash.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::ingest_db::{self, GeneratedKey};

/// Most active (non-revoked, non-expired) labelled keys a creator may hold.
/// Checked count-then-insert, so two racing creates can pass at 24 → 26; the
/// cap is an abuse/UX bound, not a security boundary (accepted, spec R3).
pub const MAX_ACTIVE_KEYS_PER_CREATOR: usize = 25;

/// Publish media through the WHIP edge (resolve accepts the key).
pub const SCOPE_INGEST_PUBLISH: &str = "ingest.publish";
/// Read analytics. Mintable, but authenticates nothing yet.
pub const SCOPE_ANALYTICS_READ: &str = "analytics.read";

/// Scopes a labelled key may carry, in canonical order. Grows additively as
/// later phases add consumers; stored rows are unaffected.
pub const KNOWN_SCOPES: &[&str] = &[SCOPE_INGEST_PUBLISH, SCOPE_ANALYTICS_READ];

/// Prefix of keys without `ingest.publish`; the full key is this + 64 hex.
pub const LABELLED_NON_INGEST_PREFIX: &str = "mm_key_";

/// Longest label, in characters, after trimming.
pub const MAX_LABEL_CHARS: usize = 80;

/// How much of a key is kept for masked display (as V061).
const DISPLAY_PREFIX_LEN: usize = 16;

/// A labelled key as stored. Never carries the plaintext key or its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorKeyRow {
    pub id: Uuid,
    pub creator_user_id: String,
    pub label: String,
    pub key_prefix: String,
    pub scopes: Vec<String>,
    pub default_room_id: Option<String>,
    pub plugin_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl CreatorKeyRow {
    /// The key's derived state at `now`.
    pub fn state(&self, now: DateTime<Utc>) -> KeyState {
        key_state(self.revoked_at, self.expires_at, now)
    }
}

/// A validated create request: `scopes` already canonical, `label` trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCreatorKey {
    pub label: String,
    pub scopes: Vec<String>,
    pub default_room_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Derived key state. Never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyState {
    Active,
    Revoked,
    Expired,
}

impl KeyState {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyState::Active => "active",
            KeyState::Revoked => "revoked",
            KeyState::Expired => "expired",
        }
    }
}

/// Revoked wins over expired: revocation is the owner's explicit act.
pub fn key_state(
    revoked_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> KeyState {
    if revoked_at.is_some() {
        KeyState::Revoked
    } else if expires_at.is_some_and(|t| t <= now) {
        KeyState::Expired
    } else {
        KeyState::Active
    }
}

/// Why a requested scope list was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    Empty,
    Unknown(String),
    Duplicate(String),
}

impl std::fmt::Display for ScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScopeError::Empty => write!(f, "scopes must name at least one scope"),
            ScopeError::Unknown(s) => write!(
                f,
                "unknown scope {s:?}; known scopes: {}",
                KNOWN_SCOPES.join(", ")
            ),
            ScopeError::Duplicate(s) => write!(f, "duplicate scope {s:?}"),
        }
    }
}

impl std::error::Error for ScopeError {}

/// Trim each scope, refuse empty/unknown/duplicate, and sort into the order
/// of [`KNOWN_SCOPES`], so the stored set is stable and comparable.
pub fn canonical_scopes(input: &[String]) -> Result<Vec<String>, ScopeError> {
    if input.is_empty() {
        return Err(ScopeError::Empty);
    }
    let mut picked = vec![false; KNOWN_SCOPES.len()];
    for raw in input {
        let scope = raw.trim();
        let Some(i) = KNOWN_SCOPES.iter().position(|k| *k == scope) else {
            return Err(ScopeError::Unknown(scope.to_string()));
        };
        if picked[i] {
            return Err(ScopeError::Duplicate(scope.to_string()));
        }
        picked[i] = true;
    }
    Ok(KNOWN_SCOPES
        .iter()
        .zip(picked)
        .filter(|(_, p)| *p)
        .map(|(s, _)| (*s).to_string())
        .collect())
}

/// True when `scopes` contains `scope`.
pub fn has_scope(scopes: &[String], scope: &str) -> bool {
    scopes.iter().any(|s| s == scope)
}

/// Stored form of a canonical scope set (scopes contain no commas).
pub fn join_scope_set(scopes: &[String]) -> String {
    scopes.join(",")
}

/// Parse a stored scope set back.
pub fn parse_scope_set(stored: &str) -> Vec<String> {
    stored
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Mint a key for `scopes`. A key that may publish is an ingest key
/// (`mm_live_`, from [`ingest_db::generate_key`]); anything else gets the
/// `mm_key_` prefix on the same 256 random bits, re-hashed.
pub fn generate_scoped_key(scopes: &[String]) -> GeneratedKey {
    let ingest = ingest_db::generate_key();
    if has_scope(scopes, SCOPE_INGEST_PUBLISH) {
        return ingest;
    }
    let random_hex = &ingest.plaintext[ingest_db::KEY_PREFIX.len()..];
    let plaintext = format!("{LABELLED_NON_INGEST_PREFIX}{random_hex}");
    GeneratedKey {
        key_hash: ingest_db::hash_key(&plaintext),
        key_prefix: plaintext[..DISPLAY_PREFIX_LEN].to_string(),
        plaintext,
    }
}

/// True when `key` is exactly `mm_key_` + 64 lowercase hex, the shape
/// [`generate_scoped_key`] mints for non-ingest keys.
pub fn is_well_formed_labelled(key: &str) -> bool {
    key.len() == LABELLED_NON_INGEST_PREFIX.len() + 64
        && key.starts_with(LABELLED_NON_INGEST_PREFIX)
        && key[LABELLED_NON_INGEST_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Every column but `key_hash`, which never leaves the database.
const COLUMNS: &str = "id, creator_user_id, label, key_prefix, scopes, default_room_id, plugin_id,
     created_at, last_used_at, expires_at, revoked_at";

fn row_to_key(r: &sqlx::postgres::PgRow) -> Result<CreatorKeyRow, sqlx::Error> {
    Ok(CreatorKeyRow {
        id: r.try_get("id")?,
        creator_user_id: r.try_get("creator_user_id")?,
        label: r.try_get("label")?,
        key_prefix: r.try_get("key_prefix")?,
        scopes: parse_scope_set(&r.try_get::<String, _>("scopes")?),
        default_room_id: r.try_get("default_room_id")?,
        plugin_id: r.try_get("plugin_id")?,
        created_at: r.try_get("created_at")?,
        last_used_at: r.try_get("last_used_at")?,
        expires_at: r.try_get("expires_at")?,
        revoked_at: r.try_get("revoked_at")?,
    })
}

/// Insert a new labelled key. The caller has already checked suspension,
/// shape, the ingest-room rule and the cap.
pub async fn create_key(
    pool: &PgPool,
    creator_user_id: &str,
    key: &GeneratedKey,
    new: &NewCreatorKey,
) -> Result<CreatorKeyRow, sqlx::Error> {
    let row = sqlx::query(&format!(
        "INSERT INTO mm_creator_keys
            (id, creator_user_id, label, key_hash, key_prefix, scopes, default_room_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING {COLUMNS}"
    ))
    .bind(Uuid::new_v4())
    .bind(creator_user_id)
    .bind(&new.label)
    .bind(&key.key_hash)
    .bind(&key.key_prefix)
    .bind(join_scope_set(&new.scopes))
    .bind(new.default_room_id.as_deref())
    .bind(new.expires_at)
    .fetch_one(pool)
    .await?;
    row_to_key(&row)
}

/// All of the creator's labelled keys, revoked and expired included, newest
/// first.
pub async fn list_for_creator(
    pool: &PgPool,
    creator_user_id: &str,
) -> Result<Vec<CreatorKeyRow>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM mm_creator_keys
         WHERE creator_user_id = $1
         ORDER BY created_at DESC, id"
    ))
    .bind(creator_user_id)
    .fetch_all(pool)
    .await?
    .iter()
    .map(row_to_key)
    .collect()
}

/// One of the creator's keys by id; `None` when it does not exist or belongs
/// to someone else (indistinguishable by design).
pub async fn get_owned(
    pool: &PgPool,
    creator_user_id: &str,
    id: Uuid,
) -> Result<Option<CreatorKeyRow>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM mm_creator_keys WHERE id = $1 AND creator_user_id = $2"
    ))
    .bind(id)
    .bind(creator_user_id)
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(row_to_key)
    .transpose()
}

/// The creator's active keys: not revoked and not expired. The cap input.
pub async fn count_active(pool: &PgPool, creator_user_id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM mm_creator_keys
         WHERE creator_user_id = $1 AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(creator_user_id)
    .fetch_one(pool)
    .await
}

/// Replace the key's hash in one statement, clearing revocation and the
/// last-used stamp: the old key stops resolving when this commits. `None`
/// when the creator owns no row with that id, or the row has expired
/// (checked in the same statement, so an expiry that lands after the
/// caller's read cannot be rotated into a dead-on-arrival key).
pub async fn rotate_key(
    pool: &PgPool,
    creator_user_id: &str,
    id: Uuid,
    key: &GeneratedKey,
) -> Result<Option<CreatorKeyRow>, sqlx::Error> {
    sqlx::query(&format!(
        "UPDATE mm_creator_keys
            SET key_hash = $3, key_prefix = $4, revoked_at = NULL, last_used_at = NULL
          WHERE id = $1 AND creator_user_id = $2
            AND (expires_at IS NULL OR expires_at > now())
          RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(creator_user_id)
    .bind(&key.key_hash)
    .bind(&key.key_prefix)
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(row_to_key)
    .transpose()
}

/// Revoke one of the creator's keys. Idempotent: an already-revoked owned
/// row is `true`; `false` only when the creator owns no row with that id.
pub async fn revoke_key(
    pool: &PgPool,
    creator_user_id: &str,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE mm_creator_keys SET revoked_at = now()
         WHERE id = $1 AND creator_user_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(creator_user_id)
    .execute(pool)
    .await?
    .rows_affected();
    if n > 0 {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_creator_keys WHERE id = $1 AND creator_user_id = $2)",
    )
    .bind(id)
    .bind(creator_user_id)
    .fetch_one(pool)
    .await
}

/// Resolve a presented key to its labelled row. One statement: unknown,
/// rotated-away, revoked and expired keys all return `None`. The scope check
/// is the caller's.
pub async fn resolve_labelled_key(
    pool: &PgPool,
    presented_key: &str,
) -> Result<Option<CreatorKeyRow>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM mm_creator_keys
         WHERE key_hash = $1 AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > now())"
    ))
    .bind(ingest_db::hash_key(presented_key))
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(row_to_key)
    .transpose()
}

/// Stamp last-used on one labelled key after a successful resolve.
/// Best-effort by contract: callers log and continue on error.
pub async fn touch_labelled_last_used(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE mm_creator_keys SET last_used_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_db;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn scopes_canonical_order() {
        assert_eq!(
            canonical_scopes(&s(&["analytics.read", "ingest.publish"])).unwrap(),
            s(&["ingest.publish", "analytics.read"])
        );
    }

    #[test]
    fn scopes_reject_duplicate() {
        assert!(matches!(
            canonical_scopes(&s(&["ingest.publish", " ingest.publish"])),
            Err(ScopeError::Duplicate(_))
        ));
    }

    #[test]
    fn scopes_reject_unknown() {
        for unknown in [
            "jobs.submit",
            "webhooks.manage",
            "overlay.read",
            "",
            "INGEST.PUBLISH",
        ] {
            assert!(
                matches!(
                    canonical_scopes(&s(&[unknown])),
                    Err(ScopeError::Unknown(_))
                ),
                "{unknown:?}"
            );
        }
    }

    #[test]
    fn scopes_reject_empty() {
        assert_eq!(canonical_scopes(&[]), Err(ScopeError::Empty));
    }

    #[test]
    fn scopes_trim() {
        assert_eq!(
            canonical_scopes(&s(&["  ingest.publish\t"])).unwrap(),
            s(&["ingest.publish"])
        );
    }

    #[test]
    fn analytics_scope_accepted() {
        assert_eq!(
            canonical_scopes(&s(&["analytics.read"])).unwrap(),
            s(&["analytics.read"])
        );
    }

    #[test]
    fn has_scope_publish() {
        assert!(has_scope(&s(&["ingest.publish"]), SCOPE_INGEST_PUBLISH));
        assert!(!has_scope(&s(&["analytics.read"]), SCOPE_INGEST_PUBLISH));
        assert!(has_scope(
            &s(&["ingest.publish", "analytics.read"]),
            SCOPE_ANALYTICS_READ
        ));
    }

    #[test]
    fn known_scopes_are_the_phase_one_pair() {
        assert_eq!(KNOWN_SCOPES, ["ingest.publish", "analytics.read"]);
        assert_eq!(MAX_ACTIVE_KEYS_PER_CREATOR, 25);
    }

    #[test]
    fn ingest_key_has_mm_live_shape() {
        for scopes in [
            s(&["ingest.publish"]),
            s(&["ingest.publish", "analytics.read"]),
        ] {
            let k = generate_scoped_key(&scopes);
            assert!(ingest_db::is_well_formed(&k.plaintext), "{scopes:?}");
            assert!(!is_well_formed_labelled(&k.plaintext));
            assert_eq!(k.key_hash, ingest_db::hash_key(&k.plaintext));
            assert_eq!(k.key_prefix, k.plaintext[..16]);
        }
    }

    #[test]
    fn analytics_key_has_mm_key_shape() {
        let a = generate_scoped_key(&s(&["analytics.read"]));
        let b = generate_scoped_key(&s(&["analytics.read"]));
        assert!(a.plaintext.starts_with("mm_key_"));
        assert_eq!(a.plaintext.len(), "mm_key_".len() + 64);
        assert!(is_well_formed_labelled(&a.plaintext));
        assert_ne!(a.plaintext, b.plaintext);
        assert_eq!(a.key_hash, ingest_db::hash_key(&a.plaintext));
        assert_eq!(a.key_hash.len(), 64);
        assert!(!a.key_hash.contains(&a.plaintext));
        assert_eq!(a.key_prefix, a.plaintext[..16]);
        assert!(!ingest_db::mask(&a.key_prefix).contains(&a.plaintext[16..]));
    }

    #[test]
    fn mm_key_shape_rejected_by_ingest_is_well_formed() {
        let a = generate_scoped_key(&s(&["analytics.read"]));
        assert!(!ingest_db::is_well_formed(&a.plaintext));
    }

    #[test]
    fn uppercase_hex_rejected_both() {
        let upper = "A".repeat(64);
        assert!(!is_well_formed_labelled(&format!("mm_key_{upper}")));
        assert!(!ingest_db::is_well_formed(&format!("mm_live_{upper}")));
    }

    #[test]
    fn labelled_shape_is_exact() {
        let hex = "a".repeat(64);
        assert!(is_well_formed_labelled(&format!("mm_key_{hex}")));
        assert!(!is_well_formed_labelled(&format!(
            "mm_key_{}",
            "a".repeat(63)
        )));
        assert!(!is_well_formed_labelled(&format!(
            "mm_key_{}",
            "a".repeat(65)
        )));
        assert!(!is_well_formed_labelled(&format!(" mm_key_{hex}")));
        assert!(!is_well_formed_labelled(&format!("mm_key_{hex} ")));
        assert!(!is_well_formed_labelled(&format!(
            "mm_key_{}g",
            "a".repeat(63)
        )));
        assert!(!is_well_formed_labelled(&format!("mm_live_{hex}")));
        assert!(!is_well_formed_labelled(""));
    }

    #[test]
    fn stored_scope_set_round_trips() {
        let canon = canonical_scopes(&s(&["analytics.read", "ingest.publish"])).unwrap();
        assert_eq!(parse_scope_set(&join_scope_set(&canon)), canon);
        assert_eq!(join_scope_set(&canon), "ingest.publish,analytics.read");
    }

    #[test]
    fn state_is_derived_revoked_first() {
        let now = chrono::Utc::now();
        let past = Some(now - chrono::Duration::seconds(1));
        let future = Some(now + chrono::Duration::hours(1));
        assert_eq!(key_state(None, None, now), KeyState::Active);
        assert_eq!(key_state(None, future, now), KeyState::Active);
        assert_eq!(key_state(None, past, now), KeyState::Expired);
        assert_eq!(key_state(None, Some(now), now), KeyState::Expired);
        assert_eq!(key_state(Some(now), None, now), KeyState::Revoked);
        assert_eq!(key_state(Some(now), past, now), KeyState::Revoked);
        assert_eq!(KeyState::Active.as_str(), "active");
        assert_eq!(KeyState::Revoked.as_str(), "revoked");
        assert_eq!(KeyState::Expired.as_str(), "expired");
    }
}
