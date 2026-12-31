//! Per-room MM controls: stream-host permissions and "enable MM" (invite the
//! appservice bot into a room so MM features start working there).

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;

use mm_core::error::{ErrorCode, MMError};

use crate::access::{require_room_control, require_room_id};
use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/rooms/{room_id}/stream-permissions", get(get_permissions))
        .route("/rooms/{room_id}/stream-permissions", put(put_permissions))
        .route("/rooms/{room_id}/stream-permissions/claim", post(claim_owner))
        .route("/rooms/{room_id}/enable-mm", post(enable_mm))
        .route("/rooms/{room_id}/mm-config", get(get_mm_config))
        .route("/rooms/{room_id}/mm-config", put(put_mm_config))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Stream-host permissions
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct StreamPermissions {
    /// "open" (anyone) or "restricted" (allowlist only).
    pub mode: String,
    /// User who controls this room's permissions. None if unclaimed.
    pub owner_user_id: Option<String>,
    /// Allowlist (only used when mode = "restricted"). Always includes owner.
    pub allowed_user_ids: Vec<String>,
}

impl Default for StreamPermissions {
    fn default() -> Self {
        Self {
            mode: "open".to_owned(),
            owner_user_id: None,
            allowed_user_ids: Vec::new(),
        }
    }
}

async fn get_permissions(
    _auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<StreamPermissions>, ApiError> {
    require_room_id(&room_id)?;
    Ok(Json(load_permissions(&state, &room_id).await?))
}

async fn put_permissions(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    Json(req): Json<StreamPermissions>,
) -> Result<Json<StreamPermissions>, ApiError> {
    let pool = pg(&state)?;
    let me = auth.user_id.0.as_str();
    require_room_control(&state.config(), &state.hs_client, me, &room_id).await?;

    let owned = |cur: StreamPermissions| match cur.owner_user_id.as_deref() {
        Some(owner) if owner == me => Ok(()),
        Some(_) => Err(MMError::api(ErrorCode::Forbidden, "only the room owner can change permissions")),
        None => Err(MMError::api(
            ErrorCode::Forbidden,
            "room has no owner yet — call POST /rooms/{id}/stream-permissions/claim first",
        )),
    };
    owned(load_permissions(&state, &room_id).await?)?;
    if !["open", "restricted"].contains(&req.mode.as_str()) {
        return Err(MMError::api(ErrorCode::InvalidAmount, "mode must be 'open' or 'restricted'").into());
    }

    // Owner is always allowed; dedupe.
    let mut allowed = req.allowed_user_ids.clone();
    if !allowed.iter().any(|u| u == me) {
        allowed.push(me.to_owned());
    }
    allowed.sort();
    allowed.dedup();

    // An owner has a row: the claim made it. It is gone, or somebody else's, when an
    // administrator removed the claim after it was read above.
    let saved = sqlx::query(
        "UPDATE mm_room_stream_hosts
            SET mode = $3, allowed_user_ids = $4, updated_at = now()
         WHERE matrix_room_id = $1 AND owner_user_id = $2",
    )
    .bind(&room_id)
    .bind(me)
    .bind(&req.mode)
    .bind(&allowed)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if saved.rows_affected() == 0 {
        owned(load_permissions(&state, &room_id).await?)?;
        // Claimed again by the same person in this very moment.
        return Err(MMError::api(ErrorCode::Forbidden, "the claim was removed; try again").into());
    }

    Ok(Json(StreamPermissions {
        mode: req.mode,
        owner_user_id: Some(me.to_owned()),
        allowed_user_ids: allowed,
    }))
}

/// First-claim-wins ownership, among the people who manage the room
/// ([`require_room_control`]). Once owned, a different user cannot claim; an administrator
/// can remove a claim (`admin::admin_reset_stream_permissions`).
async fn claim_owner(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<StreamPermissions>, ApiError> {
    let pool = pg(&state)?;
    let me = auth.user_id.0.as_str();
    require_room_control(&state.config(), &state.hs_client, me, &room_id).await?;

    let mut cur = load_permissions(&state, &room_id).await?;
    if cur.owner_user_id.is_none() {
        sqlx::query(
            "INSERT INTO mm_room_stream_hosts
                (matrix_room_id, mode, owner_user_id, allowed_user_ids, updated_at)
             VALUES ($1, 'open', $2, ARRAY[$2], now())
             ON CONFLICT (matrix_room_id) DO UPDATE
                SET owner_user_id = EXCLUDED.owner_user_id,
                    allowed_user_ids = EXCLUDED.allowed_user_ids,
                    updated_at = now()
             WHERE mm_room_stream_hosts.owner_user_id IS NULL",
        )
        .bind(&room_id)
        .bind(me)
        .execute(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
        // Who owns the room now is not known from the INSERT: it changes nothing when
        // someone else claimed the room after it was read above.
        cur = load_permissions(&state, &room_id).await?;
    }

    let refusal = match cur.owner_user_id.as_deref() {
        Some(owner) if owner == me => return Ok(Json(cur)),
        Some(owner) => format!("room is already owned by {owner}"),
        // Only when an administrator removes the claim in this very moment.
        None => "the claim was removed; try again".to_owned(),
    };
    Err(MMError::api(ErrorCode::Forbidden, refusal).into())
}

/// Permission gate used by stream creation.
///
/// Returns Ok if the user is allowed to host a stream in this room.
pub async fn check_can_host(
    state: &SharedState,
    matrix_room_id: &str,
    user_id: &str,
) -> Result<(), ApiError> {
    let perms = load_permissions(state, matrix_room_id).await?;
    if perms.mode == "open" {
        return Ok(());
    }
    if perms.allowed_user_ids.iter().any(|u| u == user_id) {
        return Ok(());
    }
    Err(MMError::api(
        ErrorCode::Forbidden,
        "you are not on this room's stream-host allowlist",
    )
    .into())
}

async fn load_permissions(
    state: &SharedState,
    matrix_room_id: &str,
) -> Result<StreamPermissions, ApiError> {
    let pool = match state.payments_pool() {
        Some(p) => p,
        None => return Ok(StreamPermissions::default()),
    };
    let row = sqlx::query(
        "SELECT mode, owner_user_id, allowed_user_ids
         FROM mm_room_stream_hosts WHERE matrix_room_id = $1",
    )
    .bind(matrix_room_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(match row {
        Some(r) => StreamPermissions {
            mode: r.try_get("mode").unwrap_or_else(|_| "open".to_owned()),
            owner_user_id: r.try_get("owner_user_id").ok(),
            allowed_user_ids: r.try_get::<Vec<String>, _>("allowed_user_ids").unwrap_or_default(),
        },
        None => StreamPermissions::default(),
    })
}

fn pg(state: &SharedState) -> Result<&sqlx::PgPool, ApiError> {
    state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "PostgreSQL not configured").into())
}

// ---------------------------------------------------------------------------
// Enable MM in a room (invite the appservice bot)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct EnableMMResponse {
    ok: bool,
    bot_user_id: String,
    message: String,
}

/// Outcome of [`ensure_bot_in_room`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotInviteOutcome {
    /// Bot was newly invited + joined this call.
    JoinedNow,
    /// Bot was already a member; nothing to do.
    AlreadyMember,
}

