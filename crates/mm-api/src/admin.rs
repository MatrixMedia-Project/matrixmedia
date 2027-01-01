use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use mm_ads::conversion::{Limits, validate::CAP_GRACE_MS};
use mm_ads::conversion_db::{self, MediaDbError};
use mm_ads::creative::{AdSlot, AdStatus};
use mm_core::auth::issue_admin_session_token;
use mm_core::error::{ErrorCode, MMError};
use mm_core::types::StreamId;
use mm_db::models::RecordingStatus;

use crate::client::RecordingResponse;
use crate::error::ApiError;
use crate::middleware::{AdminAuth, AdminRole};
use crate::recording_files::Deletion;
use crate::recording_links::RecordingLinks;
use crate::state::SharedState;

/// Build admin API routes.
pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/stats", get(stats))
        .route("/streams", get(list_streams))
        // ADR-0011: write the MM-room marker into every room the bot is in
        // (dry run by default).
        .route(
            "/room-markers/backfill",
            axum::routing::post(crate::room_marker::backfill_handler),
        )
        // Fill the search catalogue with every eligible existing item and
        // drop rows that should not be there (dry run by default).
        .route(
            "/catalogue/backfill",
            axum::routing::post(crate::catalogue::backfill_handler),
        )
        .route("/streams/{id}", get(get_stream).delete(force_stop_stream))
        .route("/recordings", get(admin_list_recordings))
        .route("/recordings/{id}", delete(admin_delete_recording))
        .route(
            "/recordings/{id}/captions/rerun",
            post(crate::client::rerun_recording_captions),
        )
        .route("/recordings/cleanup", post(admin_cleanup_recordings))
        // Payment admin
        .route("/donations", get(admin_list_donations))
        .route("/donations/{id}/status", put(admin_update_donation_status))
        .route("/lightning-stats", get(admin_lightning_stats))
        .route("/subscriptions", get(admin_list_subscriptions))
        .route(
            "/subscription-reconcile",
            get(admin_list_reconcile_runs).post(admin_run_reconcile),
        )
        .route("/content-gates", get(admin_list_content_gates))
        .route("/content-gates/{id}", delete(admin_remove_content_gate))
        // Forget who controls streaming in a room (its recorded owner and allowlist).
        .route("/rooms/{room_id}/stream-permissions", delete(admin_reset_stream_permissions))
        .route("/creators", get(admin_list_creators))
        // V047 per-user payments sandbox allowlist (dashboard "fake payment
        // allow"). Admin-only; the demo role is rejected by require_admin.
        .route("/payments-mock/users", get(admin_list_mock_users))
        .route(
            "/payments-mock/users/{user_id}",
            put(admin_set_mock_user).delete(admin_disable_mock_user),
        )
        .route("/creators/{user_id}/onboarding", put(admin_set_onboarding))
        // Phase 9: Operator Console platform endpoints
        .route("/platform/metrics-summary", get(platform_metrics_summary))
        .route("/platform/revenue", get(platform_revenue))
        .route("/platform/federation", get(platform_federation))
        .route("/platform/config-full", get(platform_config_full))
        .route("/platform/deployment", get(platform_deployment))
        // Synapse admin proxy (server-side — no Synapse creds in browser)
        .route("/synapse/users", get(synapse_list_users))
        .route("/synapse/users/{user_id}", put(synapse_upsert_user))
        .route("/synapse/deactivate/{user_id}", post(synapse_deactivate_user))
        // Phase 9: Advertising admin
        .route("/ads", get(admin_list_ads))
        .route("/ads", post(admin_upload_ad))
        .route("/ads/{id}", put(admin_update_ad))
        .route("/ads/{id}", delete(admin_delete_ad))
        .route("/ads/{id}/stats", get(admin_get_ad_stats))
        .route("/ads/analytics", get(admin_ad_analytics))
        // Dashboard auth endpoints (no AdminAuth required)
        .route("/auth-info", get(auth_info))
        .route("/login", post(admin_login))
        // System health (requires AdminAuth)
        .route("/system-health", get(system_health))
        // Phase 14: Server announcements (admin CRUD)
        .route("/announcements", post(admin_create_announcement))
        .route("/announcements", get(admin_list_announcements))
        .route("/announcements/{id}", delete(admin_expire_announcement))
        // Server-request ("Request a Server") intake
        .route("/server-requests", post(admin_create_server_request))
        .route("/server-requests", get(admin_list_server_requests))
        .route("/server-requests/{id}/status", put(admin_update_server_request_status))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Health check response types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: String,
    version: String,
    /// The git commit this build came from (see [`build_commit`]); `null` when the
    /// build did not record one.
    commit: Option<String>,
    checks: HealthChecks,
}

#[derive(Debug, Serialize)]
struct HealthChecks {
    database: ComponentHealth,
    homeserver: ComponentHealth,
    sfu: ComponentHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    redis: Option<ComponentHealth>,
}

#[derive(Debug, Serialize)]
struct ComponentHealth {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ---------------------------------------------------------------------------
// Stats response types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct StatsResponse {
    active_streams: usize,
    active_participants: usize,
    uptime_seconds: u64,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// The git commit this binary's image was built from. The Dockerfiles set
/// `MM_BUILD_COMMIT` from a build arg in the runtime stage (not the compile stage,
/// so a new commit does not invalidate the cached compile). It is read at runtime and
/// is not a setting. `None` for a build that did not pass one (e.g. `cargo run`).
fn build_commit() -> Option<String> {
    std::env::var("MM_BUILD_COMMIT")
        .ok()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
}

/// GET /health -- Component-level health check.
///
/// Checks DB, SFU, and homeserver connectivity. Returns per-component status
/// with latency measurements.
async fn health(_admin: AdminAuth, State(state): State<SharedState>) -> Json<HealthResponse> {
    // Health is safe for all roles (admin and demo).
    // Check database.
    let db_health = {
        let start = std::time::Instant::now();
        match state.db.health_check().await {
            Ok(()) => ComponentHealth {
                status: "ok".to_string(),
                latency_ms: Some(start.elapsed().as_millis() as u64),
                error: None,
            },
            Err(e) => {
                tracing::error!(component = "database", error = %e, "Health check failed");
                ComponentHealth {
                    status: "error".to_string(),
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    error: Some("service unavailable".to_string()),
                }
            }
        }
    };

    // Check homeserver.
    let hs_health = {
        let start = std::time::Instant::now();
        match state.hs_client.whoami().await {
            Ok(_) => ComponentHealth {
                status: "ok".to_string(),
                latency_ms: Some(start.elapsed().as_millis() as u64),
                error: None,
            },
            Err(e) => {
                tracing::error!(component = "homeserver", error = %e, "Health check failed");
                ComponentHealth {
                    status: "error".to_string(),
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    error: Some("service unavailable".to_string()),
                }
            }
        }
    };

    // Check SFU.
    let sfu_health = {
        let start = std::time::Instant::now();
        match state.sfu.health_check().await {
            Ok(()) => ComponentHealth {
                status: "ok".to_string(),
                latency_ms: Some(start.elapsed().as_millis() as u64),
                error: None,
            },
            Err(e) => {
                tracing::error!(component = "sfu", error = %e, "Health check failed");
                ComponentHealth {
                    status: "error".to_string(),
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    error: Some("service unavailable".to_string()),
                }
            }
        }
    };

    // Check Redis (if configured).
    let redis_health = if let Some(ref redis) = state.redis {
        let start = std::time::Instant::now();
        match redis.ping().await {
            Ok(()) => Some(ComponentHealth {
                status: "ok".to_string(),
                latency_ms: Some(start.elapsed().as_millis() as u64),
                error: None,
            }),
            Err(e) => {
                tracing::error!(component = "redis", error = %e, "Health check failed");
                Some(ComponentHealth {
                    status: "error".to_string(),
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    error: Some("service unavailable".to_string()),
                })
            }
        }
    } else {
        None
    };

    let redis_ok = redis_health
        .as_ref()
        .map(|h| h.status == "ok")
        .unwrap_or(true); // Not configured = not degraded.

    let overall = if db_health.status == "ok"
        && hs_health.status == "ok"
        && sfu_health.status == "ok"
        && redis_ok
    {
        "ok"
    } else {
        "degraded"
    };

    Json(HealthResponse {
        status: overall.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: build_commit(),
        checks: HealthChecks {
            database: db_health,
            homeserver: hs_health,
            sfu: sfu_health,
            redis: redis_health,
        },
    })
}

/// GET /stats -- Server statistics.
///
/// Returns the number of active streams and total active participants,
/// derived from the Prometheus metrics (real-time gauges).
async fn stats(
    _admin: AdminAuth, // safe for all roles
    State(state): State<SharedState>,
) -> Result<Json<StatsResponse>, ApiError> {
    // Query active streams from DB to get accurate counts after restart
    let active_streams = state.db.list_all_active_streams(1000).await?;
    let active_participants: i64 = active_streams
        .iter()
        .map(|s| s.participant_count as i64)
        .sum();
    Ok(Json(StatsResponse {
        active_streams: active_streams.len(),
        active_participants: active_participants as usize,
        uptime_seconds: state.started_at.elapsed().as_secs(),
    }))
}

/// GET /streams -- All active streams (admin view). Not for the demo role: it lists hosts and titles.
async fn list_streams(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let streams = state.db.list_all_active_streams(100).await?;
    let items: Vec<_> = streams.iter().map(admin_stream_json).collect();
    Ok(Json(json!({ "streams": items })))
}

/// One stream as the admin API shows it: the item shape of `GET /streams` and the body of
/// `GET /streams/:id`.
fn admin_stream_json(s: &mm_db::models::Stream) -> Value {
    json!({
        "stream_id": s.id,
        "room_id": s.room_id.to_string(),
        "host": s.host_user_id,
        "media_type": s.media_type,
        "title": s.title,
        "status": s.status,
        "participant_count": s.participant_count,
        "started_at": s.started_at.to_rfc3339(),
        "ended_at": s.ended_at.map(|d| d.to_rfc3339()),
    })
}

/// GET /streams/:id -- One stream, active or ended (admin view): what the dashboard's stream
/// page loads. Not for the demo role, like the list. Until this existed the path answered
/// only DELETE, so that page got a 405.
async fn get_stream(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let stream = state
        .db
        .get_stream(&StreamId(id))
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;
    Ok(Json(admin_stream_json(&stream)))
}

/// DELETE /streams/:id -- Force-stop a stream (admin privilege, no host check).
///
/// Runs the shared end path with the recordings withheld
/// ([`crate::stream_lifecycle::RecordingRelease::Withhold`]): the stream's open recordings
/// are closed on the switch and finalised but hidden, never announced, and so are the parts
/// of the broadcast that were closed before; the switch source
/// and the SFU room are removed. Answers `{"ok": true, "withheld_recordings": [ids]}` —
/// publish one with the moderation `unhide_recording` action. Ending an already-ended
/// stream repeats only the media cleanup.
async fn force_stop_stream(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    crate::stream_lifecycle::run_to_its_end(force_stop(admin, state, id)).await
}

async fn force_stop(
    admin: AdminAuth,
    state: SharedState,
    id: String,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    let cfg = state.config();
    let outcome = crate::stream_lifecycle::end_and_finalise_stream(
        &crate::stream_lifecycle::EndContext::from_state(&state, &cfg),
        &stream,
        crate::stream_lifecycle::RecordingRelease::Withhold,
    )
    .await?;

    let withheld = json!({ "withheld_recordings": outcome.withheld_recordings });
    crate::moderation::write_down(
        &state, &admin, "force_stop_stream", "stream", &stream.id, withheld,
    )
    .await?;
    Ok(Json(json!({ "ok": true, "withheld_recordings": outcome.withheld_recordings })))
}

// ---------------------------------------------------------------------------
// Recording admin endpoints
// ---------------------------------------------------------------------------

/// Query parameters for the admin recording list endpoint.
#[derive(Debug, Deserialize)]
struct AdminRecordingListParams {
    /// Optional status filter (`ready`, `processing`, `recording`, `failed`, `deleted`).
    status: Option<String>,
    /// Maximum number of items to return (default 100, max 500).
    limit: Option<i64>,
}

#[derive(Debug, Serialize)]
struct AdminRecordingListResponse {
    recordings: Vec<AdminRecording>,
}

/// A recording as the Operator Console shows it.
#[derive(Debug, Serialize)]
struct AdminRecording {
    #[serde(flatten)]
    recording: RecordingResponse,
    /// The stream was end-to-end encrypted, so its files show nothing without the viewers' key.
    encrypted: bool,
    /// `none`, `processing`, `ready` or `failed`.
    caption_status: &'static str,
    /// Why the captions failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    caption_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct CleanupResponse {
    deleted: usize,
    retention_days: u32,
}

const ADMIN_DEFAULT_LIMIT: i64 = 100;
const ADMIN_MAX_LIMIT: i64 = 500;

/// GET /_mm/admin/v1/recordings -- List all recordings (admin).
async fn admin_list_recordings(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Query(params): Query<AdminRecordingListParams>,
) -> Result<Json<AdminRecordingListResponse>, ApiError> {
    admin.require_admin()?;
    let limit = params
        .limit
        .unwrap_or(ADMIN_DEFAULT_LIMIT)
        .clamp(1, ADMIN_MAX_LIMIT) as u32;

    let status_filter = params.status.as_deref().filter(|s| !s.is_empty());

    let rows = state.db.list_all_recordings(limit, status_filter).await?;
    let links = RecordingLinks::from_config(&state.config());
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let tracks = state.db.get_ready_caption_tracks(&ids).await?;
    let (mut jobs, encrypted) = tokio::try_join!(
        crate::caption_tracker::source_jobs(&state.db_pool, &ids),
        encrypted_recordings(&state.db_pool, &ids),
    )
    .map_err(|e| MMError::Database(e.to_string()))?;
    let recordings = rows
        .into_iter()
        .map(|r| {
            let (caption_status, caption_error) = match jobs.remove(&r.id) {
                None => ("none", None),
                Some(job) => match job.status.as_str() {
                    "ready" => ("ready", None),
                    "failed" => ("failed", job.error),
                    _ => ("processing", None),
                },
            };
            AdminRecording {
                encrypted: encrypted.contains(&r.id),
                caption_status,
                caption_error,
                recording: RecordingResponse::from_recording(r.clone(), &links)
                    .with_captions(&r, &links, &tracks),
            }
        })
        .collect();

    Ok(Json(AdminRecordingListResponse { recordings }))
}

/// Which of these recordings are of end-to-end encrypted streams.
async fn encrypted_recordings(
    pool: &sqlx::PgPool,
    recording_ids: &[String],
) -> Result<HashSet<String>, sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT r.id FROM mm_recordings r JOIN mm_streams s ON s.id = r.stream_id
          WHERE r.id = ANY($1) AND s.e2ee_enabled",
    )
    .bind(recording_ids)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}

