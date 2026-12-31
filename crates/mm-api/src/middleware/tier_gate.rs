//! Per-tier permission gate.
//!
//! Resolves the effective [`TierPermissions`] for a `(subscriber, room)` pair
//! and enforces a single capability against it. The result is cached for 60s in
//! `AppState::permissions_cache` so tier/permission edits propagate within a
//! minute without a realtime push (the V1 contract). A subscription that starts
//! or ends is visible at once: every path that changes one calls
//! [`invalidate_subscription`].
//!
//! ## Resolution rule
//! 1. Find the subscriber's highest-level active subscription that covers this
//!    room (the room's own first, then a creator-wide one) and use that tier's
//!    `permissions` blob. A creator-wide tier covers every room of its creator,
//!    also on an older row that names the room it was bought in.
//! 2. If there is no active subscription, fall back to the room's Spectator
//!    tier (tier_level 0) permissions.
//! 3. If neither exists (e.g. monetization disabled, or no PG pool), fail open
//!    to [`TierPermissions::spectator_default`] — read + tip — so unmonetized
//!    rooms keep working exactly as before.
//!
//! This reconciles with the legacy `mm_content_gates` / `min_tier` system:
//! `require_permission` governs *capabilities* (send, react, join, watch),
//! while the numeric `min_tier_level` check (B's column / the legacy gate)
//! governs *which paid tier* may access a specific stream/recording. Handlers
//! apply both where relevant.

use std::time::Duration;

use mm_core::error::{ErrorCode, MMError};
use mm_core::permissions::TierPermissions;

use crate::error::ApiError;
use crate::state::SharedState;

