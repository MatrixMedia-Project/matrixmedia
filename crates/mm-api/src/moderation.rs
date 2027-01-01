//! Content moderation (E3): our own report route, operator queue, takedown actions,
//! append-only audit. New tables via `mm_db::moderation_db` (raw PgPool on
//! `state.db_pool`); Synapse admin calls reuse the Bearer-token pattern.
//! What comes in through Matrix, and who is told, is in [`crate::reports`]. How a message and its
//! files are taken away is in [`crate::takedown`], what becomes of a channel in [`crate::channels`].

use axum::{
    extract::{Path, Query, State},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::middleware::{AdminAuth, AuthUser};
use crate::state::SharedState;
use mm_core::error::{ErrorCode, MMError};

#[derive(Debug, Deserialize)]
pub struct ReportRequest {
    pub target_type: String, // stream | recording | user | room
    pub target_id: String,
    pub reason: String,
    #[serde(default)]
    pub details: Option<String>,
}

const MM_REPORT_TARGETS: [&str; 4] = ["stream", "recording", "user", "room"];

/// `POST /_mm/client/v1/moderation/report`
///
/// Authenticated reporter submits a report against a stream, recording, user or
/// room. Returns the new report id.
async fn submit_report(
    State(state): State<SharedState>,
    auth: AuthUser,
    Json(req): Json<ReportRequest>,
) -> Result<Json<Value>, ApiError> {
    if !MM_REPORT_TARGETS.contains(&req.target_type.as_str()) {
        return Err(MMError::api(ErrorCode::InvalidRequest, "invalid target_type").into());
    }
    if !crate::reports::is_id(&req.target_type, &req.target_id) {
        return Err(MMError::api(ErrorCode::InvalidRequest, "invalid target_id").into());
    }
    if req.reason.trim().is_empty() {
        return Err(MMError::api(ErrorCode::InvalidRequest, "reason required").into());
    }

    let reporter = auth.user_id.0;

    // Per-reporter rate limit (keyed on MXID, 10/hr) so cross-IP abuse from
    // the same account still throttles.
    if state.moderation_report_limiter.allow(&reporter).is_err() {
        return Err(MMError::api(ErrorCode::RateLimited, "too many reports").into());
    }

    let id = crate::reports::keep(
        &state,
        "mm",
        &req.target_type,
        &req.target_id,
        &reporter,
        &req.reason,
        req.details.as_deref(),
    )
    .await?;

    Ok(Json(json!({ "ok": true, "id": id })))
}

/// Build the moderation client router (mounted under `/_mm/client/v1`).
pub fn client_routes(state: SharedState) -> Router {
    Router::new()
        .route("/moderation/report", post(submit_report))
        .with_state(state)
}

// ===========================================================================
// Task B1 — Synapse admin helpers
// ===========================================================================

/// Build a `(client, base_url, admin_token)` triple for Synapse admin calls.
///
/// Mirrors `admin::synapse_client`; replicated here (that helper is private to
/// the `admin` module) so the moderation surface stays self-contained.
fn synapse(state: &SharedState) -> Result<(reqwest::Client, String, String), ApiError> {
    let cfg = state.config();
    let token = &cfg.matrix.synapse_admin_token;
    if token.is_empty() {
        return Err(MMError::api(ErrorCode::Internal, "MM_SYNAPSE_ADMIN_TOKEN not configured").into());
    }
    let base = cfg.matrix.homeserver_url.clone();
    Ok((mm_core::http::shared().clone(), base, token.clone()))
}

/// `PUT /_synapse/admin/v1/suspend/{user}` — suspend or un-suspend a user.
///
/// Kept `pub` so the action handler (and future tests / background tasks) can
/// drive Synapse suspension directly.
pub async fn synapse_set_suspended(
    state: &SharedState,
    user_id: &str,
    suspend: bool,
) -> Result<(), ApiError> {
    let (client, base, token) = synapse(state)?;
    let encoded = urlencoding::encode(user_id);
    let url = format!("{base}/_synapse/admin/v1/suspend/{encoded}");

    let resp = client
        .put(&url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "suspend": suspend }))
        .send()
        .await
        .map_err(|e| MMError::Homeserver(format!("the Matrix server does not answer: {e}")))?;
    agreed(resp).await
}