/// DELETE /_mm/admin/v1/recordings/:id -- Force-delete a recording (admin). 409 while it is
/// still being made.
async fn admin_delete_recording(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    crate::stream_lifecycle::run_to_its_end(delete_recording(admin, state, id)).await
}

async fn delete_recording(
    admin: AdminAuth,
    state: SharedState,
    id: String,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let recording = state
        .db
        .get_recording(&id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "recording not found"))?;

    if recording.status == RecordingStatus::Deleted.as_str() {
        return Err(MMError::api(ErrorCode::NotFound, "recording not found").into());
    }

    crate::recording_files::delete_recording(&state, &recording, Deletion::Finished).await?;
    crate::moderation::write_down(
        &state, &admin, "delete_recording", "recording", &recording.id, json!({}),
    )
    .await?;

    Ok(Json(json!({ "ok": true })))
}

/// POST /_mm/admin/v1/recordings/cleanup -- Trigger retention cleanup.
///
/// Deletes all recordings older than `recording.retention_days`, except those that are still
/// being made, and answers how many. Their files are deleted afterwards. When
/// `retention_days = 0`, retention is disabled and the endpoint returns
/// `deleted: 0` without touching any rows.
async fn admin_cleanup_recordings(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<CleanupResponse>, ApiError> {
    admin.require_admin()?;
    let retention_days = state.config().recording.retention_days;
    if retention_days == 0 {
        return Ok(Json(CleanupResponse {
            deleted: 0,
            retention_days: 0,
        }));
    }

    let cutoff = chrono::Utc::now() - chrono::Duration::days(retention_days as i64);
    let deleted = crate::recording_files::delete_older_than(&state, cutoff).await?;

    if let Some(switch) = state.origin_switch() {
        let pool = state.db_pool.clone();
        tokio::spawn(async move { crate::recording_files::delete_pending(&pool, &switch).await });
    }

    Ok(Json(CleanupResponse {
        deleted,
        retention_days,
    }))
}

// ---------------------------------------------------------------------------
// Payment Admin
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DonationListQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
}

async fn admin_list_donations(
    auth: AdminAuth,
    State(state): State<SharedState>,
    Query(q): Query<DonationListQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let limit = q.limit.unwrap_or(50).min(200);
    let rows = if let Some(ref status) = q.status {
        sqlx::query_as::<_, mm_db::models::Donation>(
            "SELECT * FROM mm_donations WHERE status = $1 ORDER BY created_at DESC LIMIT $2",
        )
        .bind(status)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    } else {
        sqlx::query_as::<_, mm_db::models::Donation>(
            "SELECT * FROM mm_donations ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    };

    let donations: Vec<Value> = rows
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "stream_id": d.stream_id,
                "donor_user_id": d.donor_user_id,
                "creator_user_id": d.recipient_user_id,
                "amount_cents": d.amount_cents,
                "currency": d.currency,
                "message": d.message,
                "tier": d.tier,
                "status": d.status,
                "provider": if crate::tip_rail::is_lightning(d) { "lightning" } else { "stripe" },
                "is_mock": d.is_mock,
                "created_at": d.created_at.to_rfc3339(),
            })
        })
        .collect();

    Ok(Json(
        json!({ "donations": donations, "count": donations.len() }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdateStatusBody {
    pub status: String,
}

async fn admin_update_donation_status(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateStatusBody>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let valid = ["pending", "succeeded", "failed", "refunded"];
    if !valid.contains(&body.status.as_str()) {
        return Err(MMError::api(
            ErrorCode::InvalidAmount,
            format!("Invalid status. Must be one of: {}", valid.join(", ")),
        )
        .into());
    }

    sqlx::query("UPDATE mm_donations SET status = $1 WHERE id = $2::uuid")
        .bind(&body.status)
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(
        json!({ "ok": true, "donation_id": id, "new_status": body.status }),
    ))
}

// ---------------------------------------------------------------------------
// GET /_mm/admin/v1/lightning-stats — operator dashboard summary card
// ---------------------------------------------------------------------------
//
// Returns aggregate counts + USD totals for Lightning donations created on
// this operator. Note we count *invoices created*, not payments confirmed —
// the LNURL-pay path settles wallet-to-wallet with no operator-side webhook,
// so settlement confirmation is the donor's wallet's job. The same caveat
// is surfaced in the dashboard UI.

async fn admin_lightning_stats(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    // Payments sandbox rows (`is_mock`) move no money and are left out.
    // Pull all relevant rows once, aggregate in-memory. The donations table
    // is small relative to other monetization data; if it ever bloats we'll
    // push these into proper SQL aggregates.
    let rows: Vec<mm_db::models::Donation> = sqlx::query_as::<_, mm_db::models::Donation>(
        "SELECT * FROM mm_donations WHERE NOT is_mock ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let now = chrono::Utc::now();
    let day_ago = now - chrono::Duration::days(1);
    let week_ago = now - chrono::Duration::days(7);
    let month_ago = now - chrono::Duration::days(30);

    let mut total_count = 0i64;
    let mut total_amount_cents = 0i64;
    let mut day_count = 0i64;
    let mut day_amount_cents = 0i64;
    let mut week_count = 0i64;
    let mut week_amount_cents = 0i64;
    let mut month_count = 0i64;
    let mut month_amount_cents = 0i64;
    let mut confirmed_count = 0i64;
    let mut confirmed_amount_cents = 0i64;
    let mut confirmed_day_count = 0i64;
    let mut confirmed_week_count = 0i64;
    let mut stripe_count = 0i64;
    let mut stripe_amount_cents = 0i64;
    let mut top_creators: std::collections::HashMap<String, (i64, i64)> =
        std::collections::HashMap::new();

    for d in &rows {
        if crate::tip_rail::is_lightning(d) {
            total_count += 1;
            total_amount_cents += d.amount_cents;
            if d.created_at >= day_ago {
                day_count += 1;
                day_amount_cents += d.amount_cents;
            }
            if d.created_at >= week_ago {
                week_count += 1;
                week_amount_cents += d.amount_cents;
            }
            if d.created_at >= month_ago {
                month_count += 1;
                month_amount_cents += d.amount_cents;
            }
            // Preimage proof confirmed → DonationStatus::Succeeded.
            if d.status == "succeeded" {
                confirmed_count += 1;
                confirmed_amount_cents += d.amount_cents;
                if d.created_at >= day_ago {
                    confirmed_day_count += 1;
                }
                if d.created_at >= week_ago {
                    confirmed_week_count += 1;
                }
            }
            let entry = top_creators
                .entry(d.recipient_user_id.clone())
                .or_insert((0, 0));
            entry.0 += 1;
            entry.1 += d.amount_cents;
        } else {
            stripe_count += 1;
            stripe_amount_cents += d.amount_cents;
        }
    }

    // Count creators that have a `lightning_address` published.
    let creators_with_ln_address: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_creator_profiles WHERE lightning_address IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    // Top 5 Lightning recipients by amount.
    let mut top: Vec<(String, i64, i64)> = top_creators
        .into_iter()
        .map(|(k, (c, a))| (k, c, a))
        .collect();
    top.sort_by(|a, b| b.2.cmp(&a.2));
    let top_lightning_creators: Vec<Value> = top
        .into_iter()
        .take(5)
        .map(|(user_id, count, amount_cents)| {
            json!({
                "user_id": user_id,
                "donation_count": count,
                "amount_cents": amount_cents,
            })
        })
        .collect();

    let confirmation_rate_pct = if total_count > 0 {
        ((confirmed_count as f64) / (total_count as f64) * 100.0).round() as i64
    } else {
        0
    };

    Ok(Json(json!({
        "lightning": {
            "total_count": total_count,
            "total_amount_cents": total_amount_cents,
            "last_24h": { "count": day_count, "amount_cents": day_amount_cents },
            "last_7d":  { "count": week_count, "amount_cents": week_amount_cents },
            "last_30d": { "count": month_count, "amount_cents": month_amount_cents },
            "top_creators": top_lightning_creators,
            "creators_with_lightning_address": creators_with_ln_address,
            // Confirmed = donor pasted the BOLT11 preimage and the server's
            // SHA-256 verification matched the stored payment_hash. Until the
            // donor submits the proof, we only know an invoice was generated.
            "confirmed": {
                "total_count": confirmed_count,
                "total_amount_cents": confirmed_amount_cents,
                "last_24h_count": confirmed_day_count,
                "last_7d_count": confirmed_week_count,
                "rate_pct": confirmation_rate_pct,
            },
            "settlement_visibility": "invoices_with_optional_preimage_proof",
        },
        "stripe": {
            "total_count": stripe_count,
            "total_amount_cents": stripe_amount_cents,
        },
        "computed_at": now.to_rfc3339(),
    })))
}

#[derive(Debug, Deserialize)]
pub struct SubscriptionListQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
}

async fn admin_list_reconcile_runs(
    auth: AdminAuth,
    State(state): State<SharedState>,
    Query(q): Query<SubscriptionListQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    crate::subs_reconcile::latest_runs(&state, q.limit.unwrap_or(14)).await.map(Json)
}

async fn admin_run_reconcile(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let run = crate::subs_reconcile::run_once(&state).await?;
    Ok(Json(json!({ "run_id": run })))
}

async fn admin_list_subscriptions(
    auth: AdminAuth,
    State(state): State<SharedState>,
    Query(q): Query<SubscriptionListQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let status_filter = q.status.as_deref().filter(|s| *s != "all");

    let sql = "SELECT s.id, s.subscriber_user_id, s.creator_user_id, s.status, \
               s.current_period_end, s.created_at, s.is_mock, \
               t.name AS tier_name, t.tier_level, t.price_cents, t.currency \
               FROM mm_subscriptions s \
               JOIN mm_subscription_tiers t ON s.tier_id = t.id";

    let rows = if let Some(status) = status_filter {
        let q_sql = format!("{sql} WHERE s.status = $1 ORDER BY s.created_at DESC LIMIT $2");
        sqlx::query(&q_sql)
            .bind(status)
            .bind(limit)
            .fetch_all(pool)
            .await
    } else {
        let q_sql = format!("{sql} ORDER BY s.created_at DESC LIMIT $1");
        sqlx::query(&q_sql).bind(limit).fetch_all(pool).await
    }
    .map_err(|e| MMError::Database(e.to_string()))?;

    use sqlx::Row;
    let subscriptions: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "subscriber_user_id": r.try_get::<String, _>("subscriber_user_id").unwrap_or_default(),
                "creator_user_id": r.try_get::<String, _>("creator_user_id").unwrap_or_default(),
                "tier_name": r.try_get::<String, _>("tier_name").unwrap_or_default(),
                "tier_level": r.try_get::<i32, _>("tier_level").unwrap_or(0),
                "status": r.try_get::<String, _>("status").unwrap_or_default(),
                "price_cents": r.try_get::<i64, _>("price_cents").unwrap_or(0),
                "currency": r.try_get::<String, _>("currency").unwrap_or_else(|_| "usd".to_owned()),
                "is_mock": r.try_get::<bool, _>("is_mock").unwrap_or(false),
                "current_period_end": r.try_get::<chrono::DateTime<chrono::Utc>, _>("current_period_end")
                    .map(|d| d.to_rfc3339()).unwrap_or_default(),
                "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")
                    .map(|d| d.to_rfc3339()).unwrap_or_default(),
            })
        })
        .collect();

    Ok(Json(
        json!({ "subscriptions": subscriptions, "count": subscriptions.len() }),
    ))
}

