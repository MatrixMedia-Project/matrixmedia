//! Creator self-service API.
//!
//! Endpoints under `/_mm/client/v1/creator/me/*`. All actions are scoped to
//! the authenticated Matrix user. There is no admin gate — any logged-in user
//! is "their own creator" and can manage their own tiers, defaults, and view
//! their own earnings/subscribers.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;

use mm_core::error::{ErrorCode, MMError};

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;
use crate::tier_requests::{check_ladder, hold_ladder};

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/creator/me", get(get_my_status))
        .route("/creator/me/defaults", get(get_my_defaults))
        .route("/creator/me/defaults", put(put_my_defaults))
        .route("/creator/me/transcode", get(get_my_transcode_default))
        .route("/creator/me/transcode", put(put_my_transcode_default))
        .route("/creator/me/captions", get(get_my_captions_default))
        .route("/creator/me/captions", put(put_my_captions_default))
        .route("/creator/me/tiers", get(list_my_tiers))
        .route("/creator/me/tiers/adopt/{platform_tier_id}", post(adopt_platform_tier))
        .route("/creator/me/earnings", get(get_my_earnings))
        .route("/creator/me/subscribers", get(list_my_subscribers))
        .route("/creator/me/ingest-key", get(get_my_ingest_key))
        .route("/creator/me/ingest-key", post(create_my_ingest_key))
        .route("/creator/me/ingest-key/rotate", post(rotate_my_ingest_key))
        .route("/creator/me/ingest-key/revoke", post(revoke_my_ingest_key))
        .route(
            "/creator/me/ingest-recording",
            get(crate::ingest_recording::get_mine).put(crate::ingest_recording::put_mine),
        )
        .route(
            "/creator/me/ingest-key/default-room",
            put(put_my_ingest_default_room),
        )
        .route("/creator/me/keys", get(list_my_keys).post(create_my_key))
        .route("/creator/me/keys/{id}/rotate", post(rotate_my_key))
        .route("/creator/me/keys/{id}/revoke", post(revoke_my_key))
        .route("/plugin-capabilities", get(get_plugin_capabilities))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Creator status
// ---------------------------------------------------------------------------

/// Snapshot of the authenticated user's creator-state used by the
/// Creators tab to decide whether to render the hub or the
/// onboarding/empty state.
///
/// A user counts as a "creator" once they have published any
/// monetization rail — a Lightning Address or a Stripe Connect account.
/// Simply having an `mm_creator_profiles` row is not enough: the row is
/// created on first `POST /creator/onboard` with no rails attached yet.
#[derive(Debug, Serialize)]
pub struct CreatorStatusResponse {
    pub is_creator: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lightning_address: Option<String>,
    pub stripe_connected: bool,
    pub can_host: bool,
}

/// Optional query for `GET /creator/me`. When `room_id` is supplied the
/// handler lazily ensures a Spectator tier exists for `(creator, room)` so a
/// creator's first touch of a room seeds its permission floor.
#[derive(Debug, Deserialize)]
pub struct CreatorStatusQuery {
    pub room_id: Option<String>,
}

async fn get_my_status(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(q): Query<CreatorStatusQuery>,
) -> Result<Json<CreatorStatusResponse>, ApiError> {
    // When scoped to a room, lazily seed the virtual Spectator tier (tier 0,
    // read+tip) for (creator, room). Best-effort: a failure here must not
    // break the status read, and it's a no-op when the row already exists or
    // monetization is off. Runs alongside (not instead of) the demo-mode
    // Stripe auto-attach below.
    if let Some(ref room_id) = q.room_id
        && let Err(e) = state
            .db
            .ensure_spectator_tier(auth.user_id.0.as_str(), room_id)
            .await
    {
        tracing::warn!(
            user_id = %auth.user_id.0,
            room_id = %room_id,
            error = %e,
            "failed to ensure Spectator tier on /creator/me (continuing)"
        );
    }

    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let row = sqlx::query(
        "SELECT lightning_address, stripe_account_id
         FROM mm_creator_profiles WHERE user_id = $1",
    )
    .bind(auth.user_id.0.as_str())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let (lightning_address, mut stripe_account_id): (Option<String>, Option<String>) = match row {
        Some(r) => (
            r.try_get::<Option<String>, _>("lightning_address").unwrap_or(None),
            r.try_get::<Option<String>, _>("stripe_account_id").unwrap_or(None),
        ),
        None => (None, None),
    };

    // Demo mode: auto-attach a (fake)stripe Connect Express account on first
    // hit so the calling user can immediately use the full creator UI
    // (tier CRUD, donation receipt, dashboard) without leaving the mobile
    // app to onboard through the web. NEVER enable in real-money production —
    // gated on MM_DEMO_MODE in MonetizationConfig.
    if state.config().monetization.demo_mode && stripe_account_id.is_none() {
        match ensure_demo_stripe_account(&state, auth.user_id.0.as_str()).await {
            Ok(account_id) => {
                stripe_account_id = Some(account_id);
            }
            Err(e) => {
                // Don't fail the read — log and continue with "not connected"
                // so the UI still renders. The next /creator/me hit retries.
                tracing::warn!(
                    user_id = %auth.user_id.0,
                    error = %e,
                    "demo_mode: failed to auto-create Stripe Connect account"
                );
            }
        }
    }

    let stripe_connected = stripe_account_id.is_some();
    let is_creator = lightning_address.is_some() || stripe_connected;

    Ok(Json(CreatorStatusResponse {
        is_creator,
        lightning_address,
        stripe_connected,
        can_host: true,
    }))
}

