//! Free tiers whose creator lets people in (`needs_approval`): somebody asks, the creator says
//! yes or no.
//!
//! What makes such a tier private is not here alone. `monetization` refuses every other way into
//! it, and [`check_ladder`] keeps open tiers below it: a level opens everything below.

use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use mm_core::error::{ErrorCode, MMError};

use crate::account_notices::{asked_notice, let_in_notice};
use crate::error::ApiError;
use crate::guards::{payments_pool, require_subscriptions};
use crate::middleware::AuthUser;
use crate::monetization::{let_in, refuse_closed_creator, take_out};
use crate::rate_limit::SignupRateLimiter;
use crate::state::SharedState;

/// So many characters somebody can say about themselves.
const NOTE_LEN: usize = 200;
/// So often one person asks in an hour, whomever.
const ASKS_PER_HOUR: u32 = 10;

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/tiers/{tier_id}/request", post(ask).delete(take_back))
        .route("/me/tier-requests", get(my_requests))
        .route("/creator/me/tier-requests", get(requests_to_me))
        .route("/creator/me/tier-requests/{id}/accept", post(accept))
        .route("/creator/me/tier-requests/{id}/decline", post(decline))
        .route("/creator/me/subscribers/{id}/remove", post(remove_subscriber))
        .with_state(state)
}

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// The tiers of `creator` are changed one after the other until the end of `tx`: what
/// [`check_ladder`] finds is still true when the change is written.
pub(crate) async fn hold_ladder(tx: &mut PgConnection, creator: &str) -> Result<(), MMError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('mm_tiers:' || $1, 0))")
        .bind(creator)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Whoever has a level has everything below it, in all rooms of the creator. So a tier that people
/// are let into stands above all others, free or for money, or whoever takes one of those would
/// get into it. For a tier at `level`, `itself` when it exists already; under [`hold_ladder`].
pub(crate) async fn check_ladder(
    tx: &mut PgConnection,
    creator: &str,
    level: i32,
    needs_approval: bool,
    itself: Option<Uuid>,
) -> Result<(), MMError> {
    let why = if needs_approval {
        open_above(&mut *tx, creator, level, itself).await?
    } else {
        closed_below(&mut *tx, creator, level, itself).await?
    };
    match why {
        Some(why) => Err(MMError::api(ErrorCode::InvalidRequest, why)),
        None => Ok(()),
    }
}

/// Why a tier that people are let into cannot be at `level`.
async fn open_above(
    tx: &mut PgConnection,
    creator: &str,
    level: i32,
    itself: Option<Uuid>,
) -> Result<Option<String>, MMError> {
    let open: Option<(String, i32)> = sqlx::query_as(
        "SELECT name, tier_level FROM mm_subscription_tiers
          WHERE creator_user_id = $1 AND is_active AND NOT needs_approval
            AND tier_level >= $2 AND id IS DISTINCT FROM $3
          ORDER BY tier_level LIMIT 1",
    )
    .bind(creator)
    .bind(level)
    .bind(itself)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some((name, other)) = open {
        return Ok(Some(format!(
            "“{name}” (level {other}) does not ask you first, and whoever has it would see everything of level {level}. A tier you let people into has to be above it"
        )));
    }
    // Whoever has such a level without the creator's yes: from before the tier was switched over,
    // or in a removed one. Also who can still come to it: a checkout can be paid for a day (one
    // of the sandbox at any time), and the last invoice of a subscription that Stripe calls unpaid
    // at any time.
    let people: Option<(String, i32, bool)> = sqlx::query_as(
        "SELECT t.name, t.tier_level, s.is_free
           FROM mm_subscriptions s JOIN mm_subscription_tiers t ON t.id = s.tier_id
          WHERE s.creator_user_id = $1 AND t.tier_level >= $2 AND t.id IS DISTINCT FROM $3
            AND NOT (s.is_free AND s.let_in)
            AND CASE s.status
                WHEN 'active' THEN NOT s.cancel_at_period_end OR s.current_period_end > now()
                WHEN 'past_due' THEN true
                WHEN 'incomplete' THEN s.is_mock OR s.updated_at > now() - interval '25 hours'
                WHEN 'expired' THEN NOT s.is_mock AND starts_with(s.stripe_subscription_id, 'sub_')
                ELSE false END
          ORDER BY t.tier_level DESC LIMIT 1",
    )
    .bind(creator)
    .bind(level)
    .bind(itself)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    Ok(people.map(|(name, other, is_free)| {
        if is_free {
            format!(
                "“{name}” (level {other}) has people who came in before you began to let people in; they would see everything of level {level}. Choose a level above it, or take them out first"
            )
        } else {
            format!(
                "Somebody has “{name}” (level {other}), or can still pay for it, and would see everything of level {level}. Choose a level above it"
            )
        }
    }))
}

