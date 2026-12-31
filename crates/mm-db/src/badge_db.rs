//! Chat badge data (Twitch P0 #6, TWITCH-63/64).
//!
//! Badges are derived on the content server — never read from message
//! content: creator/moderator from room power levels (resolved by the API
//! layer against the homeserver), subscriber from the active subscription
//! row joined to its tier. The opt-out lives here too: subscription status
//! becomes room-visible through badges, so hiding must be enforceable for
//! every requester.

use sqlx::{PgPool, Row};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierBadge {
    pub subscriber_user_id: String,
    pub tier_name: String,
    pub tier_level: i32,
    pub badge_url: Option<String>,
}

/// Active subscriptions of `user_ids` to `creator_user_id`, highest tier
/// first per user (a user holds at most one active row per creator in
/// practice; ORDER BY keeps the answer deterministic if data says else).
/// Cancelled/expired/incomplete rows confer no badge: the badge drops when
/// the entitlement ends (status leaves `active`, or the period has run out
/// while still marked active past its end). A tier that the creator lets people
/// into gives none: who is in it is nobody else's business.
pub async fn active_tier_badges(
    pool: &PgPool,
    creator_user_id: &str,
    user_ids: &[&str],
) -> Result<Vec<TierBadge>, sqlx::Error> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT s.subscriber_user_id, t.name AS tier_name, t.tier_level, t.badge_url
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON t.id = s.tier_id
         WHERE s.creator_user_id = $1
           AND s.subscriber_user_id = ANY($2)
           AND NOT t.needs_approval
           AND ((s.status = 'active' AND s.current_period_end > now())
             OR (s.status = 'past_due'
                 AND s.past_due_since + interval '3 days' > now()))
         ORDER BY s.subscriber_user_id, t.tier_level DESC",
    )
    .bind(creator_user_id)
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    let mut out: Vec<TierBadge> = Vec::new();
    for r in &rows {
        let user: String = r.try_get("subscriber_user_id").unwrap_or_default();
        if out.iter().any(|b| b.subscriber_user_id == user) {
            continue; // highest tier first wins
        }
        out.push(TierBadge {
            subscriber_user_id: user,
            tier_name: r.try_get("tier_name").unwrap_or_default(),
            tier_level: r.try_get("tier_level").unwrap_or_default(),
            badge_url: r.try_get("badge_url").unwrap_or(None),
        });
    }
    Ok(out)
}

/// Whether the user hides their tier badge. Absence of a row means visible.
pub async fn hides_tier_badge(pool: &PgPool, user_id: &str) -> Result<bool, sqlx::Error> {
    let hidden: Option<bool> =
        sqlx::query_scalar("SELECT hide_tier_badge FROM mm_badge_prefs WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(hidden.unwrap_or(false))
}

/// The subset of `user_ids` that hides their tier badge.
pub async fn hidden_users(
    pool: &PgPool,
    user_ids: &[&str],
) -> Result<Vec<String>, sqlx::Error> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT user_id FROM mm_badge_prefs WHERE hide_tier_badge AND user_id = ANY($1)",
    )
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn set_hide_tier_badge(
    pool: &PgPool,
    user_id: &str,
    hide: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mm_badge_prefs (user_id, hide_tier_badge) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE
            SET hide_tier_badge = EXCLUDED.hide_tier_badge, updated_at = now()",
    )
    .bind(user_id)
    .bind(hide)
    .execute(pool)
    .await?;
    Ok(())
}