/// Demo-mode helper: create a Stripe Connect account (the server mode's type) against
/// whatever `MM_STRIPE_API_BASE` points at (on the demo server this is
/// `mm-fakestripe`), then upsert it onto the user's `mm_creator_profiles`
/// row with `onboarding_complete = true`. Returns the new account id.
async fn ensure_demo_stripe_account(
    state: &SharedState,
    user_id: &str,
) -> Result<String, MMError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;
    let client = state
        .stripe_client
        .as_ref()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Stripe client not configured"))?;

    let mode = crate::stripe_accounts::server_charge_mode(state);
    if mode == mm_payment::provider::ChargeMode::Destination {
        crate::stripe_accounts::warn_destination_mode();
    }
    let mut params = stripe::CreateAccount::new();
    params.type_ = Some(mm_payment::stripe::connect::stripe_account_type(
        mm_payment::provider::ConnectAccountType::for_mode(mode),
    ));
    params.metadata = Some(std::collections::HashMap::from([
        ("mm_user_id".to_string(), user_id.to_string()),
        ("mm_demo_mode".to_string(), "true".to_string()),
    ]));

    let account = stripe::Account::create(client, params)
        .await
        .map_err(|e| MMError::api(ErrorCode::Internal, format!("Stripe account create failed: {e}")))?;
    let account_id = account.id.as_str().to_string();

    // Single statement: insert the row if missing, otherwise patch the
    // stripe fields on the existing row. display_name defaults to the
    // MXID since we have nothing better at this point. The fee is the
    // configured one, as on every other creator insert — never the
    // column's own default.
    sqlx::query(
        "INSERT INTO mm_creator_profiles
            (user_id, display_name, stripe_account_id, stripe_connect_mode,
             onboarding_complete, platform_fee_pct)
         VALUES ($1, $1, $2, $4, true, $3)
         ON CONFLICT (user_id) DO UPDATE
            SET stripe_account_id = EXCLUDED.stripe_account_id,
                stripe_connect_mode = EXCLUDED.stripe_connect_mode,
                onboarding_complete = true,
                updated_at = now()",
    )
    .bind(user_id)
    .bind(&account_id)
    .bind(state.config().monetization.platform_fee_pct)
    .bind(mode.as_str())
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    tracing::info!(
        user_id = %user_id,
        account_id = %account_id,
        "demo_mode: auto-attached Stripe Connect account"
    );
    Ok(account_id)
}

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct CreatorDefaults {
    pub default_stream_min_tier: i32,
    pub default_recording_min_tier: i32,
    pub ads_enabled: bool,
}

impl Default for CreatorDefaults {
    fn default() -> Self {
        Self {
            default_stream_min_tier: 0,
            default_recording_min_tier: 0,
            ads_enabled: true,
        }
    }
}

async fn get_my_defaults(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<CreatorDefaults>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let row = sqlx::query(
        "SELECT default_stream_min_tier, default_recording_min_tier, ads_enabled
         FROM mm_creator_defaults WHERE creator_user_id = $1",
    )
    .bind(auth.user_id.0.as_str())
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(match row {
        Some(r) => CreatorDefaults {
            default_stream_min_tier: r.try_get("default_stream_min_tier").unwrap_or(0),
            default_recording_min_tier: r.try_get("default_recording_min_tier").unwrap_or(0),
            ads_enabled: r.try_get("ads_enabled").unwrap_or(true),
        },
        None => CreatorDefaults::default(),
    }))
}

async fn put_my_defaults(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<CreatorDefaults>,
) -> Result<Json<CreatorDefaults>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    if !(0..=5).contains(&req.default_stream_min_tier)
        || !(0..=5).contains(&req.default_recording_min_tier)
    {
        return Err(MMError::api(
            ErrorCode::InvalidAmount,
            "tier values must be 0..=5",
        )
        .into());
    }

    sqlx::query(
        "INSERT INTO mm_creator_defaults
            (creator_user_id, default_stream_min_tier, default_recording_min_tier, ads_enabled)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (creator_user_id) DO UPDATE
            SET default_stream_min_tier = EXCLUDED.default_stream_min_tier,
                default_recording_min_tier = EXCLUDED.default_recording_min_tier,
                ads_enabled = EXCLUDED.ads_enabled,
                updated_at = now()",
    )
    .bind(auth.user_id.0.as_str())
    .bind(req.default_stream_min_tier)
    .bind(req.default_recording_min_tier)
    .bind(req.ads_enabled)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(req))
}

// ---------------------------------------------------------------------------
// Transcode default (FR-314a)
// ---------------------------------------------------------------------------
//
// Its own endpoint rather than a field on `CreatorDefaults`: `PUT /defaults`
// replaces the whole row, so a client built before the field existed would reset
// the broadcaster's transcode choice every time it saved its tier defaults.