async fn admin_list_content_gates(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    // Left-join the creator's tier at min_tier_level so we can return tier_name.
    let rows = sqlx::query(
        "SELECT g.id, g.content_type, g.content_id, g.creator_user_id, \
         g.min_tier_level, g.preview_seconds, g.created_at, \
         COALESCE(t.name, '') AS tier_name \
         FROM mm_content_gates g \
         LEFT JOIN mm_subscription_tiers t \
           ON t.creator_user_id = g.creator_user_id AND t.tier_level = g.min_tier_level \
         ORDER BY g.created_at DESC LIMIT 500",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    use sqlx::Row;
    let content_gates: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "content_type": r.try_get::<String, _>("content_type").unwrap_or_default(),
                "content_id": r.try_get::<String, _>("content_id").unwrap_or_default(),
                "creator_user_id": r.try_get::<String, _>("creator_user_id").unwrap_or_default(),
                "required_tier_name": r.try_get::<String, _>("tier_name").unwrap_or_default(),
                "required_tier_level": r.try_get::<i32, _>("min_tier_level").unwrap_or(0),
                "preview_seconds": r.try_get::<i32, _>("preview_seconds").unwrap_or(0),
                "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")
                    .map(|d| d.to_rfc3339()).unwrap_or_default(),
            })
        })
        .collect();

    Ok(Json(
        json!({ "content_gates": content_gates, "count": content_gates.len() }),
    ))
}