/// Reusable helper: make sure `@mmbot` is a power-level-100 member of
/// `room_id`. Idempotent — safe to call on every `POST /streams`.
///
/// Sequence:
///   0. Ask, as the bot, whether it is in the room. Then steps 2 and 3 are left out: the
///      homeserver counts every invitation of the bot, also a needless one, and takes only so
///      many (Synapse: 5 in a row, then one in 5.5 minutes, for the whole server).
///   1. Mint a short-lived access token for `user_mxid` via Synapse admin
///      shared-secret login (`/_synapse/admin/v1/users/{user}/login`).
///   2. Have that user invite `@mmbot` (skipped silently if already joined). When the
///      homeserver takes no more invitations, step 3 is tried all the same: a public room lets
///      the bot in without one.
///   3. Have `@mmbot` accept via the AS token + `?user_id=` (skipped if
///      already joined). This eliminates the dependency on the AS
///      `/transactions` round-trip — Synapse never has to push the
///      `m.room.member: invite` event to mm-core for auto-join, because
///      mm-core joins inline.
///   4. PUT `m.room.power_levels` with the bot at 100, as the user (their
///      bearer). Before room version 12, no other user at 100 can then kick
///      or demote the bot. From room version 12 (MSC4289) the room's creators
///      outrank every power level: a person who created the room can always
///      kick or demote the bot, and nothing written here changes that. A bot
///      that is itself a creator (it created the room, or is in
///      `additional_creators`) already outranks everyone and is never written
///      into `users`; the homeserver refuses a creator there.
///
/// Returns [`BotInviteOutcome::AlreadyMember`] only when step 0 said so, or
/// steps 2 *and* 3 both reported "already" — i.e. nothing changed.
///
/// Errors propagate as [`ApiError`] when:
///   - the homeserver takes no more invitations of the bot for now
///     ([`ErrorCode::RateLimited`] with the wait, see [`invites_refused_for`]);
///   - `synapse_admin_token` is not configured ([`ErrorCode::FeatureDisabled`]);
///   - The Synapse admin login, invite, or join request fails for any other
///     reason.
///
/// The PL=100 promote step is best-effort: a failure is logged and
/// swallowed so a quirky `power_levels` payload doesn't block the feed
/// fan-out path. Without promotion the bot is merely kickable, not
/// missing — feed emission still works.
pub(crate) async fn ensure_bot_in_room(
    state: &SharedState,
    user_mxid: &str,
    room_id: &str,
) -> Result<BotInviteOutcome, ApiError> {
    let cfg = state.config();
    ensure_bot_in_room_cfg(&cfg.matrix, user_mxid, room_id).await
}