/// The broadcaster's default transcode (GPU ladder) opt-in for their broadcasts.
/// A broadcast can override it with `PUT /streams/{id}/transcode`. Transcoding
/// spends the broadcaster's balance and is only provisioned for paying
/// broadcasters.
#[derive(Debug, Serialize, Deserialize)]
pub struct TranscodeDefault {
    pub default_opt_in: bool,
}

async fn get_my_transcode_default(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<TranscodeDefault>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "transcode opt-in requires the PostgreSQL backend"))?;

    let default_opt_in = mm_db::transcode_db::broadcaster_default(pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(TranscodeDefault { default_opt_in }))
}

async fn put_my_transcode_default(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<TranscodeDefault>,
) -> Result<Json<TranscodeDefault>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "transcode opt-in requires the PostgreSQL backend"))?;

    mm_db::transcode_db::set_broadcaster_default(pool, auth.user_id.0.as_str(), req.default_opt_in)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    tracing::info!(
        user_id = %auth.user_id.0,
        default_opt_in = req.default_opt_in,
        "broadcaster transcode default changed"
    );
    Ok(Json(req))
}

// ---------------------------------------------------------------------------
// Captions default (VOD captions E2E)
// ---------------------------------------------------------------------------
//
// Its own endpoint rather than a field on `CreatorDefaults`, for the same
// reason as the transcode default above: `PUT /defaults` replaces the whole
// row, so a client built before the field existed would reset the
// broadcaster's captions choice every time it saved its tier defaults.
// English source tracks only; there is no translation-target / MT surface
// here. Unlike the transcode default it works with payments off as well:
// captions cost nobody anything.

/// The broadcaster's default captions opt-in for their broadcasts,
/// plus the BCP-47 translation targets produced for every captioned
/// video (V062). A broadcast can override it with
/// `PUT /streams/{id}/captions`.
#[derive(Debug, Serialize, Deserialize)]
pub struct CaptionsDefault {
    pub default_opt_in: bool,
    pub default_target_langs: Vec<String>,
}

/// PUT accepts either field alone (the dashboard saves the toggle and
/// the language list separately); omitted fields keep their value.
#[derive(Debug, Deserialize)]
pub struct CaptionsDefaultUpdate {
    pub default_opt_in: Option<bool>,
    pub default_target_langs: Option<Vec<String>>,
}

async fn get_my_captions_default(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<CaptionsDefault>, ApiError> {
    let (default_opt_in, default_target_langs) =
        mm_db::captions_db::captions_default(&state.db_pool, auth.user_id.0.as_str())
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(CaptionsDefault {
        default_opt_in,
        default_target_langs,
    }))
}

async fn put_my_captions_default(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<CaptionsDefaultUpdate>,
) -> Result<Json<CaptionsDefault>, ApiError> {
    let (default_opt_in, default_target_langs) = mm_db::captions_db::set_captions_default(
        &state.db_pool,
        auth.user_id.0.as_str(),
        req.default_opt_in,
        req.default_target_langs.as_deref(),
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    tracing::info!(
        user_id = %auth.user_id.0,
        default_opt_in,
        target_langs = ?default_target_langs,
        "broadcaster captions default changed"
    );
    Ok(Json(CaptionsDefault {
        default_opt_in,
        default_target_langs,
    }))
}

// ---------------------------------------------------------------------------
// Tiers (own + platform-default fallback)
// ---------------------------------------------------------------------------

/// Query params for `GET /creator/me/tiers`.
#[derive(Debug, Deserialize)]
pub struct TierListQuery {
    /// When set, return the tier ladder that applies in this room. If the
    /// creator has room-specific tiers for `(creator, room)`, only those are
    /// returned; otherwise the creator-default + platform-default ladder is
    /// returned (with `room_id IS NULL`). When omitted, returns the
    /// creator-default ladder (backwards-compatible behaviour).
    pub room_id: Option<String>,
}

async fn list_my_tiers(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(q): Query<TierListQuery>,
) -> Result<Json<Value>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let me = auth.user_id.0.as_str();

    // If a room is specified and the creator has any active room-specific
    // tiers there, that list fully overrides the default ladder for the room.
    let room_specific = if let Some(room) = q.room_id.as_deref() {
        sqlx::query(
            "SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents,
                    currency, perks_json, permissions, badge_url, needs_approval, is_active,
                    created_at
             FROM mm_subscription_tiers
             WHERE creator_user_id = $1 AND room_id = $2 AND is_active = true
             ORDER BY tier_level ASC",
        )
        .bind(me)
        .bind(room)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    } else {
        Vec::new()
    };

    // Fall back to the creator-default ladder (room_id IS NULL) plus any
    // platform-default tiers the creator hasn't overridden at that level.
    let rows = if room_specific.is_empty() {
        sqlx::query(
            "WITH own AS (
                 SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents,
                        currency, perks_json, permissions, badge_url, needs_approval, is_active,
                    created_at
                 FROM mm_subscription_tiers
                 WHERE creator_user_id = $1 AND room_id IS NULL AND is_active = true
             )
             SELECT * FROM own
             UNION ALL
             SELECT id, creator_user_id, room_id, name, description, tier_level, price_cents,
                    currency, perks_json, permissions, badge_url, needs_approval, is_active,
                    created_at
             FROM mm_subscription_tiers
             WHERE creator_user_id IS NULL AND room_id IS NULL AND is_active = true
               AND tier_level NOT IN (SELECT tier_level FROM own)
             ORDER BY tier_level ASC",
        )
        .bind(me)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    } else {
        room_specific
    };

    let tiers: Vec<Value> = rows
        .iter()
        .map(|r| {
            let creator: Option<String> = r.try_get("creator_user_id").ok();
            json!({
                "id": r.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "creator_user_id": creator,
                "room_id": r.try_get::<Option<String>, _>("room_id").unwrap_or(None),
                "is_platform_default": creator.is_none(),
                "name": r.try_get::<String, _>("name").unwrap_or_default(),
                "description": r.try_get::<Option<String>, _>("description").unwrap_or(None),
                "tier_level": r.try_get::<i32, _>("tier_level").unwrap_or(0),
                "price_cents": r.try_get::<i64, _>("price_cents").unwrap_or(0),
                "currency": r.try_get::<String, _>("currency").unwrap_or_else(|_| "usd".to_owned()),
                "perks": r.try_get::<serde_json::Value, _>("perks_json").unwrap_or(json!([])),
                "permissions": r.try_get::<serde_json::Value, _>("permissions").unwrap_or(json!({})),
                "badge_url": r.try_get::<Option<String>, _>("badge_url").unwrap_or(None),
                "needs_approval": r.try_get::<bool, _>("needs_approval").unwrap_or(true),
                "active": r.try_get::<bool, _>("is_active").unwrap_or(false),
            })
        })
        .collect();

    Ok(Json(json!({ "tiers": tiers, "count": tiers.len() })))
}