/// Nothing, or what Synapse has against it. Only operators read this.
async fn agreed(resp: reqwest::Response) -> Result<(), ApiError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let body: Value = resp.json().await.unwrap_or(json!({}));
    let why = body["error"].as_str().unwrap_or("no reason given");
    Err(MMError::Homeserver(format!("the Matrix server refused ({status}): {why}")).into())
}

/// Is this an account of another Matrix server? Synapse can neither suspend nor close it.
pub(crate) fn is_from_elsewhere(state: &SharedState, user_id: &str) -> bool {
    let config = state.config();
    let here = config.matrix.server_name.as_str();
    !here.is_empty() && crate::catalogue::server_part(user_id).is_some_and(|server| server != here)
}

// ===========================================================================
// Operator authorization + identity
// ===========================================================================

/// Reject demo admins; full admins pass.
fn require_operator(admin: &AdminAuth) -> Result<(), ApiError> {
    admin.require_admin()
}

/// Resolve the operator identity string for audit rows.
///
/// JWT-authenticated admins carry their MXID in `user_id`. The legacy static
/// admin token has no identity, so we derive a stable synthetic operator MXID
/// from the configured `server_name`.
pub(crate) fn operator_id(admin: &AdminAuth, state: &SharedState) -> String {
    admin
        .user_id
        .clone()
        .unwrap_or_else(|| format!("@operator:{}", state.config().matrix.server_name))
}

// ===========================================================================
// Reusable actuators (C4) — extracted core logic from admin.rs handlers
// ===========================================================================

/// Force-stop a live stream through the shared end path, like `admin::force_stop_stream`:
/// its recordings, every part of the broadcast, are finalised but withheld (hidden, never
/// announced) — the moderator publishes one with `unhide_recording`. Returns the withheld
/// recording ids for the audit log.
pub(crate) async fn actuate_force_stop_stream(
    state: &SharedState,
    stream_id: &str,
) -> Result<Vec<String>, ApiError> {
    use mm_core::types::StreamId;

    let sid = StreamId(stream_id.to_string());
    let stream = state
        .db
        .get_stream(&sid)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    let cfg = state.config();
    let outcome = crate::stream_lifecycle::end_and_finalise_stream(
        &crate::stream_lifecycle::EndContext::from_state(state, &cfg),
        &stream,
        crate::stream_lifecycle::RecordingRelease::Withhold,
    )
    .await?;
    Ok(outcome.withheld_recordings)
}

/// A recording that an operator wants to delete: also one that is hidden, or in a blocked channel.
pub(crate) async fn recording_to_delete(
    state: &SharedState,
    id: &str,
) -> Result<mm_db::models::Recording, MMError> {
    let found = match state.db.get_recording(id).await? {
        None => mm_db::moderation_db::any_recording(&state.db_pool, id)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?,
        shown => shown,
    };
    found
        .filter(|r| r.status != mm_db::models::RecordingStatus::Deleted.as_str())
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "recording not found"))
}

/// Force-delete a recording. One that is still being made is stopped first.
async fn actuate_delete_recording(state: &SharedState, recording_id: &str) -> Result<(), ApiError> {
    let recording = recording_to_delete(state, recording_id).await?;
    crate::recording_files::delete_recording(
        state,
        &recording,
        crate::recording_files::Deletion::Takedown,
    )
    .await?;
    Ok(())
}

/// Deactivate (erase) a Synapse user. Core logic mirrors
/// `admin::synapse_deactivate_user`.
async fn actuate_deactivate_user(state: &SharedState, user_id: &str) -> Result<(), ApiError> {
    let (client, base, token) = synapse(state)?;
    let encoded = urlencoding::encode(user_id);
    let url = format!("{base}/_synapse/admin/v1/deactivate/{encoded}");

    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "erase": true }))
        .send()
        .await
        .map_err(|e| MMError::Homeserver(format!("the Matrix server does not answer: {e}")))?;
    agreed(resp).await
}

/// The running broadcasts of `who`.
pub(crate) async fn running_broadcasts(
    pool: &sqlx::PgPool,
    who: &str,
) -> Result<Vec<String>, MMError> {
    sqlx::query_scalar("SELECT id FROM mm_streams WHERE host_user_id = $1 AND status = 'active'")
        .bind(who)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))
}