/// Resolve the effective permissions for `(subscriber, room_id)`, going through
/// the 60s cache. `creator_user_id` is the room owner / tier author whose
/// ladder governs the room.
pub async fn effective_permissions(
    state: &SharedState,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> Result<TierPermissions, ApiError> {
    Ok(effective_permissions_in(
        &state.permissions_cache,
        state.payments_pool(),
        subscriber_user_id,
        creator_user_id,
        room_id,
    )
    .await)
}

/// [`effective_permissions`] over the two things it reads, the cache and the
/// pool, for callers factored over their dependencies rather than the whole
/// state. A database that cannot be read counts as a spectator, for this one answer.
pub async fn effective_permissions_in(
    cache: &moka::future::Cache<(String, String), TierPermissions>,
    payments_pool: Option<&sqlx::PgPool>,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> TierPermissions {
    try_effective_permissions_in(cache, payments_pool, subscriber_user_id, creator_user_id, room_id)
        .await
        .unwrap_or_else(|e| spectator_for_want_of_an_answer(&e))
}

/// [`effective_permissions_in`], with an error when the database cannot be read. For the live
/// viewer gate (`client::authorize_viewer`), which also decides who has to go. Only answers
/// are remembered.
pub async fn try_effective_permissions_in(
    cache: &moka::future::Cache<(String, String), TierPermissions>,
    payments_pool: Option<&sqlx::PgPool>,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> Result<TierPermissions, MMError> {
    let key = (subscriber_user_id.to_owned(), room_id.to_owned());
    if let Some(cached) = cache.get(&key).await {
        return Ok(cached);
    }
    let resolved = match payments_pool {
        Some(pool) => {
            try_resolve_with_pool(pool, subscriber_user_id, creator_user_id, room_id)
                .await
                .map_err(|e| MMError::Database(e.to_string()))?
        }
        // No monetization backend — fail open to spectator (read + tip).
        None => TierPermissions::spectator_default(),
    };
    cache.insert(key, resolved).await;
    Ok(resolved)
}

fn spectator_for_want_of_an_answer(error: &dyn std::fmt::Display) -> TierPermissions {
    tracing::warn!(%error, "tier rights cannot be read, answering with a spectator's");
    TierPermissions::spectator_default()
}

/// Enforce a single capability for `(subscriber, room)`. Returns
/// [`ErrorCode::PermissionDenied`] (403) when the predicate is not satisfied, and a
/// database error when that cannot be found out.
pub async fn require_permission(
    state: &SharedState,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
    predicate: fn(&TierPermissions) -> bool,
) -> Result<(), ApiError> {
    require_permission_in(
        &state.permissions_cache,
        state.payments_pool(),
        subscriber_user_id,
        creator_user_id,
        room_id,
        predicate,
    )
    .await
}

/// [`require_permission`] over the cache and the pool; see
/// [`try_effective_permissions_in`].
pub async fn require_permission_in(
    cache: &moka::future::Cache<(String, String), TierPermissions>,
    payments_pool: Option<&sqlx::PgPool>,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
    predicate: fn(&TierPermissions) -> bool,
) -> Result<(), ApiError> {
    let perms = try_effective_permissions_in(
        cache,
        payments_pool,
        subscriber_user_id,
        creator_user_id,
        room_id,
    )
    .await?;
    if predicate(&perms) {
        Ok(())
    } else {
        Err(MMError::api(
            ErrorCode::PermissionDenied,
            "Your tier does not permit this action",
        )
        .into())
    }
}

/// Uncached resolution (the cache loader). Public for tests.
pub async fn resolve_effective_permissions(
    state: &SharedState,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> Result<TierPermissions, ApiError> {
    let Some(pool) = state.payments_pool() else {
        // No monetization backend — fail open to spectator (read + tip).
        return Ok(TierPermissions::spectator_default());
    };
    Ok(resolve_with_pool(pool, subscriber_user_id, creator_user_id, room_id).await)
}

/// The SQL resolution against a live pool, factored out so integration tests
/// can drive it directly without constructing a full `AppState`.
pub async fn resolve_with_pool(
    pool: &sqlx::PgPool,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> TierPermissions {
    try_resolve_with_pool(pool, subscriber_user_id, creator_user_id, room_id)
        .await
        .unwrap_or_else(|e| spectator_for_want_of_an_answer(&e))
}

/// [`resolve_with_pool`], with an error when the database cannot be read.
async fn try_resolve_with_pool(
    pool: &sqlx::PgPool,
    subscriber_user_id: &str,
    creator_user_id: &str,
    room_id: &str,
) -> Result<TierPermissions, sqlx::Error> {
    // 1. Highest active subscription that covers this room: one for the room,
    //    then a creator-wide one. The tier says what is creator-wide: rows from
    //    before `create_subscription` took the scope from the tier name the room
    //    a creator-wide tier was bought in, and are paid for every room.
    //    What is paid for counts before what is free: a free tier of the room
    //    must not take away what somebody pays for in all of them.
    //    The status/period predicate mirrors the EntitlementService contract
    //    exactly, including the past_due grace (TWITCH-70): keep the two in
    //    lockstep or the gate and the entitlement check will disagree.
    let active: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT t.permissions
           FROM mm_subscriptions s
           JOIN mm_subscription_tiers t ON t.id = s.tier_id
          WHERE s.subscriber_user_id = $1
            AND s.creator_user_id = $2
            AND (COALESCE(s.room_id, '') IN ($3, '') OR t.room_id IS NULL)
            AND ((s.status = 'active' AND s.current_period_end > now())
              OR (s.status = 'past_due'
                  AND s.past_due_since + ($4 || ' days')::interval > now()))
          ORDER BY s.is_free, (COALESCE(s.room_id, '') = $3) DESC, t.tier_level DESC
          LIMIT 1",
    )
    .bind(subscriber_user_id)
    .bind(creator_user_id)
    .bind(room_id)
    .bind(mm_payment::entitlement::PAST_DUE_GRACE_DAYS.to_string())
    .fetch_optional(pool)
    .await?;

    if let Some(blob) = active {
        return Ok(perms_from_blob(blob));
    }

    // 2. No active subscription → the room's Spectator tier (tier 0).
    let spectator: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT permissions FROM mm_subscription_tiers
          WHERE creator_user_id = $1
            AND COALESCE(room_id, '') = $2
            AND tier_level = 0
            AND is_active = true
          LIMIT 1",
    )
    .bind(creator_user_id)
    .bind(room_id)
    .fetch_optional(pool)
    .await?;

    Ok(match spectator {
        Some(blob) => perms_from_blob(blob),
        // 3. No Spectator row yet (not seeded) → fail open to spectator perms.
        None => TierPermissions::spectator_default(),
    })
}

/// Deserialize a stored permissions blob. An empty `{}` (the column default)
/// deserializes to all-false via `#[serde(default)]`; a corrupt blob falls back
/// to spectator perms rather than locking the user out.
fn perms_from_blob(blob: serde_json::Value) -> TierPermissions {
    serde_json::from_value(blob).unwrap_or_else(|_| TierPermissions::spectator_default())
}

/// The cache behind `AppState::permissions_cache`, keyed
/// `(subscriber_user_id, matrix_room_id)`.
pub type PermissionsCache = moka::future::Cache<(String, String), TierPermissions>;

/// Build the permissions cache: a 60s TTL, with invalidation closures enabled
/// so [`invalidate_subscription`] can drop every room of one subscriber.
pub fn new_permissions_cache() -> PermissionsCache {
    moka::future::Cache::builder()
        .max_capacity(50_000)
        .time_to_live(Duration::from_secs(60))
        .support_invalidation_closures()
        .build()
}

/// Invalidate the cached permissions for a `(subscriber, room)` pair. Call
/// after a subscription or tier-permission change to drop the ≤60s staleness
/// window for that user.
pub async fn invalidate(cache: &PermissionsCache, subscriber_user_id: &str, room_id: &str) {
    cache
        .invalidate(&(subscriber_user_id.to_owned(), room_id.to_owned()))
        .await;
}

/// Drop what a subscription's change of state makes stale, so the next gate
/// check re-resolves from the database. `room_id` is the subscription's own
/// scope: a room-scoped one touches only that room. A creator-wide one (`None`)
/// applies to every room of its creator, and since the key holds no creator,
/// every cached room of the subscriber goes; a needless re-resolve elsewhere is
/// cheap next to serving a paid (or cancelled) user the old answer.
pub async fn invalidate_subscription(
    cache: &PermissionsCache,
    subscriber_user_id: &str,
    room_id: Option<&str>,
) {
    if let Some(room_id) = room_id {
        return invalidate(cache, subscriber_user_id, room_id).await;
    }
    let subscriber = subscriber_user_id.to_owned();
    if let Err(e) = cache.invalidate_entries_if(move |key, _| key.0 == subscriber) {
        // Only a cache not built by `new_permissions_cache` lands here.
        tracing::error!(error = %e, "permissions cache cannot invalidate by subscriber; clearing it");
        cache.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(subscriber: &str, room: &str) -> (String, String) {
        (subscriber.to_owned(), room.to_owned())
    }

    /// No database there: every read fails, soon.
    fn lost_database() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://nobody@127.0.0.1:9/none")
            .unwrap()
    }

    /// Taken for an answer, "cannot be read" would be "no subscription", for a minute and for
    /// everybody who asks.
    #[tokio::test]
    async fn rights_that_cannot_be_read_are_an_error_and_are_not_remembered() {
        let cache = new_permissions_cache();
        let lost = lost_database();
        let answer =
            try_effective_permissions_in(&cache, Some(&lost), "@bob:s", "@host:s", "!a:s").await;
        assert!(matches!(answer, Err(MMError::Database(_))), "{answer:?}");

        // Whoever has to decide now goes on with a spectator's rights, once.
        let perms =
            effective_permissions_in(&cache, Some(&lost), "@bob:s", "@host:s", "!a:s").await;
        assert_eq!(perms, TierPermissions::spectator_default());
        assert!(cache.get(&key("@bob:s", "!a:s")).await.is_none(), "not remembered");
    }

    #[tokio::test]
    async fn a_creator_wide_change_drops_every_room_of_that_subscriber_and_no_one_else() {
        let cache = new_permissions_cache();
        let perms = TierPermissions::spectator_default();
        for k in [
            key("@bob:s", "!a:s"),
            key("@bob:s", "!b:s"),
            key("@carol:s", "!a:s"),
        ] {
            cache.insert(k, perms).await;
        }

        invalidate_subscription(&cache, "@bob:s", None).await;

        assert!(cache.get(&key("@bob:s", "!a:s")).await.is_none());
        assert!(cache.get(&key("@bob:s", "!b:s")).await.is_none());
        assert!(
            cache.get(&key("@carol:s", "!a:s")).await.is_some(),
            "another subscriber's entries stay cached"
        );
    }
}