/// Body for `POST /creator/me/tiers/adopt/{platform_tier_id}`.
#[derive(Debug, Default, Deserialize)]
pub struct AdoptRequest {
    /// When set, the adopted tier is scoped to this room. When omitted, it
    /// joins the creator-wide default ladder.
    pub room_id: Option<String>,
}

/// Copy a platform-default tier into the creator's own tier set so it can
/// be edited or used as a subscription target. Optionally scope the adopted
/// copy to a specific room via `room_id` in the request body.
async fn adopt_platform_tier(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(platform_tier_id): Path<uuid::Uuid>,
    body: Option<Json<AdoptRequest>>,
) -> Result<Json<Value>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let req = body.map(|Json(b)| b).unwrap_or_default();

    let mut tx = pool.begin().await.map_err(|e| MMError::Database(e.to_string()))?;
    let level: Option<i32> = sqlx::query_scalar(
        "SELECT tier_level FROM mm_subscription_tiers
          WHERE id = $1 AND creator_user_id IS NULL AND is_active",
    )
    .bind(platform_tier_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(level) = level {
        hold_ladder(&mut tx, &auth.user_id.0).await?;
        check_ladder(&mut tx, &auth.user_id.0, level, false, None).await?;
    }

    let row = sqlx::query(
        // `permissions` MUST be carried across. Without it the adopted tier is
        // created at the column default '{}', which deserializes to deny-all at
        // runtime — and used to be silently flipped to nearly-fully-permissive by
        // V027's backfill on every reboot (a reboot-triggered permission
        // escalation). Inheriting the platform tier's explicit permissions is both
        // the intended semantics and leaves no '{}' rows behind.
        "INSERT INTO mm_subscription_tiers
            (creator_user_id, room_id, name, description, price_cents, currency,
             tier_level, perks_json, badge_url, is_active, permissions)
         SELECT $1, $3, name, description, price_cents, currency,
                tier_level, perks_json, badge_url, true, permissions
         FROM mm_subscription_tiers
         WHERE id = $2 AND creator_user_id IS NULL AND is_active = true
         ON CONFLICT (creator_user_id, COALESCE(room_id, ''), tier_level)
             WHERE creator_user_id IS NOT NULL
             DO NOTHING
         RETURNING id, tier_level",
    )
    .bind(auth.user_id.0.as_str())
    .bind(platform_tier_id)
    .bind(req.room_id.as_deref())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    tx.commit().await.map_err(|e| MMError::Database(e.to_string()))?;

    let row = row.ok_or_else(|| {
        MMError::api(
            ErrorCode::TierLimitReached,
            "Platform tier not found or you already have a tier at this level",
        )
    })?;

    Ok(Json(json!({
        "ok": true,
        "id": row.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        "tier_level": row.try_get::<i32, _>("tier_level").unwrap_or(0),
    })))
}

// ---------------------------------------------------------------------------
// Earnings summary
// ---------------------------------------------------------------------------