/// Ends the running broadcasts of somebody who is kept out from now on, each as a force-stop
/// does. Returns what goes into the audit log; what did not work is added to `unfinished`.
pub(crate) async fn end_broadcasts(state: &SharedState, who: &str, unfinished: &mut Vec<String>) -> Value {
    let running = running_broadcasts(&state.db_pool, who).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "moderation: the running broadcasts were not found");
        unfinished.push("Whether a broadcast is running is not known.".into());
        Vec::new()
    });
    let (mut ended, mut withheld) = (Vec::new(), Vec::new());
    for stream in running {
        match actuate_force_stop_stream(state, &stream).await {
            Ok(recordings) => {
                withheld.extend(recordings);
                ended.push(stream);
            }
            Err(e) => {
                tracing::error!(%stream, error = %e.0, "moderation: a broadcast was not ended");
                unfinished.push(format!("Broadcast {stream} could not be ended."));
            }
        }
    }
    json!({ "ended_streams": ended, "withheld_recordings": withheld })
}

/// Writes an operator's action into the append-only log. What was done outside of a report, by a
/// button that asks for no reason, says so.
pub(crate) async fn write_down(
    state: &SharedState,
    admin: &AdminAuth,
    action_type: &str,
    target_type: &str,
    target_id: &str,
    metadata: Value,
) -> Result<(), ApiError> {
    mm_db::moderation_db::append_action(
        &state.db_pool,
        &mm_db::moderation_db::NewAction {
            report_id: None,
            action_type,
            target_type,
            target_id,
            operator_id: &operator_id(admin, state),
            reason: "Done in the Operator Console, which asked for no reason",
            metadata,
        },
    )
    .await
    .map_err(|e| MMError::Internal(format!("append_action: {e}")))?;
    Ok(())
}

// ===========================================================================
// Task C3 — operator queue handlers
// ===========================================================================

#[derive(Debug, Deserialize)]
struct ListReportsParams {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

/// `GET /moderation/reports` — paginated operator queue.
async fn list_reports(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Query(params): Query<ListReportsParams>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let offset = params.offset.unwrap_or(0).max(0);
    let status = params.status.as_deref().filter(|s| !s.is_empty());

    let rows = mm_db::moderation_db::list_reports(&state.db_pool, status, limit, offset)
        .await
        .map_err(|e| MMError::Internal(format!("list_reports: {e}")))?;

    Ok(Json(json!({ "reports": rows })))
}

/// `GET /moderation/reports/{id}` — one report plus its action history.
async fn get_report(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    let report = known_report(&state, id).await?;
    let actions = mm_db::moderation_db::list_actions_for_report(&state.db_pool, id)
        .await
        .map_err(|e| MMError::Internal(format!("list_actions_for_report: {e}")))?;

    Ok(Json(json!({ "report": report, "actions": actions })))
}

/// `GET /moderation/reports/{id}/content` — what a reported message says, what kind of files came
/// with it, and whether it can be deleted from here; or what channel was reported.
async fn report_content(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;
    let report = known_report(&state, id).await?;
    Ok(Json(match report.target_type.as_str() {
        "room" => crate::channels::describe(&state, &report).await?,
        _ => crate::takedown::describe(&state, &report).await?,
    }))
}

async fn known_report(
    state: &SharedState,
    id: uuid::Uuid,
) -> Result<mm_db::moderation_db::ModerationReport, ApiError> {
    Ok(mm_db::moderation_db::get_report(&state.db_pool, id)
        .await
        .map_err(|e| MMError::Internal(format!("get_report: {e}")))?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "report not found"))?)
}

#[derive(Debug, Deserialize)]
struct UpdateStatusRequest {
    status: String,
    #[serde(default)]
    reason: String,
}

const REPORT_STATUSES: [&str; 3] = ["open", "actioned", "dismissed"];