/// Why a tier that does not ask cannot be at `level`.
async fn closed_below(
    tx: &mut PgConnection,
    creator: &str,
    level: i32,
    itself: Option<Uuid>,
) -> Result<Option<String>, MMError> {
    // A removed one counts as long as there is something for it to see.
    let of_the_stream = mm_db::monetization_db::stored_stream_tier_sql("s");
    let closed: Option<(String, i32, bool)> = sqlx::query_as(&format!(
        "SELECT t.name, t.tier_level, t.is_active FROM mm_subscription_tiers t
          WHERE t.creator_user_id = $1 AND t.needs_approval
            AND t.tier_level <= $2 AND t.id IS DISTINCT FROM $3
            AND (t.is_active
              OR EXISTS (SELECT 1 FROM mm_recordings r
                          WHERE r.host_user_id = $1 AND r.status <> 'deleted'
                            AND r.min_tier_level BETWEEN t.tier_level AND $2)
              OR EXISTS (SELECT 1 FROM mm_streams s
                          WHERE s.host_user_id = $1 AND s.status <> 'ended'
                            AND {of_the_stream} BETWEEN t.tier_level AND $2)
              OR EXISTS (SELECT 1 FROM mm_creator_defaults d
                          WHERE d.creator_user_id = $1
                            AND (d.default_stream_min_tier BETWEEN t.tier_level AND $2
                              OR d.default_recording_min_tier BETWEEN t.tier_level AND $2)))
          ORDER BY t.is_active DESC, t.tier_level LIMIT 1"
    ))
    .bind(creator)
    .bind(level)
    .bind(itself)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    Ok(closed.map(|(name, other, is_active)| {
        if is_active {
            format!(
                "You let people into “{name}” (level {other}) yourself; with level {level} everybody would see it. This tier has to be below it"
            )
        } else {
            format!(
                "There are broadcasts, recordings or defaults for “{name}” (level {other}), which you removed; with level {level} everybody would see them. Change those first, or choose a level below"
            )
        }
    }))
}