async fn admin_remove_content_gate(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    // A recording opens with its host's gate, as in `delete_gate`. A row written by anyone else
    // never set the recording's tier, so removing it leaves that tier alone.
    let content_id: Option<String> = sqlx::query_scalar(
        "WITH gate AS (
             DELETE FROM mm_content_gates WHERE id = $1::uuid
             RETURNING content_type, content_id, creator_user_id
         ), recordings AS (
             UPDATE mm_recordings r SET min_tier_level = NULL
               FROM gate
              WHERE gate.content_type = 'recording' AND r.id = gate.content_id
                AND r.host_user_id = gate.creator_user_id
         )
         SELECT content_id FROM gate",
    )
    .bind(&id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let Some(content_id) = content_id else {
        return Err(MMError::api(ErrorCode::NotFound, "content gate not found").into());
    };
    crate::catalogue::on_gate_changed(&state, &content_id).await;
    Ok(Json(json!({ "ok": true, "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct OnboardingBody {
    pub onboarding_complete: bool,
}

async fn admin_set_onboarding(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
    Json(body): Json<OnboardingBody>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    sqlx::query("UPDATE mm_creator_profiles SET onboarding_complete = $1, updated_at = now() WHERE user_id = $2")
        .bind(body.onboarding_complete)
        .bind(&user_id)
        .execute(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(
        json!({ "ok": true, "user_id": user_id, "onboarding_complete": body.onboarding_complete }),
    ))
}

/// GET /admin/v1/creators -- List all creator profiles with onboarding status.
async fn admin_list_creators(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let pool = state
        .payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::MonetizationDisabled, "Monetization not enabled"))?;

    let rows = sqlx::query_as::<_, mm_db::models::CreatorProfile>(
        "SELECT id, user_id, display_name, stripe_account_id, onboarding_complete,
                platform_fee_pct::float8, lightning_address, created_at, updated_at
         FROM mm_creator_profiles
         ORDER BY created_at DESC
         LIMIT 200",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let modes: std::collections::HashMap<String, Option<String>> =
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT user_id, stripe_connect_mode FROM mm_creator_profiles",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .into_iter()
        .collect();

    let creators: Vec<Value> = rows
        .iter()
        .map(|c| {
            // A connected account with no stored mode predates direct charges.
            let stripe_connect_mode = match (&c.stripe_account_id, modes.get(&c.user_id)) {
                (None, _) => None,
                (Some(_), Some(Some(m))) => Some(m.clone()),
                (Some(_), _) => Some("destination".to_string()),
            };
            json!({
                "id": c.id,
                "user_id": c.user_id,
                "display_name": c.display_name,
                "stripe_account_id": c.stripe_account_id,
                "stripe_connect_mode": stripe_connect_mode,
                "onboarding_complete": c.onboarding_complete,
                "platform_fee_pct": c.platform_fee_pct,
                "created_at": c.created_at.to_rfc3339(),
                "updated_at": c.updated_at.to_rfc3339(),
            })
        })
        .collect();

    Ok(Json(
        json!({ "creators": creators, "count": creators.len() }),
    ))
}

// ===========================================================================
// Phase 9: Operator Console platform endpoints
// ===========================================================================
//
// These are read-only aggregation endpoints that the mm-operator-console
// demo calls to render the admin views. Everything here is either computed
// from existing state (config, metrics) or pulled from the PG pool.

/// GET /platform/metrics-summary — top-line counters for the console header.
async fn platform_metrics_summary(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let cfg = state.config();
    let uptime_secs = state.started_at.elapsed().as_secs();

    // Stream + participant counts via direct SQL on the PG pool. If
    // monetization is off there's no PG pool, so report zeros.
    let (active_streams, active_participants, donations_total_cents, subscriptions_active) =
        if let Some(pool) = state.payments_pool() {
            let streams: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::BIGINT FROM mm_streams WHERE status = 'active'",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            let participants: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::BIGINT FROM mm_participants WHERE left_at IS NULL",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            let donations: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount_cents), 0)::BIGINT FROM mm_donations WHERE status = 'succeeded' AND NOT is_mock",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            let subs: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::BIGINT FROM mm_subscriptions WHERE status = 'active'",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            (streams, participants, donations, subs)
        } else {
            (0i64, 0i64, 0i64, 0i64)
        };

    Ok(Json(json!({
        "uptime_seconds": uptime_secs,
        "active_streams": active_streams,
        "active_participants": active_participants,
        "donations_total_cents": donations_total_cents,
        "subscriptions_active": subscriptions_active,
        "monetization_enabled": cfg.monetization.enabled,
        "subscriptions_enabled": cfg.monetization.subscriptions_enabled,
        "donations_enabled": cfg.monetization.donations_enabled,
    })))
}

/// GET /platform/revenue — revenue rollups for the last 30 days.
async fn platform_revenue(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let Some(pool) = state.payments_pool() else {
        return Ok(Json(json!({
            "enabled": false,
            "reason": "monetization disabled",
            "by_day": [],
            "totals": { "gross_cents": 0, "fee_cents": 0, "net_cents": 0 },
        })));
    };

    let platform_fee_pct = state.config().monetization.platform_fee_pct;

    // Gross donations by day for the last 30 days.
    #[derive(sqlx::FromRow)]
    struct DayRow {
        day: chrono::DateTime<chrono::Utc>,
        gross_cents: i64,
        donation_count: i64,
    }
    let rows: Vec<DayRow> = sqlx::query_as::<_, DayRow>(
        "SELECT date_trunc('day', created_at)::timestamptz AS day,
                COALESCE(SUM(amount_cents), 0)::BIGINT AS gross_cents,
                COUNT(*)::BIGINT AS donation_count
         FROM mm_donations
         WHERE status = 'succeeded'
           AND NOT is_mock
           AND created_at > now() - INTERVAL '30 days'
         GROUP BY day
         ORDER BY day DESC",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let by_day: Vec<Value> = rows
        .iter()
        .map(|r| {
            let fee = ((r.gross_cents as f64) * platform_fee_pct) as i64;
            json!({
                "day": r.day.to_rfc3339(),
                "gross_cents": r.gross_cents,
                "fee_cents": fee,
                "net_cents": r.gross_cents - fee,
                "donation_count": r.donation_count,
            })
        })
        .collect();

    let total_gross: i64 = rows.iter().map(|r| r.gross_cents).sum();
    let total_fee = ((total_gross as f64) * platform_fee_pct) as i64;

    Ok(Json(json!({
        "enabled": true,
        "window_days": 30,
        "platform_fee_pct": platform_fee_pct,
        "by_day": by_day,
        "totals": {
            "gross_cents": total_gross,
            "fee_cents": total_fee,
            "net_cents": total_gross - total_fee,
        },
    })))
}

/// GET /platform/federation — federation health + remote server summary.
async fn platform_federation(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let cfg = state.config();
    let local_server = cfg.matrix.server_name.clone();
    let allow_list = cfg.federation.allow_list.clone();
    let deny_list = cfg.federation.deny_list.clone();

    // Count federated joins from the metrics registry.
    let federated_joins = state.metrics.federated_joins_total.get();

    // Remote server breakdown (best-effort from mm_participants). A share-link guest has no
    // server.
    let remote_servers: Vec<Value> = if let Some(pool) = state.payments_pool() {
        #[derive(sqlx::FromRow)]
        struct ServerRow {
            server: String,
            viewers: i64,
        }
        let rows: Vec<ServerRow> = sqlx::query_as::<_, ServerRow>(
            "SELECT split_part(user_id, ':', 2) AS server,
                    COUNT(*)::BIGINT AS viewers
             FROM mm_participants
             WHERE left_at IS NULL
               AND user_id LIKE '@%'
               AND split_part(user_id, ':', 2) != $1
             GROUP BY server
             ORDER BY viewers DESC
             LIMIT 50",
        )
        .bind(&local_server)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        rows.iter()
            .map(|r| json!({ "server": r.server, "active_viewers": r.viewers }))
            .collect()
    } else {
        Vec::new()
    };

    Ok(Json(json!({
        "local_server": local_server,
        "allow_list": allow_list,
        "deny_list": deny_list,
        "federated_joins_total": federated_joins,
        "remote_servers": remote_servers,
    })))
}

/// GET /platform/config-full — redacted full runtime config snapshot.
async fn platform_config_full(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    if matches!(admin.role, AdminRole::Demo) {
        return Ok(Json(json!({ "demo": true })));
    }
    // The serde skip_serializing attributes on MonetizationConfig already
    // redact secrets. Everything else is public.
    let cfg = serde_json::to_value(&*state.config())
        .map_err(|e| MMError::Internal(format!("config serialize: {e}")))?;
    Ok(Json(cfg))
}

/// GET /platform/deployment — deployment metadata (image, uptime, containers).
async fn platform_deployment(
    auth: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    auth.require_admin()?;
    let cfg = state.config();
    let uptime_secs = state.started_at.elapsed().as_secs();
    Ok(Json(json!({
        "service": "mm-core",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_seconds": uptime_secs,
        "started_at": chrono::Utc::now()
            .checked_sub_signed(chrono::Duration::seconds(uptime_secs as i64))
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default(),
        "monetization": {
            "enabled": cfg.monetization.enabled,
            "donations_enabled": cfg.monetization.donations_enabled,
            "subscriptions_enabled": cfg.monetization.subscriptions_enabled,
            "stripe_api_base": cfg.monetization.stripe_api_base.clone(),
        },
        "features": {
            "redis": !cfg.monetization.redis_url.is_empty(),
            "federation_allow_list_len": cfg.federation.allow_list.len(),
            "federation_deny_list_len": cfg.federation.deny_list.len(),
        },
    })))
}

// ===========================================================================
// Synapse Admin API Proxy
// ===========================================================================
//
// Forwards requests to Synapse's /_synapse/admin/ API using the server-side
// `MM_SYNAPSE_ADMIN_TOKEN`. The browser never sees Synapse credentials.
// All routes are behind AdminAuth — same mm-core admin token as everything else.

fn synapse_client(state: &crate::state::SharedState) -> Result<(reqwest::Client, String, String), ApiError> {
    let cfg = state.config();
    let token = &cfg.matrix.synapse_admin_token;
    if token.is_empty() {
        return Err(MMError::api(
            ErrorCode::Internal,
            "MM_SYNAPSE_ADMIN_TOKEN not configured",
        ).into());
    }
    let base = cfg.matrix.homeserver_url.clone();
    let client = mm_core::http::shared().clone();
    Ok((client, base, token.clone()))
}

/// GET /synapse/users — list Synapse users (proxy to /_synapse/admin/v2/users)
async fn synapse_list_users(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let (client, base, token) = synapse_client(&state)?;
    let limit = params.get("limit").and_then(|v| v.parse::<u32>().ok()).unwrap_or(200);
    let url = format!("{base}/_synapse/admin/v2/users?limit={limit}");

    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send().await
        .map_err(|e| MMError::Internal(format!("Synapse request failed: {e}")))?;

    let status = resp.status();
    let body: Value = resp.json().await
        .map_err(|e| MMError::Internal(format!("Synapse response parse failed: {e}")))?;

    if !status.is_success() {
        return Err(MMError::Internal(format!(
            "Synapse returned {}: {}",
            status,
            body.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
        )).into());
    }

    Ok(Json(body))
}

/// PUT /synapse/users/{user_id} — create or update user
#[derive(Debug, Deserialize)]
struct SynapseUserBody {
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    displayname: Option<String>,
    #[serde(default)]
    admin: Option<bool>,
}

async fn synapse_upsert_user(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
    Json(body): Json<SynapseUserBody>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let (client, base, token) = synapse_client(&state)?;
    let encoded = urlencoding::encode(&user_id);
    let url = format!("{base}/_synapse/admin/v2/users/{encoded}");

    let mut payload = serde_json::Map::new();
    if let Some(pw) = &body.password {
        payload.insert("password".into(), json!(pw));
    }
    if let Some(dn) = &body.displayname {
        payload.insert("displayname".into(), json!(dn));
    }
    if let Some(admin) = body.admin {
        payload.insert("admin".into(), json!(admin));
    }

    let resp = client.put(&url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&payload)
        .send().await
        .map_err(|e| MMError::Internal(format!("Synapse request failed: {e}")))?;

    let status = resp.status();
    let result: Value = resp.json().await
        .map_err(|e| MMError::Internal(format!("Synapse response parse failed: {e}")))?;

    if !status.is_success() {
        return Err(MMError::Internal(format!(
            "Synapse returned {}: {}",
            status,
            result.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
        )).into());
    }

    Ok(Json(result))
}

/// POST /synapse/deactivate/{user_id} — deactivate user
async fn synapse_deactivate_user(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    crate::stream_lifecycle::run_to_its_end(deactivate_user(admin, state, user_id)).await
}

async fn deactivate_user(
    admin: AdminAuth,
    state: SharedState,
    user_id: String,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let (client, base, token) = synapse_client(&state)?;
    let encoded = urlencoding::encode(&user_id);
    let url = format!("{base}/_synapse/admin/v1/deactivate/{encoded}");

    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({"erase": true}))
        .send().await
        .map_err(|e| MMError::Internal(format!("Synapse request failed: {e}")))?;

    let status = resp.status();
    let result: Value = resp.json().await.unwrap_or(json!({"ok": true}));

    if !status.is_success() {
        return Err(MMError::Internal(format!(
            "Synapse deactivation failed {}: {}",
            status,
            result.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
        )).into());
    }

    // As the moderation deactivate action does: flag the erased account like a
    // suspension, so every suspension gate (catalogue eligibility, search) keeps it
    // out for good, then take its rows out of the catalogue.
    let op = crate::moderation::operator_id(&admin, &state);
    mm_db::moderation_db::set_user_suspended(
        &state.db_pool,
        &user_id,
        true,
        &op,
        "deactivated",
    )
    .await
    .map_err(|e| MMError::Internal(format!("set_user_suspended: {e}")))?;
    let mut unfinished = Vec::new();
    let mut metadata = crate::moderation::end_broadcasts(&state, &user_id, &mut unfinished).await;
    metadata["erase"] = json!(true);
    metadata["unfinished"] = json!(unfinished);
    crate::moderation::write_down(&state, &admin, "deactivate_user", "user", &user_id, metadata)
    .await?;
    crate::catalogue::on_moderation(&state, "deactivate_user", &user_id).await;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Advertising admin endpoints (Phase 9)
// ---------------------------------------------------------------------------

/// GET /admin/v1/ads -- List ALL ads (platform + creator) for admin view.
async fn admin_list_ads(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let engine = state.ad_engine.as_ref()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "advertising disabled"))?;

    let ads = engine.creative_service().list_all(500).await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let ids: Vec<String> = ads.iter().map(|a| a.id.clone()).collect();
    let media = conversion_db::summaries(engine.creative_service().pool(), &ids).await
        .map_err(|e| MMError::Database(e.to_string()))?;
    // Same source as the `mm_ad_worker_heartbeat_age_seconds` gauge: -1 = no worker has ever
    // reported. The dashboard says "no worker" from this, so a queued conversion is not left to
    // wait in silence.
    let heartbeat_age_secs = conversion_db::worker_heartbeat_age_secs(engine.creative_service().pool()).await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let base = crate::ads_media::public_ads_base(&state.config());

    let list: Vec<serde_json::Value> = ads.iter().map(|a| serde_json::json!({
        "id": a.id,
        "title": a.title,
        "owner_type": a.owner_type,
        "owner_id": a.owner_id,
        "placement": a.placement,
        "duration_secs": a.duration_secs,
        "status": a.status,
        "cdn_url": a.cdn_url,
        "click_through_url": a.click_through_url,
        "mime_type": a.mime_type,
        "file_size_bytes": a.file_size_bytes,
        "categories": a.categories,
        "created_at": a.created_at.to_rfc3339(),
        "updated_at": a.updated_at.to_rfc3339(),
        "preview_url": media.get(&a.id).and_then(|m| m.vp8.as_ref()).map(|r| format!("{base}/{}", r.rel_path)),
        "media": media.get(&a.id),
    })).collect();

    Ok(Json(serde_json::json!({ "ads": list, "worker": { "heartbeat_age_secs": heartbeat_age_secs } })))
}

/// POST /admin/v1/ads -- Create a platform ad as a draft. Media arrives through
/// POST /ads/{id}/upload and conversion (internal spec 2026-10-11 §5.13, D8).
async fn admin_upload_ad(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Json(req): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let engine = state.ad_engine.as_ref()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "advertising disabled"))?;
    if req.get("cdn_url").is_some_and(|v| !v.is_null()) {
        return Err(MMError::api(ErrorCode::InvalidRequest,
            "cdn_url is no longer accepted: create the ad, then upload a file").into());
    }
    let placement = req["placement"].as_str().unwrap_or("pre_roll");
    if AdSlot::from_str(placement).is_none() {
        return Err(bad_placement().into());
    }
    let link = req["click_through_url"].as_str();
    crate::ads::check_click_through(link)?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now();
    let creative = mm_ads::AdCreative {
        id: id.clone(),
        owner_type: "platform".to_string(),
        owner_id: "admin".to_string(),
        title: req["title"].as_str().unwrap_or("Platform Ad").to_string(),
        placement: placement.to_string(),
        // Placeholder until conversion measures the real one (the column CHECKs > 0).
        duration_secs: 15,
        storage_key: format!("ads/{id}"),
        storage_backend: "local".to_string(),
        cdn_url: None,
        mime_type: "video/webm".to_string(),
        file_size_bytes: 0,
        click_through_url: link.filter(|link| !link.is_empty()).map(String::from),
        categories: req.get("categories").cloned().unwrap_or(serde_json::json!([])),
        status: AdStatus::Draft.as_str().to_string(),
        created_at: now,
        updated_at: now,
    };
    engine.creative_service().create(&creative).await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(serde_json::json!({ "id": id, "status": "draft" })))
}