async fn get_my_earnings(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let me = auth.user_id.0.as_str();

    // Payments sandbox rows (`is_mock`) move no money, so no tip and no income here holds them.
    // `subscribers_active` does: it counts the people the subscriber list shows.
    let don = sqlx::query(
        "SELECT COALESCE(SUM(amount_cents), 0)::bigint AS gross,
                COUNT(*)::bigint AS count
         FROM mm_donations
         WHERE recipient_user_id = $1 AND status = 'succeeded' AND NOT is_mock",
    )
    .bind(me)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    // Lightning split (`tip_rail` says how a Lightning tip is told apart).
    //
    // We deliberately count *invoices created*, not payments confirmed —
    // the LNURL-pay path settles wallet-to-wallet without an operator-side
    // webhook, so the dashboard surfaces a "settlement happens off-platform"
    // caveat for this number.
    let lightning = sqlx::query(&format!(
        "SELECT COALESCE(SUM(d.amount_cents), 0)::bigint AS gross,
                COUNT(*)::bigint AS count
         FROM mm_donations d
         WHERE d.recipient_user_id = $1 AND NOT d.is_mock AND {}",
        crate::tip_rail::LIGHTNING_SQL
    ))
    .bind(me)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let lightning_count = lightning.try_get::<i64, _>("count").unwrap_or(0);
    let lightning_gross = lightning.try_get::<i64, _>("gross").unwrap_or(0);

    let subs = sqlx::query(
        "SELECT COUNT(*)::bigint AS active, COUNT(*) FILTER (WHERE is_free)::bigint AS free
         FROM mm_subscriptions
         WHERE creator_user_id = $1 AND status IN ('active','trialing')",
    )
    .bind(me)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let mrr = sqlx::query(
        "SELECT COALESCE(SUM(t.price_cents), 0)::bigint AS mrr_cents
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON s.tier_id = t.id
         WHERE s.creator_user_id = $1 AND s.status IN ('active','trialing') AND NOT s.is_mock",
    )
    .bind(me)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(json!({
        "donations_total_cents": don.try_get::<i64, _>("gross").unwrap_or(0),
        "donations_count": don.try_get::<i64, _>("count").unwrap_or(0),
        "subscribers_active": subs.try_get::<i64, _>("active").unwrap_or(0),
        "subscribers_free": subs.try_get::<i64, _>("free").unwrap_or(0),
        "mrr_cents": mrr.try_get::<i64, _>("mrr_cents").unwrap_or(0),
        "lightning_invoices_count": lightning_count,
        "lightning_invoices_total_cents": lightning_gross,
        "lightning_settlement_visibility": "invoices_created_only",
    })))
}

// ---------------------------------------------------------------------------
// Subscribers list
// ---------------------------------------------------------------------------

async fn list_my_subscribers(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let rows = sqlx::query(
        "SELECT s.id, s.subscriber_user_id, s.status, s.current_period_end, s.created_at,
                t.name AS tier_name, t.tier_level, t.price_cents, t.currency
         FROM mm_subscriptions s
         JOIN mm_subscription_tiers t ON s.tier_id = t.id
         WHERE s.creator_user_id = $1
         ORDER BY s.created_at DESC
         LIMIT 500",
    )
    .bind(auth.user_id.0.as_str())
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let subscribers: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "subscriber_user_id": r.try_get::<String, _>("subscriber_user_id").unwrap_or_default(),
                "tier_name": r.try_get::<String, _>("tier_name").unwrap_or_default(),
                "tier_level": r.try_get::<i32, _>("tier_level").unwrap_or(0),
                "price_cents": r.try_get::<i64, _>("price_cents").unwrap_or(0),
                "currency": r.try_get::<String, _>("currency").unwrap_or_else(|_| "usd".to_owned()),
                "status": r.try_get::<String, _>("status").unwrap_or_default(),
                "current_period_end": r.try_get::<chrono::DateTime<chrono::Utc>, _>("current_period_end")
                    .map(|d| d.to_rfc3339()).unwrap_or_default(),
                "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")
                    .map(|d| d.to_rfc3339()).unwrap_or_default(),
            })
        })
        .collect();

    Ok(Json(json!({
        "subscribers": subscribers,
        "count": subscribers.len(),
    })))
}

// ---------------------------------------------------------------------------
// Ingest key (stream key, V061)
// ---------------------------------------------------------------------------
//
// One durable key per creator for external encoders. Only its SHA-256 hash
// is stored (mm_ingest_keys); the plaintext leaves the server exactly once,
// in the create/rotate response. Every query is scoped by `auth.user_id` —
// there is no path parameter naming another creator, so another user's key
// is unreachable by construction. Uses `db_pool`, not
// `payments_pool`: a broadcast credential must work with monetization off.