/// Config-scoped core of [`ensure_bot_in_room`] — takes only the
/// [`MatrixConfig`] it actually uses, so the stream-lifecycle finalize path
/// can run it without a full `SharedState` (testable against a stub
/// homeserver).
pub async fn ensure_bot_in_room_cfg(
    cfg: &mm_core::config::MatrixConfig,
    user_mxid: &str,
    room_id: &str,
) -> Result<BotInviteOutcome, ApiError> {
    let bot_user_id = if cfg.server_name.is_empty() {
        format!("@{}:localhost", cfg.bot_localpart)
    } else {
        format!("@{}:{}", cfg.bot_localpart, cfg.server_name)
    };

    if cfg.synapse_admin_token.is_empty() {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "Synapse admin token not configured — cannot invite bot on user's behalf",
        )
        .into());
    }
    if cfg.as_token.is_empty() {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "Matrix AS token not configured — cannot have bot accept invite",
        )
        .into());
    }

    let client = mm_core::http::shared();
    let base = cfg.homeserver_url.trim_end_matches('/');
    let room_enc = urlencoding::encode(room_id);
    let bot_enc = urlencoding::encode(&bot_user_id);

    // 0) Anything but a clear yes is a no: then the invitation decides.
    let is_in = bot_is_in(&client, base, &cfg.as_token, &room_enc, &bot_enc).await;

    // 1) Mint a short-lived access token impersonating the user.
    let login_url = format!(
        "{base}/_synapse/admin/v1/users/{}/login",
        urlencoding::encode(user_mxid)
    );
    let login_resp = client
        .post(&login_url)
        .bearer_auth(&cfg.synapse_admin_token)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("synapse login proxy failed: {e}")))?;
    if !login_resp.status().is_success() {
        let status = login_resp.status();
        let body = login_resp.text().await.unwrap_or_default();
        return Err(MMError::Internal(format!("synapse user-login failed {status}: {body}")).into());
    }
    let login_body: Value = login_resp
        .json()
        .await
        .map_err(|e| MMError::Internal(format!("parse login response: {e}")))?;
    let user_token = login_body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| MMError::Internal("missing access_token in login response".into()))?
        .to_owned();

    // 2) and 3)
    let outcome = if is_in {
        BotInviteOutcome::AlreadyMember
    } else {
        bring_bot_in(&client, base, cfg, &user_token, &room_enc, &bot_user_id).await?
    };

    // 4) List the bot at PL 100 (step 4 above, including the room-v12 limits). Best-effort.
    if let Err(e) = promote_bot_to_pl100(&client, base, &user_token, &room_enc, &bot_user_id).await
    {
        tracing::warn!(
            room_id = %room_id,
            bot_user_id = %bot_user_id,
            error = %e,
            "Failed to promote bot to PL=100 (continuing; bot remains kickable)"
        );
    }
    Ok(outcome)
}

/// How long the homeserver takes no invitation of the bot, when that is why
/// [`ensure_bot_in_room`] failed.
pub(crate) fn invites_refused_for(e: &ApiError) -> Option<Duration> {
    match &e.0 {
        MMError::Api { code: ErrorCode::RateLimited, retry_after_ms: Some(ms), .. } => {
            Some(Duration::from_millis(*ms))
        }
        _ => None,
    }
}