/// DELETE /admin/v1/ads/:id -- Delete platform ad.
async fn admin_delete_ad(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let engine = state.ad_engine.as_ref()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "advertising disabled"))?;

    let retention = state.config().advertising.source_retention_days;
    match conversion_db::delete_creative(engine.creative_service().pool(), &id, retention).await {
        Ok(_) => Ok(Json(serde_json::json!({ "ok": true }))),
        Err(MediaDbError::NotFound) => Err(MMError::api(ErrorCode::NotFound, "ad not found").into()),
        Err(e) => Err(MMError::Database(e.to_string()).into()),
    }
}

/// PUT /admin/v1/ads/:id -- Update an ad creative.
async fn admin_update_ad(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let engine = state.ad_engine.as_ref()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "advertising disabled"))?;

    let pool = engine.creative_service().pool();

    // Everything that can be checked is checked before the first write: a PUT that fails
    // changes nothing.
    for field in ["cdn_url", "duration_secs"] {
        if req.get(field).is_some_and(|v| !v.is_null()) {
            return Err(MMError::api(ErrorCode::InvalidRequest,
                format!("{field} is set by conversion and cannot be edited")).into());
        }
    }
    let placement = match req["placement"].as_str() {
        None => None,
        Some(p) => Some(AdSlot::from_str(p).ok_or_else(bad_placement)?),
    };
    // Absent keeps the link, an empty text removes it.
    let link = req["click_through_url"].as_str();
    crate::ads::check_click_through(link)?;
    // Some(true) = pause, Some(false) = resume.
    let pause = match req["status"].as_str() {
        None => None,
        Some("paused") => Some(true),
        Some("ready") => Some(false),
        Some(other) => {
            return Err(MMError::api(ErrorCode::InvalidRequest,
                format!("status '{other}' cannot be set; use 'paused' or 'ready'")).into());
        }
    };
    let prior = engine.creative_service().get_any(&id).await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "ad not found"))?;
    let prior_status = AdStatus::parse(&prior.status).unwrap_or(AdStatus::Draft);
    if prior_status == AdStatus::Deleted {
        return Err(MMError::api(ErrorCode::AdConflict, "This ad was deleted.").into());
    }
    // A placement change must not put a live ad over its new slot's cap (Review Focus 3).
    // Only a change is judged: echoing the stored placement back must not refuse an ad that a
    // later, lower cap already put over.
    if let Some(slot) = placement.filter(|slot| slot.as_str() != prior.placement) {
        let cfg = state.config();
        let limits = Limits {
            placement: slot.as_str().to_string(),
            min_duration_secs: cfg.advertising.min_duration_secs,
            max_duration_secs: cfg.advertising.max_duration_secs,
            pre_roll_max_secs: cfg.advertising.pre_roll_max_secs,
            mid_roll_max_secs: cfg.advertising.mid_roll_max_secs,
        };
        let live_ms = conversion_db::active_duration_ms(pool, &id).await
            .map_err(|e| MMError::Database(e.to_string()))?;
        if let Some(ms) = live_ms.filter(|ms| *ms > limits.cap_secs() as i64 * 1000 + CAP_GRACE_MS as i64) {
            return Err(MMError::api(ErrorCode::InvalidRequest, format!(
                "This ad is {} s; the {} limit is {} s.", (ms + 999) / 1000, limits.slot_label(), limits.cap_secs()
            )).into());
        }
    }
    // Resume is a no-op for an ad that is not paused, so "ready" can only be honoured for a
    // paused or ready one. Refuse the rest here, before anything is written.
    if pause == Some(false) && !matches!(prior_status, AdStatus::Paused | AdStatus::Ready) {
        return Err(MMError::api(ErrorCode::InvalidRequest,
            format!("This ad has no converted media yet (it is {}).", prior_status.as_str())).into());
    }

    // The one status write: it locks the creative row first. Lifting a pause from an ad with no
    // converted media lands in the state its conversion is in (draft, processing or failed), which
    // is a success: the response says where it landed, and the other fields below still apply.
    let status = match pause {
        None => None,
        Some(paused) => match conversion_db::set_paused(pool, &id, paused).await {
            Ok(now) => Some(now),
            Err(MediaDbError::NotFound) => return Err(MMError::api(ErrorCode::NotFound, "ad not found").into()),
            Err(MediaDbError::Deleted) => return Err(MMError::api(ErrorCode::AdConflict, "This ad was deleted.").into()),
            Err(e) => return Err(MMError::Database(e.to_string()).into()),
        },
    };
    let changed = engine.creative_service().update(
        &id,
        req["title"].as_str(),
        placement.map(|slot| slot.as_str()),
        None, // status moves only through the lifecycle above
        link,
        req.get("categories"),
        None, None, None, None, // duration, cdn_url, size and mime come from conversion
    ).await.map_err(|e| MMError::Database(e.to_string()))?;
    if changed == 0 {
        return Err(MMError::api(ErrorCode::NotFound, "ad not found").into());
    }
    Ok(Json(match status {
        Some(now) => serde_json::json!({ "ok": true, "status": now.as_str() }),
        None => serde_json::json!({ "ok": true }),
    }))
}

/// The 400 for a placement that is not a slot (the column's CHECK would answer 500).
fn bad_placement() -> MMError {
    MMError::api(ErrorCode::InvalidRequest, "placement must be one of pre_roll, mid_roll, post_roll, any")
}

/// GET /admin/v1/ads/:id/stats -- Per-ad statistics.
async fn admin_get_ad_stats(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let pool = state.payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "no database"))?;

    // An impression is a billable switch, not a decision (MD1); same counts as the creator's.
    let s = mm_ads::ImpressionService::new(pool.clone()).delivery_stats(Some(&id)).await
        .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(serde_json::json!({
        "ad_id": id,
        "total_impressions": s.impressions,
        "decisions": s.decisions,
        "completions": s.completions,
        "skips": s.skips,
        "clicks": s.clicks,
        "viewables": s.viewables,
        "completion_rate": (s.completion_rate() * 100.0).round() / 100.0,
        "ctr": (s.ctr() * 100.0).round() / 100.0,
        "viewability_rate": (s.viewability_rate() * 100.0).round() / 100.0,
        "avg_watch_secs": s.avg_watch_secs,
    })))
}

/// GET /admin/v1/ads/analytics -- Platform-wide ad analytics.
async fn admin_ad_analytics(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    admin.require_admin()?;
    let pool = state.payments_pool()
        .ok_or_else(|| MMError::api(ErrorCode::FeatureDisabled, "no database"))?;

    // An impression is a billable switch, not a decision (MD1); same counts as per ad.
    let s = mm_ads::ImpressionService::new(pool.clone()).delivery_stats(None).await
        .map_err(|e| MMError::Database(e.to_string()))?;

    let total_ads: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mm_ad_creatives WHERE status != 'deleted'"
    ).fetch_one(pool).await.map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(serde_json::json!({
        "total_ads": total_ads,
        "total_impressions": s.impressions,
        "total_decisions": s.decisions,
        "total_completions": s.completions,
        "total_skips": s.skips,
        "total_clicks": s.clicks,
        "total_viewables": s.viewables,
        "completion_rate": s.completion_rate(),
        "ctr": s.ctr(),
        "viewability_rate": s.viewability_rate(),
        "avg_watch_secs": s.avg_watch_secs,
    })))
}

// ===========================================================================
// Dashboard Auth Endpoints
// ===========================================================================

/// GET /auth-info -- Public endpoint returning homeserver info for login.
///
/// No authentication required. The dashboard uses this to discover the
/// homeserver URL and server name before initiating the OpenID login flow.
async fn auth_info(
    State(state): State<SharedState>,
) -> Json<Value> {
    // Return PUBLIC homeserver URL for browser-side Matrix login.
    // The internal URL (http://synapse:8008) isn't reachable from browsers.
    // Use the public_url (which includes the correct hostname) or derive
    // from server_name with "matrix." prefix (standard convention).
    let cfg = state.config();
    let server_name = &cfg.matrix.server_name;
    let public_hs_url = cfg.server.public_url
        .as_deref()
        .map(|u| u.to_string())
        .unwrap_or_else(|| format!("https://matrix.{server_name}"));
    Json(json!({
        "homeserver_url": public_hs_url,
        "server_name": server_name,
    }))
}

#[derive(Debug, Deserialize)]
struct AdminLoginRequest {
    /// Matrix user ID (@user:server) or just the localpart (user)
    user_id: String,
    password: String,
}

#[derive(Debug, Serialize)]
struct AdminLoginResponse {
    token: String,
    role: String,
    user_id: String,
}

/// What the homeserver's password login gave back.
pub(crate) struct SynapseLogin {
    pub access_token: String,
    pub user_id: String,
}

/// Step 1 of [`admin_login`]: [`password_login`], where every failure is `Forbidden`.
async fn synapse_password_login(
    http: &reqwest::Client,
    hs_url: &str,
    user_id: &str,
    password: &str,
) -> Result<SynapseLogin, MMError> {
    password_login(http, hs_url, user_id, password, None)
        .await
        .map_err(|(_, message)| MMError::api(ErrorCode::Forbidden, message))
}

/// Password login against the homeserver's client API.
///
/// Both routes that use it are public, so every message this returns is one an anonymous caller may
/// read: a transport or decode error is never put in it (those name the internal homeserver
/// URL, e.g. `http://synapse:8008`, or quote the response body) — the detail goes to the
/// log instead. The one text relayed is the homeserver's own `error` field on a refused
/// login, which it words for end users ("Invalid username or password").
///
/// With `visitor`, the address of whoever types the password, the homeserver counts wrong ones for
/// that address and not for this server.
pub(crate) async fn password_login(
    http: &reqwest::Client,
    hs_url: &str,
    user_id: &str,
    password: &str,
    visitor: Option<std::net::IpAddr>,
) -> Result<SynapseLogin, (ErrorCode, String)> {
    let no_answer = |message: &str| (ErrorCode::HomeserverUnreachable, message.to_owned());
    let mut login = http.post(format!("{hs_url}/_matrix/client/v3/login"));
    if let Some(visitor) = visitor {
        login = login.header("X-Forwarded-For", visitor.to_string());
    }
    let login_resp = login
        .json(&serde_json::json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": user_id },
            "password": password,
        }))
        .send()
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "admin login: homeserver unreachable");
            no_answer("homeserver unreachable")
        })?;

    let status = login_resp.status();
    if !status.is_success() {
        let body: serde_json::Value = login_resp.json().await.unwrap_or_default();
        let code = match status.as_u16() {
            429 => ErrorCode::RateLimited,
            500.. => ErrorCode::HomeserverUnreachable,
            _ => ErrorCode::Forbidden,
        };
        return Err((code, body["error"].as_str().unwrap_or("invalid credentials").to_owned()));
    }

    let login_data: serde_json::Value = login_resp.json().await.map_err(|e| {
        tracing::warn!(error = %e, "admin login: unreadable login response from the homeserver");
        no_answer("unreadable response from the homeserver")
    })?;
    let access_token = login_data["access_token"].as_str().ok_or_else(|| {
        tracing::warn!("admin login: the homeserver's login response has no access_token");
        no_answer("no access_token in login response")
    })?;
    let confirmed_user_id = login_data["user_id"].as_str().unwrap_or(user_id);

    Ok(SynapseLogin {
        access_token: access_token.to_string(),
        user_id: confirmed_user_id.to_string(),
    })
}