/// `PUT /moderation/reports/{id}/status` — set a report's resolution state.
async fn update_status(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<uuid::Uuid>,
    Json(req): Json<UpdateStatusRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    if !REPORT_STATUSES.contains(&req.status.as_str()) {
        return Err(MMError::api(ErrorCode::InvalidRequest, "invalid status").into());
    }
    let op = operator_id(&admin, &state);

    let updated = mm_db::moderation_db::set_report_status(&state.db_pool, id, &req.status, &op)
        .await
        .map_err(|e| MMError::Internal(format!("set_report_status: {e}")))?;
    if !updated {
        return Err(MMError::api(ErrorCode::NotFound, "report not found").into());
    }

    let action = match req.status.as_str() {
        "dismissed" => Some("dismiss_report"),
        // Dealt with in another way than by the buttons, which set the status themselves.
        "actioned" => Some("resolve_report"),
        _ => None,
    };
    if let Some(action_type) = action {
        let id_str = id.to_string();
        mm_db::moderation_db::append_action(
            &state.db_pool,
            &mm_db::moderation_db::NewAction {
                report_id: Some(id),
                action_type,
                target_type: "report",
                target_id: &id_str,
                operator_id: &op,
                reason: &req.reason,
                metadata: json!({}),
            },
        )
        .await
        .map_err(|e| MMError::Internal(format!("append_action: {e}")))?;
    }

    Ok(Json(json!({ "ok": true })))
}

/// `POST /moderation/reports/sync` — fetch what is new in Synapse's lists now.
async fn sync_reports(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;
    let inserted = crate::reports::run_sync(&state).await?;
    Ok(Json(json!({ "ok": true, "inserted": inserted })))
}

/// `POST /moderation/reports/tell-test` — a test message to everybody who is told about reports.
/// `{"told": [{"way": "person:@ana:example.org", "sent": true, "error": null}, ...]}`; empty when
/// nobody is named and there is no room for alerts.
async fn tell_test(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;
    Ok(Json(json!({ "told": crate::reports::tell_a_test(&state).await })))
}

// ===========================================================================
// Task C4 — actions, audit, user views
// ===========================================================================

#[derive(Debug, Deserialize)]
struct ApplyActionRequest {
    action_type: String,
    target_type: String,
    target_id: String,
    #[serde(default)]
    report_id: Option<uuid::Uuid>,
    #[serde(default)]
    reason: String,
}

/// `POST /moderation/actions` — apply a takedown/moderation action, then record
/// it in the append-only audit log. An action that has begun is carried out and
/// recorded also when the moderator's connection breaks.
async fn apply_action(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Json(req): Json<ApplyActionRequest>,
) -> Result<Json<Value>, ApiError> {
    tokio::spawn(carry_out(admin, state, req))
        .await
        .map_err(|e| MMError::Internal(format!("moderation action: {e}")))?
}

/// The report of the message or the channel (`kind`) that `req` is about. Nothing else can be taken
/// away.
async fn report_about(
    state: &SharedState,
    req: &ApplyActionRequest,
    kind: &str,
) -> Result<mm_db::moderation_db::ModerationReport, ApiError> {
    let no = |why: &str| MMError::api(ErrorCode::InvalidRequest, why.to_owned());
    let id = req.report_id.ok_or_else(|| no("report_id required"))?;
    let report = known_report(state, id).await?;
    let asked = (req.target_type.as_str(), &req.target_id);
    if asked != (kind, &req.target_id) || asked != (report.target_type.as_str(), &report.target_id) {
        return Err(no("the report is not about this").into());
    }
    Ok(report)
}

/// Is a copy of the message kept? When anybody has reported it because of the safety of a child, or
/// the moderator now says so.
async fn must_be_kept(state: &SharedState, req: &ApplyActionRequest) -> Result<bool, ApiError> {
    use mm_db::moderation_db::{is_child_safety, is_child_safety_target};
    let reported = is_child_safety_target(&state.db_pool, "event", &req.target_id)
        .await
        .map_err(|e| MMError::Internal(format!("is_child_safety_target: {e}")))?;
    Ok(reported || is_child_safety(&req.reason, None))
}