/// Whether the bot can read its own membership in the room, and it says `join`. Outside a room
/// Synapse answers 403, and after a kick `leave`.
async fn bot_is_in(
    client: &reqwest::Client,
    base: &str,
    as_token: &str,
    room_enc: &str,
    bot_enc: &str,
) -> bool {
    let url = format!(
        "{base}/_matrix/client/v3/rooms/{room_enc}/state/m.room.member/{bot_enc}?user_id={bot_enc}"
    );
    let Ok(resp) = client.get(&url).bearer_auth(as_token).send().await else {
        return false;
    };
    resp.status().is_success()
        && resp.json::<Value>().await.is_ok_and(|member| member["membership"] == "join")
}

/// Steps 2 and 3 of [`ensure_bot_in_room`]: the user invites the bot, and the bot joins.
async fn bring_bot_in(
    client: &reqwest::Client,
    base: &str,
    cfg: &mm_core::config::MatrixConfig,
    user_token: &str,
    room_enc: &str,
    bot_user_id: &str,
) -> Result<BotInviteOutcome, ApiError> {
    // 2) Invite the bot as the user.
    let invite_resp = client
        .post(&format!("{base}/_matrix/client/v3/rooms/{room_enc}/invite"))
        .bearer_auth(user_token)
        .json(&json!({ "user_id": bot_user_id }))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("invite request failed: {e}")))?;

    let invite_status = invite_resp.status();
    let mut refused_for_ms = None;
    let invite_already = if invite_status.is_success() {
        false
    } else if invite_status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        mm_core::metrics_global::BOT_INVITES_REFUSED.inc();
        let body: Value = invite_resp.json().await.unwrap_or(json!({}));
        refused_for_ms = Some(body["retry_after_ms"].as_u64().unwrap_or(60_000));
        false
    } else {
        let body: Value = invite_resp.json().await.unwrap_or(json!({}));
        let code = body.get("errcode").and_then(|v| v.as_str()).unwrap_or("");
        let err_text = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
        if code == "M_FORBIDDEN" && err_text.contains("already") {
            true
        } else {
            return Err(MMError::Internal(format!(
                "invite returned {invite_status}: {err_text}"
            ))
            .into());
        }
    };

    // 3) AS bot accepts the invite. Uses the AS token + ?user_id=@mmbot
    //    impersonation. Idempotent — Synapse returns 200 with the room_id
    //    when the bot is already joined, or M_FORBIDDEN/M_UNKNOWN with
    //    "already in the room" on some versions.
    let bot_enc = urlencoding::encode(bot_user_id);
    let join_resp = client
        .post(&format!(
            "{base}/_matrix/client/v3/rooms/{room_enc}/join?user_id={bot_enc}"
        ))
        .bearer_auth(&cfg.as_token)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("AS join request failed: {e}")))?;

    let join_status = join_resp.status();
    let join_already = if join_status.is_success() {
        false
    } else {
        let body: Value = join_resp.json().await.unwrap_or(json!({}));
        let err_text = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
        if err_text.contains("already") {
            true
        } else if let Some(ms) = refused_for_ms {
            return Err(MMError::Api {
                code: ErrorCode::RateLimited,
                message: format!(
                    "The Matrix server takes no invitation of the bot right now. Try again in about {} min.",
                    ms.div_ceil(60_000)
                ),
                retry_after_ms: Some(ms),
            }
            .into());
        } else {
            return Err(
                MMError::Internal(format!("AS join returned {join_status}: {err_text}")).into(),
            );
        }
    };

    if invite_already && join_already {
        Ok(BotInviteOutcome::AlreadyMember)
    } else {
        Ok(BotInviteOutcome::JoinedNow)
    }
}

/// What to PUT so the bot is listed at 100, or `None` when it already holds
/// 100: it is a room-v12 creator (never written into `users`; the homeserver
/// refuses it) or is listed at 100 or more. `users_default` is deliberately
/// not counted: any user at 100 can lower it.
pub(crate) fn bot_promotion(
    power_levels: &Value,
    create: &Value,
    bot_user_id: &str,
) -> Result<Option<Value>, String> {
    let power = mm_matrix::client::RoomPower::from_raw(power_levels, create)
        .map_err(|e| format!("parse power_levels: {e}"))?;
    if power.privileged_creators.iter().any(|c| c == bot_user_id)
        || power
            .levels
            .users
            .get(bot_user_id)
            .is_some_and(|l| *l >= 100)
    {
        return Ok(None);
    }
    let mut content = power_levels.clone();
    if !content.get("users").is_some_and(Value::is_object) {
        content["users"] = json!({});
    }
    content["users"][bot_user_id] = json!(100);
    Ok(Some(content))
}