/// POST /login -- Server-side Matrix login.
///
/// The browser sends username+password to mm-core. mm-core authenticates
/// against Synapse via the INTERNAL Docker network — no Matrix API is
/// exposed to the browser. Flow:
/// 1. Login to Synapse via CS API (internal URL) → get access_token
/// 2. Request OpenID token from Synapse (internal)
/// 3. Validate OpenID token to confirm user_id
/// 4. Check Synapse admin status
/// 5. Logout the Matrix session (cleanup)
/// 6. Issue MM admin JWT with role
async fn admin_login(
    State(state): State<SharedState>,
    Json(req): Json<AdminLoginRequest>,
) -> Result<Json<AdminLoginResponse>, ApiError> {
    let cfg = state.config();
    let hs_url = &cfg.matrix.homeserver_url; // internal: http://synapse:8008
    let http = mm_core::http::shared();

    // Ensure user_id has the full @user:server format
    let user_id = if req.user_id.starts_with('@') {
        req.user_id.clone()
    } else {
        format!("@{}:{}", req.user_id, cfg.matrix.server_name)
    };

    // Step 1: Login to Synapse (server-side, internal network)
    let SynapseLogin {
        access_token,
        user_id: confirmed_user_id,
    } = synapse_password_login(http, hs_url, &user_id, &req.password).await?;

    // Step 2: Check if user is a Synapse admin
    let is_admin = check_synapse_admin(&state, &confirmed_user_id).await.unwrap_or(false);
    let role = if is_admin { "admin" } else { "demo" };

    // Step 3: Logout the Matrix session (cleanup — we only needed it for auth)
    let _ = http
        .post(format!("{hs_url}/_matrix/client/v3/logout"))
        .header("Authorization", format!("Bearer {access_token}"))
        .send()
        .await;

    // Step 4: Issue MM admin JWT
    let token = issue_admin_session_token(&confirmed_user_id, role, &cfg.jwt_signing_key)
        .map_err(|e| MMError::Internal(format!("failed to issue admin token: {e}")))?;

    tracing::info!(user = %confirmed_user_id, role, "Dashboard login");

    Ok(Json(AdminLoginResponse {
        token,
        role: role.to_string(),
        user_id: confirmed_user_id,
    }))
}

/// Check whether a Matrix user is a Synapse server admin.
///
/// Calls `GET {homeserver_url}/_synapse/admin/v2/users/{user_id}` using the
/// server-side `synapse_admin_token`. Returns `true` if the user exists and
/// has `admin: true`.
pub(crate) async fn check_synapse_admin(
    state: &SharedState,
    user_id: &str,
) -> Result<bool, MMError> {
    let cfg = state.config();
    let token = &cfg.matrix.synapse_admin_token;
    if token.is_empty() {
        // No Synapse admin token configured -- cannot check, assume not admin.
        tracing::warn!("MM_SYNAPSE_ADMIN_TOKEN not configured; treating user as non-admin");
        return Ok(false);
    }

    let base = &cfg.matrix.homeserver_url;
    let encoded = urlencoding::encode(user_id);
    let url = format!("{base}/_synapse/admin/v2/users/{encoded}");

    let client = mm_core::http::shared();
    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| MMError::Internal(format!("Synapse admin check failed: {e}")))?;

    if !resp.status().is_success() {
        // User might not exist or the token is invalid -- treat as not admin.
        return Ok(false);
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| MMError::Internal(format!("Synapse admin response parse failed: {e}")))?;

    Ok(body.get("admin").and_then(|v| v.as_bool()).unwrap_or(false))
}

// ---------------------------------------------------------------------------
// System Health
// ---------------------------------------------------------------------------

/// The `components.switch` entry of `/system-health` from the result of the mm-switch health
/// probe. The probe's error text names the internal switch URL, so the read-only demo role
/// (which sees structure, never values) gets the status without the `error` field.
fn switch_health_json(probe: Result<bool, String>, demo: bool) -> Value {
    match probe {
        Ok(true) => json!({ "status": "ok" }),
        Ok(false) => json!({ "status": "degraded" }),
        Err(_) if demo => json!({ "status": "error" }),
        Err(e) => json!({ "status": "error", "error": e }),
    }
}

/// GET /system-health -- Aggregated system health across all components.
///
/// Requires AdminAuth. Returns health status for mm-core, mm-switch, and
/// database pool statistics. Every role may call it; the demo role gets no
/// error text (see [`switch_health_json`]).
async fn system_health(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    // Check mm-core components (DB, homeserver, SFU).
    let db_start = std::time::Instant::now();
    let db_ok = state.db.health_check().await.is_ok();
    let db_latency_ms = db_start.elapsed().as_millis() as u64;

    let hs_start = std::time::Instant::now();
    let hs_ok = state.hs_client.whoami().await.is_ok();
    let hs_latency_ms = hs_start.elapsed().as_millis() as u64;

    let sfu_start = std::time::Instant::now();
    let sfu_ok = state.sfu.health_check().await.is_ok();
    let sfu_latency_ms = sfu_start.elapsed().as_millis() as u64;

    // Check mm-switch health (if configured).
    let switch_health = match state.origin_switch() {
        Some(sc) => Some(switch_health_json(sc.health().await, admin.is_demo())),
        None => None,
    };

    // PG pool statistics (if configured).
    let pg_pool_stats = state.payments_pool().map(|p| {
        json!({
            "size": p.size(),
            "idle": p.num_idle(),
        })
    });

    let overall = if db_ok && hs_ok && sfu_ok { "ok" } else { "degraded" };

    Ok(Json(json!({
        "status": overall,
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_seconds": state.started_at.elapsed().as_secs(),
        "components": {
            "database": {
                "status": if db_ok { "ok" } else { "error" },
                "latency_ms": db_latency_ms,
            },
            "homeserver": {
                "status": if hs_ok { "ok" } else { "error" },
                "latency_ms": hs_latency_ms,
            },
            "sfu": {
                "status": if sfu_ok { "ok" } else { "error" },
                "latency_ms": sfu_latency_ms,
            },
            "switch": switch_health,
            "pg_pool": pg_pool_stats,
        },
    })))
}

// ---------------------------------------------------------------------------
// Announcements admin endpoints (Phase 14)
// ---------------------------------------------------------------------------
//
// Three endpoints mounted under `/_mm/admin/v1`:
//   - POST   /announcements        -- create a banner
//   - GET    /announcements        -- list recent banners
//   - DELETE /announcements/{id}   -- force-expire a banner
//
// All three honour the existing `AdminAuth` extractor and reject `AdminRole::Demo`
// (the banner text is operator data, and the demo dashboard never fetches it).
//
// `db_pool` (always-present) is used — announcements MUST work on
// instances with monetization disabled.
//
// Create + delete invalidate the moka cache immediately so the next client
// poll sees the change without waiting up to 30s (per plan §6).

#[derive(Debug, Deserialize)]
struct CreateAnnouncementBody {
    severity: String,
    body: String,
    #[serde(default)]
    cta_label: Option<String>,
    #[serde(default)]
    cta_url: Option<String>,
    /// RFC 3339 timestamp. Must be strictly in the future.
    expires_at: String,
    #[serde(default)]
    starts_at: Option<String>,
    #[serde(default = "default_dismissible")]
    dismissible: bool,
    /// Optional auto-dismiss timeout in seconds (1–3600). When set, clients
    /// auto-hide the banner this long after first showing it. Null = persistent.
    #[serde(default)]
    auto_dismiss_secs: Option<i32>,
}

fn default_dismissible() -> bool {
    true
}

/// Pure validation for the announcement create body. Returns the parsed
/// (severity, expires_at, optional starts_at) tuple on success, or a 400
/// `MMError` describing what failed. Split out for unit testing without
/// having to spin up a real `AppState`.
fn validate_create_announcement(
    body: &CreateAnnouncementBody,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<
    (
        &'static str,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ),
    MMError,
> {
    let severity_static: &'static str = match body.severity.trim() {
        "info" => "info",
        "warning" => "warning",
        "critical" => "critical",
        _ => {
            return Err(MMError::api(
                ErrorCode::InvalidAmount,
                "severity must be one of: info, warning, critical",
            ));
        }
    };

    if body.body.is_empty() {
        return Err(MMError::api(ErrorCode::InvalidAmount, "body must not be empty"));
    }
    if body.body.chars().count() > 280 {
        return Err(MMError::api(
            ErrorCode::InvalidAmount,
            "body must be 280 characters or fewer",
        ));
    }

    if let Some(secs) = body.auto_dismiss_secs {
        if !(1..=3600).contains(&secs) {
            return Err(MMError::api(
                ErrorCode::InvalidAmount,
                "auto_dismiss_secs must be between 1 and 3600",
            ));
        }
    }

    let expires_at = chrono::DateTime::parse_from_rfc3339(&body.expires_at)
        .map_err(|e| {
            MMError::api(
                ErrorCode::InvalidAmount,
                format!("expires_at must be RFC3339: {e}"),
            )
        })?
        .with_timezone(&chrono::Utc);
    if expires_at <= now {
        return Err(MMError::api(
            ErrorCode::InvalidAmount,
            "expires_at must be in the future",
        ));
    }

    let starts_at = if let Some(ref s) = body.starts_at {
        Some(
            chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|e| {
                    MMError::api(
                        ErrorCode::InvalidAmount,
                        format!("starts_at must be RFC3339: {e}"),
                    )
                })?
                .with_timezone(&chrono::Utc),
        )
    } else {
        None
    };

    Ok((severity_static, expires_at, starts_at))
}

/// POST /_mm/admin/v1/announcements -- Create a new banner.
async fn admin_create_announcement(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Json(body): Json<CreateAnnouncementBody>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;

    let (severity, expires_at, starts_at) =
        validate_create_announcement(&body, chrono::Utc::now())?;

    let create = mm_db::announcements::CreateAnnouncement {
        severity,
        body: &body.body,
        cta_label: body.cta_label.as_deref(),
        cta_url: body.cta_url.as_deref(),
        starts_at,
        expires_at,
        dismissible: body.dismissible,
        auto_dismiss_secs: body.auto_dismiss_secs,
        created_by: admin.user_id.as_deref(),
    };

    let id = mm_db::announcements::create(&state.db_pool, &create)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    // Drop the cached row so the next public GET sees the new banner.
    state.announcement_cache.invalidate(&()).await;

    Ok(Json(json!({ "id": id })))
}

/// GET /_mm/admin/v1/announcements -- List recent banners (not for the demo role).
async fn admin_list_announcements(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let rows = mm_db::announcements::list_all(&state.db_pool, 100)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let count = rows.len();
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "severity": r.severity,
                "body": r.body,
                "cta_label": r.cta_label,
                "cta_url": r.cta_url,
                "expires_at": r.expires_at.to_rfc3339(),
                "dismissible": r.dismissible,
                "created_by": r.created_by,
            })
        })
        .collect();
    Ok(Json(json!({ "announcements": items, "count": count })))
}