pub(crate) async fn refuse_if_suspended(state: &SharedState, user_id: &str) -> Result<(), ApiError> {
    let suspended = mm_db::moderation_db::is_user_suspended(&state.db_pool, user_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if suspended {
        return Err(MMError::api(ErrorCode::Forbidden, "account suspended").into());
    }
    Ok(())
}

fn ingest_key_view(row: &mm_db::ingest_db::IngestKeyRow) -> Value {
    json!({
        "has_key": true,
        "masked_key": mm_db::ingest_db::mask(&row.key_prefix),
        "default_room_id": row.default_room_id,
        "created_at": row.created_at.to_rfc3339(),
        "last_used_at": row.last_used_at.map(|d| d.to_rfc3339()),
        "revoked": row.revoked_at.is_some(),
    })
}

async fn get_my_ingest_key(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let row = mm_db::ingest_db::get_for_creator(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(match row {
        Some(r) => ingest_key_view(&r),
        None => json!({ "has_key": false, "masked_key": null, "default_room_id": null,
                        "created_at": null, "last_used_at": null, "revoked": false }),
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct IngestKeyCreateRequest {
    pub default_room_id: Option<String>,
}

async fn create_my_ingest_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    body: Option<Json<IngestKeyCreateRequest>>,
) -> Result<(axum::http::StatusCode, Json<Value>), ApiError> {
    refuse_if_suspended(&state, auth.user_id.0.as_str()).await?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    // A default room must be one the creator could go live in (SEARCH-18): checked
    // here so the dashboard says so, instead of a WHIP start failing later.
    if let Some(room) = req.default_room_id.as_deref() {
        crate::channels::refuse_if_blocked(&state.db_pool, Some(room)).await?;
        crate::access::require_joined_room(&state.config(), auth.user_id.0.as_str(), room).await?;
    }
    let existing = mm_db::ingest_db::get_for_creator(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if let Some(r) = &existing
        && r.revoked_at.is_none()
    {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "an active ingest key already exists; rotate it instead",
        )
        .into());
    }
    let generated = mm_db::ingest_db::generate_key();
    let row = mm_db::ingest_db::upsert_key(
        &state.db_pool,
        auth.user_id.0.as_str(),
        &generated,
        req.default_room_id.as_deref(),
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let mut view = ingest_key_view(&row);
    // The one and only response that ever carries the plaintext key.
    view["key"] = json!(generated.plaintext);
    Ok((axum::http::StatusCode::CREATED, Json(view)))
}

async fn rotate_my_ingest_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    body: Option<Json<IngestKeyCreateRequest>>,
) -> Result<Json<Value>, ApiError> {
    refuse_if_suspended(&state, auth.user_id.0.as_str()).await?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    // A default room must be one the creator could go live in (SEARCH-18): checked
    // here so the dashboard says so, instead of a WHIP start failing later.
    if let Some(room) = req.default_room_id.as_deref() {
        crate::channels::refuse_if_blocked(&state.db_pool, Some(room)).await?;
        crate::access::require_joined_room(&state.config(), auth.user_id.0.as_str(), room).await?;
    }
    let existing = mm_db::ingest_db::get_for_creator(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if existing.is_none() {
        return Err(MMError::api(ErrorCode::NotFound, "no ingest key to rotate").into());
    }
    let generated = mm_db::ingest_db::generate_key();
    let row = mm_db::ingest_db::upsert_key(
        &state.db_pool,
        auth.user_id.0.as_str(),
        &generated,
        req.default_room_id.as_deref(),
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    tracing::info!(user_id = %auth.user_id.0, "ingest key rotated");
    let mut view = ingest_key_view(&row);
    view["key"] = json!(generated.plaintext);
    Ok(Json(view))
}

async fn revoke_my_ingest_key(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let existed = mm_db::ingest_db::revoke(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if !existed {
        return Err(MMError::api(ErrorCode::NotFound, "no ingest key to revoke").into());
    }
    tracing::info!(user_id = %auth.user_id.0, "ingest key revoked");
    Ok(Json(json!({ "revoked": true })))
}

#[derive(Debug, Deserialize)]
pub struct IngestDefaultRoomRequest {
    /// `null` clears the default room.
    pub default_room_id: Option<String>,
}

async fn put_my_ingest_default_room(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<IngestDefaultRoomRequest>,
) -> Result<Json<Value>, ApiError> {
    // A default room must be one the creator could go live in (SEARCH-18): checked
    // here so the dashboard says so, instead of a WHIP start failing later.
    if let Some(room) = req.default_room_id.as_deref() {
        crate::channels::refuse_if_blocked(&state.db_pool, Some(room)).await?;
        crate::access::require_joined_room(&state.config(), auth.user_id.0.as_str(), room).await?;
    }
    let updated = mm_db::ingest_db::set_default_room(
        &state.db_pool,
        auth.user_id.0.as_str(),
        req.default_room_id.as_deref(),
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if !updated {
        return Err(MMError::api(ErrorCode::NotFound, "no ingest key").into());
    }
    let row = mm_db::ingest_db::get_for_creator(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(match row {
        Some(r) => ingest_key_view(&r),
        None => json!({ "has_key": false }),
    }))
}

// ---------------------------------------------------------------------------
// Labelled scoped keys (V080) + plugin capabilities
// ---------------------------------------------------------------------------
//
// Many labelled keys per creator beside the primary ingest key above, each
// revocable on its own: a bridge or a phone gets its own key, and revoking it
// never touches OBS on the primary. Same rules as the primary key: only the
// SHA-256 hash is stored, the plaintext appears once (create/rotate), every
// query is scoped by `auth.user_id` (no path parameter names another creator;
// someone else's key id is the same 404 as one that never existed), and the
// handlers use `db_pool` so keys work with monetization off. Revoked rows
// are kept and listed; there is no delete.

/// Version of the plugin contract pack (`contracts/plugin/v1/README.md`,
/// `plugin-contract v1.0`). Bumped only together with the pack.
pub const PLUGIN_CONTRACT_VERSION: &str = "1.0";

/// Plugin classes a plugin can use today: `A` (ingest) and `C` (Matrix bots).
pub const PLUGIN_CLASSES: &[&str] = &["A", "C"];

/// Event kinds the contract pack documents (`contracts/events/`).
pub const PLUGIN_EVENT_KINDS: &[&str] = &[
    "dev.matrixmedia.stream",
    "dev.matrixmedia.donation",
    "dev.matrixmedia.room_config",
];

/// The machine-readable contract summary, built from the constants the
/// server enforces (never a second literal).
pub fn plugin_capabilities() -> Value {
    json!({
        "contract_version": PLUGIN_CONTRACT_VERSION,
        "classes": PLUGIN_CLASSES,
        "scopes": mm_db::creator_keys::KNOWN_SCOPES,
        "event_kinds": PLUGIN_EVENT_KINDS,
        "limits": { "max_keys": mm_db::creator_keys::MAX_ACTIVE_KEYS_PER_CREATOR },
    })
}

/// `GET /_mm/client/v1/plugin-capabilities` — what a plugin can rely on.
async fn get_plugin_capabilities(_auth: AuthUser) -> Json<Value> {
    Json(plugin_capabilities())
}

/// `POST /creator/me/keys` body. Unknown fields are refused, so a client
/// cannot set `plugin_id` (or anything else the server owns).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCreatorKeyRequest {
    /// Display name, 1–80 characters after trimming; need not be unique.
    pub label: String,
    /// Non-empty subset of `KNOWN_SCOPES`.
    pub scopes: Vec<String>,
    /// Required for `ingest.publish` keys (a room the creator has joined);
    /// must be absent or null otherwise.
    #[serde(default)]
    pub default_room_id: Option<String>,
    /// RFC 3339, at least 60 s ahead; absent or null = no expiry.
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// The body of rotate and revoke: none, or `{}`. Unknown fields are refused.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotateCreatorKeyRequest {}

/// Expiry closer than this is refused, to allow for clock skew.
const MIN_EXPIRY_LEAD_SECONDS: i64 = 60;

fn invalid_key_request(message: impl Into<String>) -> ApiError {
    MMError::api(ErrorCode::InvalidRequest, message).into()
}

/// The one 404 for "no key of yours with that id": never created, someone
/// else's, or not a key id at all.
fn creator_key_not_found() -> ApiError {
    MMError::api(ErrorCode::NotFound, "key not found").into()
}

fn parse_key_id(id: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(id).map_err(|_| creator_key_not_found())
}

fn parse_key_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body)
        .map_err(|e| invalid_key_request(format!("invalid request body: {e}")))
}

/// An empty (or all-whitespace) body is the default, whatever its content
/// type says; anything else must be valid JSON for `T`.
fn parse_optional_key_body<T: serde::de::DeserializeOwned + Default>(
    body: &[u8],
) -> Result<T, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    parse_key_body(body)
}

fn parse_key_expiry(
    raw: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, ApiError> {
    let Some(raw) = raw else { return Ok(None) };
    let at = chrono::DateTime::parse_from_rfc3339(raw)
        .map_err(|_| invalid_key_request("expires_at must be an RFC 3339 timestamp"))?
        .with_timezone(&chrono::Utc);
    if at <= now + chrono::Duration::seconds(MIN_EXPIRY_LEAD_SECONDS) {
        return Err(invalid_key_request(
            "expires_at must be at least 60 seconds in the future",
        ));
    }
    Ok(Some(at))
}

/// Refuses when the creator already holds the maximum of active keys. Count
/// then insert: two racing requests can both pass (accepted; the cap is an
/// abuse bound, not a security boundary).
async fn refuse_if_at_key_cap(state: &SharedState, user_id: &str) -> Result<(), ApiError> {
    let max = mm_db::creator_keys::MAX_ACTIVE_KEYS_PER_CREATOR;
    let active = mm_db::creator_keys::count_active(&state.db_pool, user_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if active >= max as i64 {
        return Err(invalid_key_request(format!(
            "at most {max} active keys per creator; revoke one first"
        )));
    }
    Ok(())
}

fn creator_key_view(
    row: &mm_db::creator_keys::CreatorKeyRow,
    now: chrono::DateTime<chrono::Utc>,
) -> Value {
    json!({
        "id": row.id.to_string(),
        "label": row.label,
        "masked_key": mm_db::ingest_db::mask(&row.key_prefix),
        "scopes": row.scopes,
        "default_room_id": row.default_room_id,
        "plugin_id": row.plugin_id,
        "created_at": row.created_at.to_rfc3339(),
        "last_used_at": row.last_used_at.map(|d| d.to_rfc3339()),
        "expires_at": row.expires_at.map(|d| d.to_rfc3339()),
        "revoked": row.revoked_at.is_some(),
        "state": row.state(now).as_str(),
    })
}

/// `GET /creator/me/keys` — every labelled key, revoked and expired
/// included, newest first; masked only.
async fn list_my_keys(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let rows = mm_db::creator_keys::list_for_creator(&state.db_pool, auth.user_id.0.as_str())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let now = chrono::Utc::now();
    let keys: Vec<Value> = rows.iter().map(|r| creator_key_view(r, now)).collect();
    Ok(Json(json!({ "keys": keys })))
}

/// `POST /creator/me/keys` — mint a labelled key; the full key is in the
/// response once. Checks, in this order: suspended → shape (label, scopes,
/// expiry) → ingest room (required for `ingest.publish`, and one the creator
/// has joined, exactly as for the primary key's default room) → cap → insert.
async fn create_my_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> Result<(axum::http::StatusCode, Json<Value>), ApiError> {
    use mm_db::creator_keys as keys;
    let user = auth.user_id.0.as_str();
    refuse_if_suspended(&state, user).await?;

    let req: CreateCreatorKeyRequest = parse_key_body(&body)?;
    let label = req.label.trim();
    if label.is_empty() || label.chars().count() > keys::MAX_LABEL_CHARS {
        return Err(invalid_key_request(format!(
            "label must be 1 to {} characters",
            keys::MAX_LABEL_CHARS
        )));
    }
    let scopes =
        keys::canonical_scopes(&req.scopes).map_err(|e| invalid_key_request(e.to_string()))?;
    let expires_at = parse_key_expiry(req.expires_at.as_deref(), chrono::Utc::now())?;

    // A key that publishes lands in its own default room, which must be one
    // the creator could go live in (SEARCH-18), checked as the primary key's
    // default room is. Without a room a publish key could never resolve.
    let publishes = keys::has_scope(&scopes, keys::SCOPE_INGEST_PUBLISH);
    match (publishes, req.default_room_id.as_deref()) {
        (true, Some(room)) => {
            crate::channels::refuse_if_blocked(&state.db_pool, Some(room)).await?;
            crate::access::require_joined_room(&state.config(), user, room).await?;
        }
        (true, None) => {
            return Err(invalid_key_request(
                "an ingest.publish key needs a default_room_id",
            ));
        }
        (false, Some(_)) => {
            return Err(invalid_key_request(
                "default_room_id is only for ingest.publish keys",
            ));
        }
        (false, None) => {}
    }

    refuse_if_at_key_cap(&state, user).await?;

    let generated = keys::generate_scoped_key(&scopes);
    let new = keys::NewCreatorKey {
        label: label.to_string(),
        scopes,
        default_room_id: req.default_room_id,
        expires_at,
    };
    let row = keys::create_key(&state.db_pool, user, &generated, &new)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    tracing::info!(user_id = %user, key_id = %row.id, "labelled key created");
    let mut view = creator_key_view(&row, chrono::Utc::now());
    // The one response besides rotate that ever carries the plaintext key.
    view["key"] = json!(generated.plaintext);
    Ok((axum::http::StatusCode::CREATED, Json(view)))
}

/// `POST /creator/me/keys/{id}/rotate` — replace the key in one statement;
/// the old key stops resolving at once. Rotating a revoked key revives it,
/// so it must fit under the cap like a new key; rotating an expired key is
/// refused (the new key would be dead on arrival).
async fn rotate_my_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    use mm_db::creator_keys as keys;
    let user = auth.user_id.0.as_str();
    refuse_if_suspended(&state, user).await?;
    let RotateCreatorKeyRequest {} = parse_optional_key_body(&body)?;
    let id = parse_key_id(&id)?;

    let existing = keys::get_owned(&state.db_pool, user, id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(creator_key_not_found)?;
    if existing.expires_at.is_some_and(|t| t <= chrono::Utc::now()) {
        return Err(invalid_key_request("key expired — create a new key"));
    }
    if existing.revoked_at.is_some() {
        refuse_if_at_key_cap(&state, user).await?;
    }

    // Same scopes, so the same key shape (mm_live_ for ingest keys).
    let generated = keys::generate_scoped_key(&existing.scopes);
    let Some(row) = keys::rotate_key(&state.db_pool, user, id, &generated)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    else {
        // The UPDATE refuses expired rows itself. The row was owned and
        // unexpired at the read above, so an owned row now means it expired
        // in between: same answer as the up-front expiry check.
        let still_owned = keys::get_owned(&state.db_pool, user, id)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?
            .is_some();
        return Err(if still_owned {
            invalid_key_request("key expired — create a new key")
        } else {
            creator_key_not_found()
        });
    };
    tracing::info!(user_id = %user, key_id = %row.id, "labelled key rotated");
    let mut view = creator_key_view(&row, chrono::Utc::now());
    view["key"] = json!(generated.plaintext);
    Ok(Json(view))
}

/// `POST /creator/me/keys/{id}/revoke` — idempotent. Allowed while suspended:
/// it only takes access away.
async fn revoke_my_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let user = auth.user_id.0.as_str();
    let RotateCreatorKeyRequest {} = parse_optional_key_body(&body)?;
    let id = parse_key_id(&id)?;
    let existed = mm_db::creator_keys::revoke_key(&state.db_pool, user, id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if !existed {
        return Err(creator_key_not_found());
    }
    tracing::info!(user_id = %user, key_id = %id, "labelled key revoked");
    Ok(Json(json!({ "revoked": true })))
}