/// Read the room's power levels and create event and, unless [`bot_promotion`]
/// says the bot already holds 100 (listed at 100 or more, or a room-v12
/// creator), PUT the bot in at 100.
async fn promote_bot_to_pl100(
    client: &reqwest::Client,
    base: &str,
    user_token: &str,
    room_enc: &str,
    bot_user_id: &str,
) -> Result<(), String> {
    let get_url = format!("{base}/_matrix/client/v3/rooms/{room_enc}/state/m.room.power_levels");
    let resp = client
        .get(&get_url)
        .bearer_auth(user_token)
        .send()
        .await
        .map_err(|e| format!("GET power_levels: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GET power_levels returned {}", resp.status()));
    }
    let mut content: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse power_levels: {e}"))?;

    let create_url = format!("{base}/_matrix/client/v3/rooms/{room_enc}/state/m.room.create/");
    let create_resp = client
        .get(&create_url)
        .query(&[("format", "event")])
        .bearer_auth(user_token)
        .send()
        .await
        .map_err(|e| format!("GET create event: {e}"))?;
    if !create_resp.status().is_success() {
        return Err(format!(
            "GET create event returned {}",
            create_resp.status()
        ));
    }
    let create: Value = create_resp
        .json()
        .await
        .map_err(|e| format!("parse create event: {e}"))?;

    match bot_promotion(&content, &create, bot_user_id)? {
        None => return Ok(()),
        Some(c) => content = c,
    }

    let put_url = format!("{base}/_matrix/client/v3/rooms/{room_enc}/state/m.room.power_levels");
    let put_resp = client
        .put(&put_url)
        .bearer_auth(user_token)
        .json(&content)
        .send()
        .await
        .map_err(|e| format!("PUT power_levels: {e}"))?;
    if !put_resp.status().is_success() {
        return Err(format!(
            "PUT power_levels returned {}: {}",
            put_resp.status(),
            put_resp.text().await.unwrap_or_default()
        ));
    }
    Ok(())
}