/// DELETE /_mm/admin/v1/announcements/{id} -- Force-expire a banner.
async fn admin_expire_announcement(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let ok = mm_db::announcements::expire_now(&state.db_pool, id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    if !ok {
        return Err(MMError::api(ErrorCode::NotFound, "announcement not found").into());
    }
    state.announcement_cache.invalidate(&()).await;
    Ok(Json(json!({ "ok": true })))
}

// ===========================================================================
// Server-Request ("Request a Server") endpoints
// ===========================================================================
//
// Three endpoints mounted under `/_mm/admin/v1`:
//   - POST   /server-requests           — any authenticated dashboard user
//   - GET    /server-requests           — ADMIN role only
//   - PUT    /server-requests/{id}/status — ADMIN role only
//
// All three use `db_pool` so the feature works when monetization is
// disabled (same approach as announcements). A fire-and-forget webhook
// notification is sent after a successful insert when
// `MM_SERVER_REQUEST_WEBHOOK_URL` is set.

/// JSON body for `POST /server-requests`.
#[derive(Debug, Deserialize)]
struct CreateServerRequestBody {
    org_name: String,
    contact_email: String,
    region: String,
    instance_size: String,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    notes: Option<String>,
}

/// JSON body for `PUT /server-requests/{id}/status`.
#[derive(Debug, Deserialize)]
struct UpdateServerRequestStatusBody {
    status: String,
}

/// Wire shape returned for every server-request row.
#[derive(Debug, Serialize, sqlx::FromRow)]
struct ServerRequestRow {
    id: uuid::Uuid,
    org_name: String,
    contact_email: String,
    region: String,
    instance_size: String,
    domain: Option<String>,
    notes: Option<String>,
    status: String,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

/// Valid values for the `status` field.
const SERVER_REQUEST_STATUSES: &[&str] = &["new", "contacted", "provisioned", "declined"];

/// POST /_mm/admin/v1/server-requests — submit a new server request.
///
/// Auth: any authenticated dashboard user (Admin or Demo role).
/// Returns 201 with the created row.
async fn admin_create_server_request(
    _auth: AdminAuth, // allow all roles — including demo
    State(state): State<SharedState>,
    Json(body): Json<CreateServerRequestBody>,
) -> Result<(axum::http::StatusCode, Json<ServerRequestRow>), ApiError> {
    // Validate required fields.
    if body.org_name.trim().is_empty() {
        return Err(MMError::api(ErrorCode::InvalidAmount, "org_name must not be empty").into());
    }
    if body.contact_email.trim().is_empty() {
        return Err(
            MMError::api(ErrorCode::InvalidAmount, "contact_email must not be empty").into(),
        );
    }
    if !body.contact_email.contains('@') {
        return Err(
            MMError::api(ErrorCode::InvalidAmount, "contact_email must contain '@'").into(),
        );
    }

    let pool = &state.db_pool;

    let row: ServerRequestRow = sqlx::query_as::<_, ServerRequestRow>(
        "INSERT INTO mm_server_requests \
           (org_name, contact_email, region, instance_size, domain, notes) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id, org_name, contact_email, region, instance_size, \
                   domain, notes, status, created_at, updated_at",
    )
    .bind(&body.org_name)
    .bind(&body.contact_email)
    .bind(&body.region)
    .bind(&body.instance_size)
    .bind(&body.domain)
    .bind(&body.notes)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    tracing::info!(
        id = %row.id,
        org = %row.org_name,
        email = %row.contact_email,
        size = %row.instance_size,
        region = %row.region,
        "New MatrixMedia server request received"
    );

    // Fire-and-forget webhook notification (never blocks the response).
    if let Some(webhook_url) = state.config().server.request_webhook_url.clone() {
        let text = format!(
            "New MatrixMedia server request from {} ({}) — {}/{}",
            row.org_name, row.contact_email, row.instance_size, row.region
        );
        tokio::spawn(notify_server_request_webhook(webhook_url, text));
    }

    Ok((axum::http::StatusCode::CREATED, Json(row)))
}

/// POST the notification to the operator's webhook. The URL is a secret setting (chat
/// webhook URLs carry a token), so a failure is logged without it.
async fn notify_server_request_webhook(webhook_url: String, text: String) {
    let client = mm_core::http::shared();
    if let Err(e) = client
        .post(&webhook_url)
        .json(&serde_json::json!({ "text": text }))
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        tracing::warn!(error = %e.without_url(), "server-request webhook delivery failed");
    }
}

/// GET /_mm/admin/v1/server-requests — list all requests, newest first.
///
/// Auth: ADMIN role only.
async fn admin_list_server_requests(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;

    let pool = &state.db_pool;

    let rows: Vec<ServerRequestRow> = sqlx::query_as::<_, ServerRequestRow>(
        "SELECT id, org_name, contact_email, region, instance_size, \
                domain, notes, status, created_at, updated_at \
         FROM mm_server_requests \
         ORDER BY created_at DESC \
         LIMIT 500",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let count = rows.len();
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "org_name": r.org_name,
                "contact_email": r.contact_email,
                "region": r.region,
                "instance_size": r.instance_size,
                "domain": r.domain,
                "notes": r.notes,
                "status": r.status,
                "created_at": r.created_at.to_rfc3339(),
                "updated_at": r.updated_at.to_rfc3339(),
            })
        })
        .collect();

    Ok(Json(json!({ "server_requests": items, "count": count })))
}