/// Who can join a free tier, changed by its creator. Whoever has it keeps it.
pub(crate) async fn set_needs_approval(
    tx: &mut PgConnection,
    creator: &str,
    tier_id: Uuid,
    needs_approval: bool,
) -> Result<(), MMError> {
    hold_ladder(&mut *tx, creator).await?;
    let (level, price, now): (i32, i64, bool) = sqlx::query_as(
        "SELECT tier_level, price_cents, needs_approval FROM mm_subscription_tiers
          WHERE id = $1 AND creator_user_id = $2 AND is_active",
    )
    .bind(tier_id)
    .bind(creator)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "Tier not found or inactive"))?;
    if now == needs_approval {
        return Ok(());
    }
    if price > 0 {
        return Err(only_free_tiers_ask());
    }
    check_ladder(&mut *tx, creator, level, needs_approval, Some(tier_id)).await?;
    sqlx::query("UPDATE mm_subscription_tiers SET needs_approval = $2 WHERE id = $1")
        .bind(tier_id)
        .bind(needs_approval)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if !needs_approval {
        // Nobody has to ask any more.
        sqlx::query("DELETE FROM mm_tier_requests WHERE tier_id = $1")
            .bind(tier_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    Ok(())
}

/// Who pays gets in by paying.
pub(crate) fn only_free_tiers_ask() -> MMError {
    MMError::api(ErrorCode::InvalidRequest, "Only a tier that costs nothing can have people let in by you")
}

#[derive(Debug, Default, Deserialize)]
struct Ask {
    /// Who somebody is, in their own words.
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct AskedTier {
    name: String,
    creator_user_id: String,
    needs_approval: bool,
    /// Whoever asks has everything of it already, by this tier or one above it.
    is_held: bool,
}

async fn ask(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(tier_id): Path<Uuid>,
    body: Option<Json<Ask>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let who = auth.user_id.0.as_str();
    let not_found = || MMError::api(ErrorCode::NotFound, "Tier not found or inactive");
    let tier: AskedTier = sqlx::query_as(
        "SELECT name, creator_user_id, needs_approval,
                EXISTS (SELECT 1 FROM mm_subscriptions s
                          JOIN mm_subscription_tiers held ON held.id = s.tier_id
                         WHERE s.creator_user_id = t.creator_user_id AND s.subscriber_user_id = $2
                           AND s.status = 'active' AND held.tier_level >= t.tier_level) AS is_held
           FROM mm_subscription_tiers t
          WHERE id = $1 AND is_active AND tier_level > 0 AND creator_user_id IS NOT NULL",
    )
    .bind(tier_id)
    .bind(who)
    .fetch_optional(pool)
    .await
    .map_err(db)?
    .ok_or_else(not_found)?;
    let refuse = |code, why: &str| Err(MMError::api(code, why).into());
    if tier.creator_user_id == who {
        return refuse(ErrorCode::InvalidRequest, "This tier is your own");
    }
    if !tier.needs_approval {
        return refuse(ErrorCode::InvalidRequest, "Nobody has to ask for this tier; join it");
    }
    if tier.is_held {
        return refuse(ErrorCode::AlreadySubscribed, "You have this tier already, or one that opens more");
    }
    refuse_closed_creator(&state, &tier.creator_user_id).await?;
    let suspended = mm_db::moderation_db::is_user_suspended(pool, who).await.map_err(db)?;
    if suspended || state.db.is_blocked_by(&tier.creator_user_id, who).await? {
        return refuse(ErrorCode::PermissionDenied, "This is not possible");
    }
    static ASKS: OnceLock<SignupRateLimiter> = OnceLock::new();
    ASKS.get_or_init(|| SignupRateLimiter::new(ASKS_PER_HOUR))
        .allow(who)
        .map_err(MMError::rate_limited)?;

    let note: String = body
        .and_then(|Json(ask)| ask.note)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(NOTE_LEN)
        .collect();
    // It holds the tier as `enter_free` does: removed at this moment, it takes the request along.
    let kept = sqlx::query(
        "INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id, note)
         SELECT creator_user_id, $2, id, NULLIF($3, '') FROM mm_subscription_tiers
          WHERE id = $1 AND is_active AND needs_approval FOR SHARE
         ON CONFLICT (subscriber_user_id, tier_id) DO UPDATE SET note = EXCLUDED.note",
    )
    .bind(tier_id)
    .bind(who)
    .bind(note)
    .execute(pool)
    .await
    .map_err(db)?;
    if kept.rows_affected() == 0 {
        return Err(not_found().into());
    }

    // One message an hour says that there is something to answer, not each request.
    static TOLD: OnceLock<SignupRateLimiter> = OnceLock::new();
    if state.subscriber_notifier.is_some()
        && TOLD.get_or_init(|| SignupRateLimiter::new(1)).allow(&tier.creator_user_id).is_ok()
    {
        tell(&state, tier.creator_user_id.clone(), asked_notice(&tier.name));
    }
    Ok(Json(serde_json::json!({ "waiting": true })))
}

/// Beside the answer: whether the message arrives does not change what was decided.
fn tell(state: &SharedState, who: String, text: String) {
    let Some(bot) = state.subscriber_notifier.clone() else {
        return;
    };
    tokio::spawn(async move {
        if let Err(e) = bot.sender.send(&who, &text).await {
            tracing::warn!(user_id = who, error = e, "a message about a tier was not sent");
        }
    });
}

async fn take_back(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(tier_id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    require_subscriptions(&state)?;
    sqlx::query("DELETE FROM mm_tier_requests WHERE subscriber_user_id = $1 AND tier_id = $2")
        .bind(&auth.user_id.0)
        .bind(tier_id)
        .execute(payments_pool(&state)?)
        .await
        .map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct MyRequest {
    tier_id: Uuid,
    tier_name: String,
    creator_user_id: String,
    note: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    asked_at: chrono::DateTime<chrono::Utc>,
}

async fn my_requests(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_subscriptions(&state)?;
    let requests: Vec<MyRequest> = sqlx::query_as(
        "SELECT r.tier_id, t.name AS tier_name, r.creator_user_id, r.note, r.asked_at
           FROM mm_tier_requests r JOIN mm_subscription_tiers t ON t.id = r.tier_id AND t.is_active
          WHERE r.subscriber_user_id = $1 ORDER BY r.asked_at DESC LIMIT 200",
    )
    .bind(&auth.user_id.0)
    .fetch_all(payments_pool(&state)?)
    .await
    .map_err(db)?;
    Ok(Json(serde_json::json!({ "requests": requests })))
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct RequestToMe {
    id: Uuid,
    user_id: String,
    tier_id: Uuid,
    tier_name: String,
    tier_level: i32,
    note: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    asked_at: chrono::DateTime<chrono::Utc>,
}

/// The oldest first: they have waited longest.
async fn requests_to_me(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_subscriptions(&state)?;
    let requests: Vec<RequestToMe> = sqlx::query_as(
        "SELECT r.id, r.subscriber_user_id AS user_id, r.tier_id, t.name AS tier_name, t.tier_level,
                r.note, r.asked_at
           FROM mm_tier_requests r JOIN mm_subscription_tiers t ON t.id = r.tier_id AND t.is_active
          WHERE r.creator_user_id = $1 ORDER BY r.asked_at LIMIT 200",
    )
    .bind(&auth.user_id.0)
    .fetch_all(payments_pool(&state)?)
    .await
    .map_err(db)?;
    Ok(Json(serde_json::json!({ "requests": requests })))
}

async fn accept(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    require_subscriptions(&state)?;
    let pool = payments_pool(&state)?;
    let creator = auth.user_id.0.as_str();
    let (who, tier_id): (String, Uuid) = sqlx::query_as(
        "SELECT subscriber_user_id, tier_id FROM mm_tier_requests
          WHERE id = $1 AND creator_user_id = $2",
    )
    .bind(id)
    .bind(creator)
    .fetch_optional(pool)
    .await
    .map_err(db)?
    .ok_or_else(no_such_request)?;
    // Takes the request out of the list when it has worked.
    let tier_name = let_in(&state, tier_id, &who).await?;
    let creator_name = state.db.get_creator_profile(creator).await?.map(|p| p.display_name);
    tell(&state, who, let_in_notice(creator_name.as_deref(), creator, &tier_name));
    Ok(StatusCode::NO_CONTENT)
}

/// Nobody is told a no.
async fn decline(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    require_subscriptions(&state)?;
    let gone = sqlx::query("DELETE FROM mm_tier_requests WHERE id = $1 AND creator_user_id = $2")
        .bind(id)
        .bind(&auth.user_id.0)
        .execute(payments_pool(&state)?)
        .await
        .map_err(db)?;
    if gone.rows_affected() == 0 {
        return Err(no_such_request().into());
    }
    Ok(StatusCode::NO_CONTENT)
}

fn no_such_request() -> MMError {
    MMError::api(ErrorCode::NotFound, "There is no such request")
}

/// The creator ends a free subscription to them. Who pays is not taken out like this.
async fn remove_subscriber(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    require_subscriptions(&state)?;
    if take_out(&state, &auth.user_id.0, id).await? {
        return Ok(StatusCode::NO_CONTENT);
    }
    Err(MMError::api(ErrorCode::NotFound, "There is no such free subscription to you").into())
}