async fn carry_out(
    admin: AdminAuth,
    state: SharedState,
    req: ApplyActionRequest,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    if req.reason.trim().is_empty() {
        return Err(MMError::api(ErrorCode::InvalidRequest, "reason required").into());
    }
    let op = operator_id(&admin, &state);
    let mut metadata = json!({});
    // What is left to do although the action took effect here.
    let mut unfinished: Vec<String> = Vec::new();
    let mut note = None;
    // Whether the report is dealt with when nothing is left to do.
    let mut closes = true;

    match req.action_type.as_str() {
        "force_stop_stream" => {
            let withheld = actuate_force_stop_stream(&state, &req.target_id).await?;
            metadata = json!({ "withheld_recordings": withheld });
        }
        "hide_recording" => {
            state.db.set_recording_hidden(&req.target_id, true).await?;
        }
        "unhide_recording" => {
            state.db.set_recording_hidden(&req.target_id, false).await?;
        }
        "delete_recording" => actuate_delete_recording(&state, &req.target_id).await?,
        // Here first: it must not depend on the homeserver whether somebody can go on.
        "suspend_user" => {
            mm_db::moderation_db::set_user_suspended(
                &state.db_pool,
                &req.target_id,
                true,
                &op,
                &req.reason,
            )
            .await
            .map_err(|e| MMError::Internal(format!("set_user_suspended: {e}")))?;
            metadata = end_broadcasts(&state, &req.target_id, &mut unfinished).await;
            if is_from_elsewhere(&state, &req.target_id) {
                metadata["other_server"] = json!(true);
            } else if let Err(e) = synapse_set_suspended(&state, &req.target_id, true).await {
                metadata["homeserver_error"] = json!(e.0.to_string());
                unfinished.push(format!("In Matrix the account is not suspended: {}.", e.0));
            }
        }
        "unsuspend_user" => {
            mm_db::moderation_db::set_user_suspended(
                &state.db_pool,
                &req.target_id,
                false,
                &op,
                &req.reason,
            )
            .await
            .map_err(|e| MMError::Internal(format!("set_user_suspended: {e}")))?;
            // Here first, too: a homeserver that never agrees must not keep them out for good.
            if !is_from_elsewhere(&state, &req.target_id)
                && let Err(e) = synapse_set_suspended(&state, &req.target_id, false).await
            {
                metadata["homeserver_error"] = json!(e.0.to_string());
                unfinished.push(format!("In Matrix the account may still be suspended: {}.", e.0));
            }
        }
        "deactivate_user" if is_from_elsewhere(&state, &req.target_id) => {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "This account belongs to another Matrix server, and only that one can close it. \
                 Suspend it: that keeps it out of MatrixMedia here.",
            )
            .into());
        }
        "deactivate_user" => {
            actuate_deactivate_user(&state, &req.target_id).await?;
            // Flag the erased account like a suspension, so every suspension gate
            // (catalogue eligibility, search) keeps it out for good.
            mm_db::moderation_db::set_user_suspended(
                &state.db_pool,
                &req.target_id,
                true,
                &op,
                "deactivated",
            )
            .await
            .map_err(|e| MMError::Internal(format!("set_user_suspended: {e}")))?;
            metadata = end_broadcasts(&state, &req.target_id, &mut unfinished).await;
            metadata["erase"] = json!(true);
        }
        "delete_message" | "lock_files" | "unlock_files" | "lock_user_files" => {
            use crate::takedown;
            let done = match req.action_type.as_str() {
                "delete_message" => {
                    let report = report_about(&state, &req, "event").await?;
                    let keep = must_be_kept(&state, &req).await?;
                    takedown::delete_message(&state, &report, keep).await?
                }
                "lock_files" => {
                    let report = report_about(&state, &req, "event").await?;
                    let keep = must_be_kept(&state, &req).await?;
                    takedown::lock_files(&state, &report, keep).await?
                }
                "unlock_files" => {
                    closes = false;
                    takedown::unlock_files(&state, &report_about(&state, &req, "event").await?).await?
                }
                _ => {
                    // A message that was reported is still there.
                    closes = match req.report_id {
                        Some(id) => known_report(&state, id).await?.target_type == "user",
                        None => false,
                    };
                    takedown::lock_user_files(&state, &req.target_id).await?
                }
            };
            metadata = done.metadata;
            unfinished = done.unfinished;
            note = done.note;
        }
        "block_channel" | "unblock_channel" | "close_channel" | "lock_channel_files" => {
            use crate::channels;
            let report = report_about(&state, &req, "room").await?;
            let done = match req.action_type.as_str() {
                "block_channel" => channels::block(&state, &report, &op).await?,
                "close_channel" => channels::close(&state, &report, &op).await?,
                // The channel that was reported is still there.
                other => {
                    closes = false;
                    match other {
                        "unblock_channel" => channels::unblock(&state, &report).await?,
                        _ => {
                            let room = channels::channel_of(&state, &report).await?;
                            crate::takedown::lock_channel_files(&state, room).await?
                        }
                    }
                }
            };
            metadata = done.metadata;
            unfinished = done.unfinished;
            note = done.note;
        }
        _ => return Err(MMError::api(ErrorCode::InvalidRequest, "unknown action").into()),
    }

    if !unfinished.is_empty() {
        metadata["unfinished"] = json!(unfinished);
    }
    mm_db::moderation_db::append_action(
        &state.db_pool,
        &mm_db::moderation_db::NewAction {
            report_id: req.report_id,
            action_type: &req.action_type,
            target_type: &req.target_type,
            target_id: &req.target_id,
            operator_id: &op,
            reason: &req.reason,
            metadata,
        },
    )
    .await
    .map_err(|e| MMError::Internal(format!("append_action: {e}")))?;

    // With something left to do the report stays open.
    if let Some(rid) = req.report_id.filter(|_| unfinished.is_empty() && closes) {
        let _ = mm_db::moderation_db::set_report_status(&state.db_pool, rid, "actioned", &op)
            .await
            .map_err(|e| MMError::Internal(format!("set_report_status: {e}")))?;
    }

    // The action took effect and is audited: bring search in line (best-effort,
    // never fails). Last, so a slow reconcile cannot cancel the audit write.
    crate::catalogue::on_moderation(&state, &req.action_type, &req.target_id).await;

    if !unfinished.is_empty() {
        let who = &req.target_id;
        let now = match req.action_type.as_str() {
            "suspend_user" | "deactivate_user" => format!("{who} is kept out of MatrixMedia."),
            "unsuspend_user" => format!("{who} is let into MatrixMedia again."),
            _ => "Not everything worked.".to_owned(),
        };
        let left = unfinished.join(" ");
        return Err(MMError::Homeserver(format!("{now} {left} Try again.")).into());
    }
    let mut answer = json!({ "ok": true });
    if let Some(note) = note {
        answer["note"] = note.into();
    }
    Ok(Json(answer))
}