/// PUT /_mm/admin/v1/server-requests/{id}/status — update status.
///
/// Auth: ADMIN role only. `status` must be one of: new, contacted, provisioned, declined.
async fn admin_update_server_request_status(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateServerRequestStatusBody>,
) -> Result<Json<ServerRequestRow>, ApiError> {
    admin.require_admin()?;

    if !SERVER_REQUEST_STATUSES.contains(&body.status.as_str()) {
        return Err(MMError::api(
            ErrorCode::InvalidAmount,
            format!(
                "status must be one of: {}",
                SERVER_REQUEST_STATUSES.join(", ")
            ),
        )
        .into());
    }

    let pool = &state.db_pool;

    let row: Option<ServerRequestRow> = sqlx::query_as::<_, ServerRequestRow>(
        "UPDATE mm_server_requests \
         SET status = $1, updated_at = now() \
         WHERE id = $2::uuid \
         RETURNING id, org_name, contact_email, region, instance_size, \
                   domain, notes, status, created_at, updated_at",
    )
    .bind(&body.status)
    .bind(&id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    let row = row.ok_or_else(|| MMError::api(ErrorCode::NotFound, "server request not found"))?;

    tracing::info!(
        id = %row.id,
        status = %row.status,
        "Server request status updated"
    );

    Ok(Json(row))
}

// ---------------------------------------------------------------------------
// System health: the switch error text is not shown to demo
// ---------------------------------------------------------------------------

#[cfg(test)]
mod system_health_tests {
    use super::switch_health_json;
    use serde_json::json;

    const PROBE_ERROR: &str = "switch health failed: error sending request for url (http://mm-switch.internal:7890/health)";

    #[test]
    fn demo_gets_the_switch_status_without_the_error_text() {
        let v = switch_health_json(Err(PROBE_ERROR.into()), true);
        assert_eq!(v, json!({ "status": "error" }));
        assert!(v.get("error").is_none());
        assert!(!v.to_string().contains("mm-switch.internal"), "{v}");
    }

    #[test]
    fn other_roles_still_get_the_error_text() {
        let v = switch_health_json(Err(PROBE_ERROR.into()), false);
        assert_eq!(v, json!({ "status": "error", "error": PROBE_ERROR }));
    }

    #[test]
    fn ok_and_degraded_are_the_same_for_every_role() {
        for demo in [false, true] {
            assert_eq!(
                switch_health_json(Ok(true), demo),
                json!({ "status": "ok" })
            );
            assert_eq!(
                switch_health_json(Ok(false), demo),
                json!({ "status": "degraded" })
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Dashboard login: a failure never names the internal homeserver
// ---------------------------------------------------------------------------

#[cfg(test)]
mod admin_login_tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// A homeserver's canned answer (status, body); `None` stands for a homeserver nobody
    /// listens on.
    type CannedReply = Option<(u16, &'static str)>;

    /// A homeserver stand-in that answers every login with one canned reply. Returns its
    /// base URL.
    async fn homeserver_replying(status: u16, body: &'static str) -> String {
        let app = axum::Router::new().route(
            "/_matrix/client/v3/login",
            axum::routing::post(move || async move {
                (axum::http::StatusCode::from_u16(status).unwrap(), body)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// The base URL of a homeserver nothing listens on.
    fn homeserver_down() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    async fn login(hs_url: &str) -> Result<SynapseLogin, MMError> {
        synapse_password_login(mm_core::http::shared(), hs_url, "@op:example.org", "pw").await
    }

    /// `POST /login` is public: whatever the homeserver or the network does, the message an
    /// anonymous caller reads must not carry the internal homeserver URL (a `reqwest` error
    /// prints it) nor a piece of the response body (a decode error quotes it). The code
    /// stays `Forbidden` (401) in every case. The detail kept out of the response is what an
    /// operator needs, so it must reach the log.
    ///
    /// The log is checked here, in the one test that hits the two `warn!` callsites, and the
    /// capture is installed before either is first hit. `tracing` caches a callsite's
    /// interest when it is first registered: a sibling test hitting the same callsite on
    /// another thread with no subscriber could cache it as "never" and hide the event from a
    /// thread-local `set_default` subscriber (this flaked in CI as a separate log test).
    #[tokio::test]
    async fn a_failed_login_message_does_not_name_the_homeserver() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Capture(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || sink.clone())
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);

        const NOT_JSON: &str = "<html>secret-body-marker-91c2</html>";
        const CUT_OFF: &str = r#"{"access_token": secret-body-marker-91c2"#;
        const NO_TOKEN: &str = r#"{"user_id":"@op:example.org"}"#;
        const REFUSED_BY_SYNAPSE: &str =
            r#"{"errcode":"M_FORBIDDEN","error":"Invalid username or password"}"#;

        // (name, canned reply or None = nobody listening, message the caller must get)
        let cases: [(&str, CannedReply, &str); 6] = [
            ("homeserver down", None, "homeserver unreachable"),
            (
                "200 that is not JSON",
                Some((200, NOT_JSON)),
                "unreadable response from the homeserver",
            ),
            (
                "200 cut off mid-JSON",
                Some((200, CUT_OFF)),
                "unreadable response from the homeserver",
            ),
            (
                "200 without an access token",
                Some((200, NO_TOKEN)),
                "no access_token in login response",
            ),
            (
                "refused by Synapse (its own wording is relayed)",
                Some((403, REFUSED_BY_SYNAPSE)),
                "Invalid username or password",
            ),
            ("502 from a proxy", Some((502, "bad gateway")), "invalid credentials"),
        ];

        for (name, reply, expected) in cases {
            let hs_url = match reply {
                Some((status, body)) => homeserver_replying(status, body).await,
                None => homeserver_down(),
            };
            let host = hs_url.trim_start_matches("http://");
            let Err(MMError::Api { code, message, .. }) = login(&hs_url).await else {
                panic!("{name}: expected a refusal");
            };
            assert!(matches!(code, ErrorCode::Forbidden), "{name}: {code:?}");
            assert_eq!(message, expected, "{name}");
            assert!(!message.contains(host), "{name}: the homeserver address reached the caller: {message}");
            assert!(!message.contains("http://"), "{name}: a URL reached the caller: {message}");
            assert!(!message.contains("secret-body-marker"), "{name}: the response body reached the caller: {message}");
        }

        let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("homeserver unreachable"), "{logs}");
        assert!(logs.contains("unreadable login response"), "{logs}");
        assert!(logs.contains("/_matrix/client/v3/login"), "the transport detail is in the log: {logs}");
    }

    #[tokio::test]
    async fn a_good_login_returns_the_session_and_the_confirmed_user() {
        let hs_url = homeserver_replying(200, r#"{"access_token":"tok-1","user_id":"@op:example.org"}"#).await;
        let ok = login(&hs_url).await.expect("login");
        assert_eq!(ok.access_token, "tok-1");
        assert_eq!(ok.user_id, "@op:example.org");

        // No user_id in the reply: the one asked for stands.
        let hs_url = homeserver_replying(200, r#"{"access_token":"tok-2"}"#).await;
        assert_eq!(login(&hs_url).await.expect("login").user_id, "@op:example.org");
    }

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Server-request webhook: a failed delivery is logged without the URL
// ---------------------------------------------------------------------------

#[cfg(test)]
mod server_request_webhook_tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Chat webhook URLs carry their token in the path (and sometimes basic-auth
    /// userinfo); the setting is a dashboard-editable secret, so a failed delivery must
    /// never print it.
    #[tokio::test]
    async fn a_failed_delivery_is_logged_without_the_webhook_url() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Capture(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);
        let url = format!("http://hook-user:pw-marker-7f3a@127.0.0.1:{closed}/hooks/token-marker-7f3a?k=q-marker-7f3a");
        super::notify_server_request_webhook(url, "a request".into()).await;
        let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("server-request webhook delivery failed"), "the failure is still logged: {logs}");
        assert!(!logs.contains("marker-7f3a"), "the webhook URL reached the log: {logs}");
        assert!(!logs.contains("/hooks/"), "the webhook URL reached the log: {logs}");
    }
}

// ---------------------------------------------------------------------------
// Per-user payments sandbox allowlist (V047).
//
// Dashboard "fake payment allow": the operator adds a Matrix user ID here and
// that user — and ONLY that user — runs subscribe/donate flows against the
// mock provider on this same server. Absent row = REAL provider (fail closed
// toward real money). Every toggle appends a security-audit row via
// `record_audit_event` directly (no separate audit-writer module).
// ---------------------------------------------------------------------------

/// Body for `PUT /payments-mock/users/{user_id}`. A PUT is an explicit
/// allowlist add, so `enabled` defaults to true; `auto_settle` (sandbox
/// auto-completes the payment without operator action) defaults to false.
#[derive(Debug, Deserialize)]
struct MockUserBody {
    #[serde(default = "mock_enabled_default")]
    enabled: bool,
    #[serde(default)]
    auto_settle: bool,
}

fn mock_enabled_default() -> bool {
    true
}

/// GET /payments-mock/users -- sandbox allowlist (admin view).
async fn admin_list_mock_users(
    admin: AdminAuth,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let users = state.db.list_mock_users().await?;
    Ok(Json(json!({ "users": users })))
}

/// PUT /payments-mock/users/{user_id} -- add/update one allowlist row.
async fn admin_set_mock_user(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
    Json(body): Json<MockUserBody>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let actor = admin.user_id.as_deref().unwrap_or("admin");
    let row = state
        .db
        .set_mock_payments(&user_id, body.enabled, body.auto_settle, actor)
        .await?;
    state
        .db
        .record_audit_event(
            "payments_mock.allowlist_upsert",
            Some(&user_id),
            json!({
                "enabled": body.enabled,
                "auto_settle": body.auto_settle,
                "actor": actor,
            }),
        )
        .await?;
    Ok(Json(json!({ "user": row })))
}

/// DELETE /payments-mock/users/{user_id} -- revoke sandbox access. Implemented
/// as `enabled = false` (row retained for audit history), never a row delete.
async fn admin_disable_mock_user(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let actor = admin.user_id.as_deref().unwrap_or("admin");
    let row = state
        .db
        .set_mock_payments(&user_id, false, false, actor)
        .await?;
    state
        .db
        .record_audit_event(
            "payments_mock.allowlist_disable",
            Some(&user_id),
            json!({ "actor": actor }),
        )
        .await?;
    Ok(Json(json!({ "user": row })))
}

/// DELETE /rooms/{room_id}/stream-permissions -- forget the room's recorded streaming owner,
/// mode and allowlist, so anyone may stream there again and a person who manages the room can
/// claim it. The way out when the recorded owner is the wrong person or no longer manages the
/// room. 404 when nothing is recorded.
///
/// The id is taken as it is, whatever it looks like: a row with an odd key must be removable
/// too. The row and the record of its removal change in one statement, because the record is
/// the only trace of the owner that is left. Works with payments off as well.
async fn admin_reset_stream_permissions(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    admin.require_admin()?;
    let actor = admin.user_id.as_deref().unwrap_or("admin");
    let previous_owner: Option<Option<String>> = sqlx::query_scalar(
        "WITH removed AS (
             DELETE FROM mm_room_stream_hosts WHERE matrix_room_id = $1
             RETURNING matrix_room_id, mode, owner_user_id, allowed_user_ids
         )
         INSERT INTO mm_security_audit (event_type, user_id, details)
         SELECT 'room_stream_permissions.reset', owner_user_id,
                jsonb_build_object('room_id', matrix_room_id, 'mode', mode,
                                   'allowed_user_ids', to_jsonb(allowed_user_ids),
                                   'actor', $2::text)
           FROM removed
         RETURNING user_id",
    )
    .bind(&room_id)
    .bind(actor)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let Some(previous_owner) = previous_owner else {
        return Err(MMError::api(ErrorCode::NotFound, "no stream permissions are recorded for this room").into());
    };
    tracing::info!(room_id = %room_id, actor, previous_owner = previous_owner.as_deref(), "stream permissions of a room reset");
    Ok(Json(json!({ "ok": true, "previous_owner_user_id": previous_owner })))
}

// ---------------------------------------------------------------------------
// Server-request validation unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod server_request_tests {
    use super::*;

    fn make_body(org: &str, email: &str) -> CreateServerRequestBody {
        CreateServerRequestBody {
            org_name: org.to_string(),
            contact_email: email.to_string(),
            region: "us-east-1".to_string(),
            instance_size: "small".to_string(),
            domain: None,
            notes: None,
        }
    }

    fn validate(body: &CreateServerRequestBody) -> Result<(), MMError> {
        if body.org_name.trim().is_empty() {
            return Err(MMError::api(ErrorCode::InvalidAmount, "org_name must not be empty"));
        }
        if body.contact_email.trim().is_empty() {
            return Err(MMError::api(
                ErrorCode::InvalidAmount,
                "contact_email must not be empty",
            ));
        }
        if !body.contact_email.contains('@') {
            return Err(MMError::api(
                ErrorCode::InvalidAmount,
                "contact_email must contain '@'",
            ));
        }
        Ok(())
    }

    #[test]
    fn test_valid_body_passes() {
        assert!(validate(&make_body("Acme Corp", "ops@acme.example")).is_ok());
    }

    #[test]
    fn test_empty_org_name_rejected() {
        let err = validate(&make_body("", "ops@acme.example")).unwrap_err();
        match err {
            MMError::Api { message, .. } => assert!(message.contains("org_name")),
            _ => panic!("expected Api error"),
        }
    }

    #[test]
    fn test_empty_email_rejected() {
        let err = validate(&make_body("Acme", "")).unwrap_err();
        match err {
            MMError::Api { message, .. } => assert!(message.contains("contact_email")),
            _ => panic!("expected Api error"),
        }
    }

    #[test]
    fn test_email_without_at_rejected() {
        let err = validate(&make_body("Acme", "notanemail")).unwrap_err();
        match err {
            MMError::Api { message, .. } => assert!(message.contains('@')),
            _ => panic!("expected Api error"),
        }
    }
}

// ---------------------------------------------------------------------------
// Announcements unit tests (validation logic only — full HTTP/DB integration
// lives in `crates/mm-db/tests/announcements.rs` and the curl smoke tests in
// the plan §A4 / §E2).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod announcements_tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};

    fn fixed_now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn valid_body() -> CreateAnnouncementBody {
        CreateAnnouncementBody {
            severity: "info".to_string(),
            body: "Hello world".to_string(),
            cta_label: None,
            cta_url: None,
            expires_at: (fixed_now() + Duration::hours(1)).to_rfc3339(),
            starts_at: None,
            dismissible: true,
            auto_dismiss_secs: None,
        }
    }

    /// Extract the (code, message) pair from an `MMError::Api`; panic on
    /// non-Api variants (none of our validation paths produce those).
    fn expect_api_error(err: &MMError) -> (ErrorCode, &str) {
        match err {
            MMError::Api { code, message, .. } => (*code, message.as_str()),
            other => panic!("expected Api error, got {other:?}"),
        }
    }

    #[test]
    fn test_create_valid_body_succeeds() {
        let body = valid_body();
        let res = validate_create_announcement(&body, fixed_now());
        assert!(res.is_ok(), "valid body should parse: {res:?}");
        let (sev, expires, starts) = res.unwrap();
        assert_eq!(sev, "info");
        assert!(expires > fixed_now());
        assert!(starts.is_none());
    }

    #[test]
    fn test_create_invalid_severity_returns_400() {
        let mut body = valid_body();
        body.severity = "bogus".to_string();
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.contains("severity"));
    }

    #[test]
    fn test_create_body_too_long_returns_400() {
        let mut body = valid_body();
        body.body = "x".repeat(281);
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.contains("280"));
    }

    #[test]
    fn test_create_body_empty_returns_400() {
        let mut body = valid_body();
        body.body = "".to_string();
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.to_lowercase().contains("empty"));
    }

    #[test]
    fn test_create_body_exactly_280_chars_passes() {
        // Boundary check — 280 must be allowed, 281 must not.
        let mut body = valid_body();
        body.body = "x".repeat(280);
        assert!(validate_create_announcement(&body, fixed_now()).is_ok());
    }

    #[test]
    fn test_create_past_expires_returns_400() {
        let mut body = valid_body();
        body.expires_at = (fixed_now() - Duration::minutes(1)).to_rfc3339();
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.contains("future"));
    }

    #[test]
    fn test_create_invalid_expires_format_returns_400() {
        let mut body = valid_body();
        body.expires_at = "not-a-date".to_string();
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.to_lowercase().contains("rfc3339"));
    }

    #[test]
    fn test_create_severity_accepts_all_three() {
        for sev in ["info", "warning", "critical"] {
            let mut body = valid_body();
            body.severity = sev.to_string();
            let res = validate_create_announcement(&body, fixed_now());
            assert!(res.is_ok(), "severity {sev} should be accepted");
            assert_eq!(res.unwrap().0, sev);
        }
    }

    #[test]
    fn test_create_starts_at_parses_when_present() {
        let mut body = valid_body();
        body.starts_at = Some((fixed_now() + Duration::minutes(30)).to_rfc3339());
        let (_, _, starts) = validate_create_announcement(&body, fixed_now()).unwrap();
        assert!(starts.is_some());
    }

    #[test]
    fn test_create_invalid_starts_at_returns_400() {
        let mut body = valid_body();
        body.starts_at = Some("garbage".to_string());
        let err = validate_create_announcement(&body, fixed_now()).unwrap_err();
        let (code, msg) = expect_api_error(&err);
        assert_eq!(code, ErrorCode::InvalidAmount);
        assert!(msg.to_lowercase().contains("rfc3339"));
    }
}