/// Invite the MM appservice bot into a room. The user must already be in the
/// room with sufficient power level to invite; delegates to [`ensure_bot_in_room`].
async fn enable_mm(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<EnableMMResponse>, ApiError> {
    require_room_id(&room_id)?;
    let config = state.config();
    let cfg = &config.matrix;
    let bot_user_id = if cfg.server_name.is_empty() {
        format!("@{}:localhost", cfg.bot_localpart)
    } else {
        format!("@{}:{}", cfg.bot_localpart, cfg.server_name)
    };
    let message = match ensure_bot_in_room(&state, auth.user_id.0.as_str(), &room_id).await? {
        BotInviteOutcome::AlreadyMember => "bot is already in the room".into(),
        BotInviteOutcome::JoinedNow => "bot invited + joined + promoted to PL=100".into(),
    };
    // ADR-0011: the MM-room marker (best-effort; skipped when it is already
    // recorded with the same content).
    crate::room_marker::ensure_room_marker_for(&state, &room_id).await;
    Ok(Json(EnableMMResponse { ok: true, bot_user_id, message }))
}

// ---------------------------------------------------------------------------
// Per-room MatrixMedia opt-out toggle  (V019)
// ---------------------------------------------------------------------------
//
// `enabled = false` hides every MM affordance (Tip, Subscribe, LIVE banner,
// Lightning section) in that room across every client. Default = true so
// existing rooms behave as today — only an explicit admin opt-out hides MM.
//
// Auth model:
//   * GET — public, no auth. Viewers need to read this to know whether to
//     render MM features. Returning a value either way is harmless: the
//     answer is just "is this room MM-enabled?".
//   * PUT — auth required AND the caller must manage the Matrix room
//     (`require_room_control`). Where an owner is recorded for stream
//     permissions, only that owner may write.

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RoomMMConfig {
    pub matrix_room_id: String,
    pub mm_enabled: bool,
}

async fn get_mm_config(
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<RoomMMConfig>, ApiError> {
    require_room_id(&room_id)?;
    Ok(Json(load_mm_config(&state, &room_id).await?))
}

#[derive(Debug, Deserialize)]
struct PutMMConfigRequest {
    enabled: bool,
}

async fn put_mm_config(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    Json(req): Json<PutMMConfigRequest>,
) -> Result<Json<RoomMMConfig>, ApiError> {
    let pool = pg(&state)?;
    let me = auth.user_id.0.as_str();
    require_room_control(&state.config(), &state.hs_client, me, &room_id).await?;

    // Where stream permissions have a recorded owner, only the owner writes. With
    // none recorded, anyone who manages the room may.
    let perms = load_permissions(&state, &room_id).await?;
    if let Some(owner) = perms.owner_user_id.as_deref() {
        if owner != me {
            return Err(MMError::api(
                ErrorCode::Forbidden,
                "only the room owner can change MM config",
            )
            .into());
        }
    }

    sqlx::query(
        "INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by, updated_at)
         VALUES ($1, $2, $3, now())
         ON CONFLICT (matrix_room_id) DO UPDATE
            SET mm_enabled = EXCLUDED.mm_enabled,
                updated_by = EXCLUDED.updated_by,
                updated_at = now()",
    )
    .bind(&room_id)
    .bind(req.enabled)
    .bind(me)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    // ADR-0011: the marker mirrors the switch (best-effort).
    crate::room_marker::ensure_room_marker_for(&state, &room_id).await;

    Ok(Json(RoomMMConfig {
        matrix_room_id: room_id,
        mm_enabled: req.enabled,
    }))
}

pub(crate) async fn load_mm_config(
    state: &SharedState,
    matrix_room_id: &str,
) -> Result<RoomMMConfig, ApiError> {
    let default = RoomMMConfig {
        matrix_room_id: matrix_room_id.to_owned(),
        mm_enabled: true,
    };
    let pool = match state.payments_pool() {
        Some(p) => p,
        None => return Ok(default),
    };
    let row = sqlx::query("SELECT mm_enabled FROM mm_room_config WHERE matrix_room_id = $1")
        .bind(matrix_room_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(match row {
        Some(r) => RoomMMConfig {
            matrix_room_id: matrix_room_id.to_owned(),
            mm_enabled: r.try_get("mm_enabled").unwrap_or(true),
        },
        None => default,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOT: &str = "@mmbot:x";

    fn create(sender: &str, version: &str, additional: &[&str]) -> Value {
        json!({"sender": sender, "content": {"room_version": version, "additional_creators": additional}})
    }

    #[test]
    fn before_v12_the_bot_is_listed_at_100_and_everything_else_kept() {
        let c = create("@alice:x", "10", &[]);
        let out = bot_promotion(&json!({"users": {"@alice:x": 100}, "ban": 50}), &c, BOT)
            .unwrap()
            .unwrap();
        assert_eq!(out["users"], json!({"@alice:x": 100, BOT: 100}));
        assert_eq!(out["ban"], 50);
        assert_eq!(bot_promotion(&out, &c, BOT), Ok(None));
        // users_default alone does not count: any user at 100 can lower it.
        let out = bot_promotion(&json!({"users_default": 100}), &c, BOT)
            .unwrap()
            .unwrap();
        assert_eq!(out["users"], json!({BOT: 100}));
    }

    #[test]
    fn a_v12_creator_bot_is_never_written_into_users() {
        let pl = json!({"users": {"@alice:x": 50}});
        assert_eq!(bot_promotion(&pl, &create(BOT, "12", &[]), BOT), Ok(None));
        assert_eq!(
            bot_promotion(&pl, &create("@alice:x", "12", &[BOT]), BOT),
            Ok(None)
        );
    }

    #[test]
    fn in_a_v12_room_a_human_created_the_bot_is_listed_and_the_creator_is_not() {
        let out = bot_promotion(&json!({"users": {}}), &create("@alice:x", "12", &[]), BOT)
            .unwrap()
            .unwrap();
        assert_eq!(out["users"], json!({BOT: 100}));
    }

    #[test]
    fn a_content_only_create_body_cannot_name_the_sender() {
        // A homeserver ignoring format=event: the sender is unknown, so the promotion is
        // attempted; if the bot is the creator the homeserver refuses it (logged, as today).
        assert!(
            bot_promotion(&json!({"users": {}}), &json!({"room_version": "12"}), BOT)
                .unwrap()
                .is_some()
        );
        assert!(bot_promotion(&json!("x"), &json!({}), BOT).is_err());
    }
}