#[derive(Debug, Deserialize)]
struct AuditParams {
    target_type: String,
    target_id: String,
    #[serde(default)]
    limit: Option<i64>,
}

/// `GET /moderation/audit` — append-only action history for a target.
async fn list_audit(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Query(params): Query<AuditParams>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    let limit = params.limit.unwrap_or(100).clamp(1, 500);
    let actions = mm_db::moderation_db::list_actions_for_target(
        &state.db_pool,
        &params.target_type,
        &params.target_id,
        limit,
    )
    .await
    .map_err(|e| MMError::Internal(format!("list_actions_for_target: {e}")))?;

    Ok(Json(json!({ "actions": actions })))
}

/// `GET /moderation/users/{user_id}` — current moderation state + history.
async fn user_status(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&admin)?;

    let moderation = mm_db::moderation_db::get_user_moderation(&state.db_pool, &user_id)
        .await
        .map_err(|e| MMError::Internal(format!("get_user_moderation: {e}")))?;

    let actions =
        mm_db::moderation_db::list_actions_for_target(&state.db_pool, "user", &user_id, 100)
            .await
            .map_err(|e| MMError::Internal(format!("list_actions_for_target: {e}")))?;

    Ok(Json(json!({ "moderation": moderation, "actions": actions })))
}

/// Build the moderation admin router (mounted under `/_mm/admin/v1`).
pub fn admin_routes(state: SharedState) -> Router {
    Router::new()
        .route("/moderation/reports", get(list_reports))
        .route("/moderation/reports/sync", post(sync_reports))
        .route("/moderation/reports/tell-test", post(tell_test))
        .route("/moderation/reports/{id}", get(get_report))
        .route("/moderation/reports/{id}/content", get(report_content))
        .route("/moderation/reports/{id}/status", put(update_status))
        .route("/moderation/actions", post(apply_action))
        .route("/moderation/audit", get(list_audit))
        .route("/moderation/users/{user_id}", get(user_status))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_target_types_accepted() {
        for t in ["stream", "recording", "user", "room"] {
            assert!(MM_REPORT_TARGETS.contains(&t));
        }
    }

    #[test]
    fn unknown_target_type_rejected() {
        assert!(!MM_REPORT_TARGETS.contains(&"channel"));
        assert!(!MM_REPORT_TARGETS.contains(&""));
    }
}
