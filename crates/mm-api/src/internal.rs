//! Internal endpoints, meant for other services on the docker network.
//!
//! **Alertmanager** is configured to POST to
//! `http://mm-core:6167/_mm/internal/alert-webhook`; before this existed it
//! 404'd, so every alert was silently dropped. We now (1) always log each alert
//! (captured in container logs / Loki) and (2) when `MM_ALERT_MATRIX_ROOM` is
//! set, post a summary to that Matrix room as the appservice bot so a human is
//! actually notified.
//!
//! **LiveKit** is configured to POST its webhooks to
//! `http://mm-core:6167/_mm/internal/v1/sfu/webhook`, which also 404'd. mm-core
//! only observes them (a log line and a counter per event); nothing acts on
//! them yet, and `room_finished` in particular must never end a stream (see
//! [`WebhookEventType::RoomFinished`]).
//!
//! **The reverse proxy** asks `GET /_mm/internal/v1/recordings/authorize` before
//! it sends a recording file (see [`crate::recording_links`]).
//!
//! These routes live on the client listener, which the reverse proxy publishes,
//! so every webhook must prove where it came from. Alerts do it through
//! [`AlertSender`]: with `MM_ALERT_WEBHOOK_TOKEN` set, by that bearer token;
//! without it, by reaching mm-core straight from a private address with no
//! proxy headers. LiveKit signs every webhook with its API secret, so that
//! route checks the signature instead and never sees the alert token. The
//! recording check asks nothing of its caller: it answers only whether a link is
//! right, which its holder learns from a request for the file as well.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::error::{ErrorCode, MMError};
use mm_core::metrics_global::{SFU_WEBHOOK_EVENTS_TOTAL, SFU_WEBHOOK_REJECTED_TOTAL};
use mm_sfu::webhook::{WebhookEvent, WebhookEventType, WebhookParseError, parse_webhook};
use serde::Deserialize;

use crate::client_ip::extract_client_ip;
use crate::error::ApiError;
use crate::middleware::{constant_time_eq, extract_bearer_token};

pub fn routes(config: ConfigHandle) -> Router {
    Router::new()
        .route("/alert-webhook", post(alert_webhook))
        .route("/v1/sfu/webhook", post(sfu_webhook))
        .route("/v1/recordings/authorize", get(authorize_recording))
        .with_state(config)
}

/// GET /v1/recordings/authorize -- Whether the reverse proxy may send a recording
/// file: 204 when `X-MM-Recording-Exp` and `X-MM-Recording-Sig` belong to the link
/// mm-core made for `X-MM-Recording-File`, else 403. Never anything else, because
/// nginx turns every other refusal into a 500.
async fn authorize_recording(
    State(config): State<ConfigHandle>,
    headers: HeaderMap,
) -> StatusCode {
    let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let authorized = crate::recording_links::is_authorized(
        &config.load(),
        value("x-mm-recording-file"),
        value("x-mm-recording-exp"),
        value("x-mm-recording-sig"),
    );
    if authorized { StatusCode::NO_CONTENT } else { StatusCode::FORBIDDEN }
}

/// Ingest-key resolution for the media plane (mm-switch WHIP handler).
/// Kept as its own router because it needs the full app state (DB pools),
/// unlike the config-only routes above; `lib.rs` merges the two under
/// `/_mm/internal`.
pub fn ingest_routes(state: crate::state::SharedState) -> Router {
    Router::new()
        .route("/v1/ingest/resolve", post(resolve_ingest_key))
        .route("/v1/ingest/end", post(end_ingest_stream))
        .with_state(state)
}

/// A media-plane caller allowed to resolve ingest keys. Same trust rule as
/// [`AlertSender`] — the internal service bearer token when configured,
/// otherwise a direct private-network caller — extracted before the body
/// so a rejected caller's key is never parsed or logged.
struct IngestCaller;

impl FromRequestParts<crate::state::SharedState> for IngestCaller {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::state::SharedState,
    ) -> Result<Self, ApiError> {
        let cfg = state.config_handle.load();
        let expected = cfg.server.alert_webhook_token.as_str();
        let verdict = if expected.is_empty() {
            direct_from_private_network(parts)
        } else {
            extract_bearer_token(parts).and_then(|token| {
                if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                    Ok(())
                } else {
                    Err(MMError::api(ErrorCode::InvalidToken, "invalid internal token").into())
                }
            })
        };
        if verdict.is_err() {
            tracing::warn!(
                client_ip = %extract_client_ip(&parts.headers),
                "ingest resolve: request rejected"
            );
        }
        verdict.map(|()| IngestCaller)
    }
}

#[derive(Debug, serde::Deserialize)]
struct ResolveIngestRequest {
    key: String,
}

#[derive(Debug, serde::Serialize)]
struct ResolveIngestResponse {
    creator_user_id: String,
    /// The live broadcast the publisher joins: an existing live stream of
    /// this creator in their default room, or one created by this resolve.
    stream_id: String,
    /// Matrix room id of that broadcast (the key's default room).
    room_id: String,
    default_room_id: Option<String>,
    default_stream_min_tier: i32,
    default_recording_min_tier: i32,
    ads_enabled: bool,
}

/// `POST /_mm/internal/v1/ingest/resolve` — the pinned contract the WHIP
/// agent builds against (see the stream-key implementation plan, §3.4).
/// Unknown, rotated-away and revoked keys are indistinguishable (404).
/// `MM_FORBIDDEN` (401 on the wire) means: the creator is suspended, or a
/// new broadcast may not start because the creator has not joined the key's
/// default room or membership could not be checked (SEARCH-18; mm-core logs
/// which). Never returns the key or its hash, and never logs the presented key.
///
/// Two key tables, consulted in order: the creator's primary key
/// (`mm_ingest_keys`, V061) exactly as before, then — only on a primary miss —
/// labelled keys (`mm_creator_keys`, V080), which must carry `ingest.publish`.
/// A labelled key that is unknown, rotated away, revoked, expired or lacks the
/// scope gets the same 404 as an unknown key, before the suspension check, so
/// no answer tells a key-holder more than "this key does not publish". Both
/// minted shapes (`mm_live_`, `mm_key_`) count as well-formed for the same
/// reason; anything else keeps today's 400.
///
/// A successful resolve also ensures a live broadcast exists for the
/// creator (stream-ensure): their live stream in the default room is
/// returned as-is, otherwise one is created through the same helpers the
/// app create-stream handler uses, marked WHIP-sourced and not-E2EE,
/// with the creator's defaults applied. The response therefore always
/// carries the `stream_id`/`room_id` the switch registers as
/// `stream-{stream_id}`.
async fn resolve_ingest_key(
    _caller: IngestCaller,
    State(state): State<crate::state::SharedState>,
    Json(req): Json<ResolveIngestRequest>,
) -> Result<Json<ResolveIngestResponse>, ApiError> {
    if !mm_db::ingest_db::is_well_formed(&req.key)
        && !mm_db::creator_keys::is_well_formed_labelled(&req.key)
    {
        return Err(MMError::api(ErrorCode::InvalidRequest, "malformed ingest key").into());
    }
    let resolve_count = |result: &str| {
        state
            .metrics
            .keys_resolve_total
            .with_label_values(&[result])
            .inc();
    };
    let primary = mm_db::ingest_db::resolve_key(&state.db_pool, &req.key)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let row = match primary {
        Some(row) => ResolvedIngestKey {
            creator_user_id: row.creator_user_id,
            default_room_id: row.default_room_id,
            labelled_key_id: None,
        },
        None => {
            let labelled = mm_db::creator_keys::resolve_labelled_key(&state.db_pool, &req.key)
                .await
                .map_err(|e| MMError::Database(e.to_string()))?
                .filter(|k| {
                    mm_db::creator_keys::has_scope(
                        &k.scopes,
                        mm_db::creator_keys::SCOPE_INGEST_PUBLISH,
                    )
                });
            match labelled {
                Some(key) => ResolvedIngestKey {
                    creator_user_id: key.creator_user_id,
                    default_room_id: key.default_room_id,
                    labelled_key_id: Some(key.id),
                },
                None => {
                    resolve_count("unknown");
                    return Err(MMError::api(ErrorCode::NotFound, "ingest key not found").into());
                }
            }
        }
    };

    let suspended =
        mm_db::moderation_db::is_user_suspended(&state.db_pool, &row.creator_user_id)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    if suspended {
        resolve_count("suspended");
        return Err(MMError::api(ErrorCode::Forbidden, "creator suspended").into());
    }
    resolve_count(if row.labelled_key_id.is_some() {
        "labelled"
    } else {
        "primary"
    });

    // Creator broadcast defaults ride along so the media plane need not
    // re-read them; absent row = the documented defaults.
    let defaults = sqlx::query(
        "SELECT default_stream_min_tier, default_recording_min_tier, ads_enabled
         FROM mm_creator_defaults WHERE creator_user_id = $1",
    )
    .bind(&row.creator_user_id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    let (min_stream, min_recording, ads) = match &defaults {
        Some(r) => {
            use sqlx::Row;
            (
                r.try_get("default_stream_min_tier").unwrap_or(0),
                r.try_get("default_recording_min_tier").unwrap_or(0),
                r.try_get("ads_enabled").unwrap_or(true),
            )
        }
        None => (0, 0, true),
    };

    // Stream-ensure: the broadcast the publisher joins must exist as a
    // stream (state event, discovery, viewers) before the switch registers
    // its source. Without a default room there is nowhere to broadcast.
    let room_id = row.default_room_id.clone().ok_or_else(|| {
        MMError::api(
            ErrorCode::InvalidRequest,
            "ingest key has no default room configured",
        )
    })?;
    let stream_id = ensure_ingest_stream(&state, &row.creator_user_id, &room_id, min_stream)
        .await?;
    crate::ingest_recording::record_when_connected(&state, &row.creator_user_id, &stream_id);

    // Best-effort last-used stamp: never fail a publish over bookkeeping. A
    // labelled key stamps only its own row; the primary key, its creator's.
    let stamped = match row.labelled_key_id {
        None => mm_db::ingest_db::touch_last_used(&state.db_pool, &row.creator_user_id).await,
        Some(id) => mm_db::creator_keys::touch_labelled_last_used(&state.db_pool, id).await,
    };
    if let Err(e) = stamped {
        tracing::warn!(error = %e, "ingest resolve: last-used stamp failed (continuing)");
    }

    Ok(Json(ResolveIngestResponse {
        creator_user_id: row.creator_user_id.clone(),
        stream_id,
        room_id: room_id.clone(),
        default_room_id: row.default_room_id,
        default_stream_min_tier: min_stream,
        default_recording_min_tier: min_recording,
        ads_enabled: ads,
    }))
}

/// The creator and default room a presented key resolved to, from whichever
/// table matched. `labelled_key_id` is the `mm_creator_keys` row for a
/// labelled key, `None` for the primary key.
struct ResolvedIngestKey {
    creator_user_id: String,
    default_room_id: Option<String>,
    labelled_key_id: Option<uuid::Uuid>,
}

/// Return the creator's live stream in `room_id`, creating the broadcast
/// first when none is live. Creation goes through the exact helpers the
/// app create-stream handler uses ([`crate::client::create_stream_record`]
/// + [`crate::client::publish_stream_started`]), so an ingest broadcast is
/// indistinguishable from an app one for discovery, viewers, recording and
/// the end path — except that it is marked WHIP-sourced in its state event
/// and is never E2EE (an encoder key cannot distribute E2EE keys).
/// Recording tier and ads are not stamped here: the record/ad paths read
/// the creator's defaults (`default_recording_min_tier`, `ads_enabled`)
/// live for the stream's host, who is this creator.
async fn ensure_ingest_stream(
    state: &crate::state::SharedState,
    creator_user_id: &str,
    room_id: &str,
    default_stream_min_tier: i32,
) -> Result<String, ApiError> {
    if let Some(live) = mm_db::ingest_db::find_live_stream(
        &state.db_pool,
        creator_user_id,
        room_id,
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    {
        return Ok(live.stream_id);
    }

    let host = mm_core::types::UserId(creator_user_id.to_string());
    let min_tier_level = if default_stream_min_tier > 0 {
        Some(default_stream_min_tier)
    } else {
        None
    };
    let record = crate::client::create_stream_record(
        state,
        &host,
        room_id,
        "video",
        None,
        false,
        Some(default_stream_min_tier),
        min_tier_level,
        // An ingest (WHIP) start has no go-live switches: listed and open to
        // Lightning tips, like an app start that leaves both fields out.
        mm_db::models::StreamSwitches::default(),
    )
    .await?;
    let stream_id = record.stream.id.clone();
    crate::client::publish_stream_started(
        state,
        &record.stream,
        room_id,
        None,
        "video",
        record.has_video,
        &None,
        Some("whip"),
        record.bot_refused_for,
    )
    .await;
    Ok(stream_id)
}

#[derive(Debug, serde::Deserialize)]
struct EndIngestRequest {
    stream_id: String,
}

#[derive(Debug, serde::Serialize)]
struct EndIngestResponse {
    ended: bool,
}

/// What the ingest-end handler should do with a stream, decided from its
/// DB row and its `com.matrixmedia.stream` marker source. Pure so the
/// refusal/idempotency rules are unit-testable without a homeserver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestEndDecision {
    /// Still live and WHIP-sourced: run the shared end path.
    End,
    /// Already ended: idempotent no-op (`200 {ended:false}`).
    AlreadyEnded,
    /// Live but not WHIP-sourced: refuse — this endpoint must never end
    /// an app-published broadcast.
    RefuseNonIngest,
}

fn ingest_end_decision(
    status: &str,
    ended_at_set: bool,
    marker_source: Option<&str>,
) -> IngestEndDecision {
    if status != "active" || ended_at_set {
        return IngestEndDecision::AlreadyEnded;
    }
    if marker_source == Some("whip") {
        IngestEndDecision::End
    } else {
        IngestEndDecision::RefuseNonIngest
    }
}

/// `POST /_mm/internal/v1/ingest/end` — the media plane (mm-switch) tells
/// mm-core that a WHIP publisher is gone, so the broadcast it ensured at
/// resolve time ends through the exact shared end path the host API uses
/// ([`crate::stream_lifecycle::end_and_finalise_stream`]: recording
/// finalisation, switch-source removal, SFU cleanup, DB transition,
/// terminal marker, viewer/feed end signals). WHIP has no host-API end
/// call, so without this the broadcast row stayed `active` forever.
///
/// Same internal auth as resolve ([`IngestCaller`]). Safety: only a
/// still-active stream whose `com.matrixmedia.stream` marker carries
/// `source: "whip"` can be ended here; anything else is refused (403
/// `MM_PERMISSION_DENIED`), and an unverifiable marker (homeserver read
/// failure) fails closed. Idempotent: an already-ended stream answers
/// `200 {ended:false}`; an unknown stream is 404.
///
/// mm-switch waits five seconds for the answer and does not ask again, so all of
/// it goes on without its caller, the marker read included.
async fn end_ingest_stream(
    _caller: IngestCaller,
    State(state): State<crate::state::SharedState>,
    Json(req): Json<EndIngestRequest>,
) -> Result<Json<EndIngestResponse>, ApiError> {
    crate::stream_lifecycle::run_to_its_end(end_ingest(state, req)).await
}

async fn end_ingest(
    state: crate::state::SharedState,
    req: EndIngestRequest,
) -> Result<Json<EndIngestResponse>, ApiError> {
    use mm_db::Database as _;

    if req.stream_id.is_empty() {
        return Err(MMError::api(ErrorCode::InvalidRequest, "stream_id required").into());
    }
    let stream_id = mm_core::types::StreamId(req.stream_id.clone());
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Already ended needs no marker read: the idempotent answer is safe
    // regardless of how the broadcast was published.
    if stream.status != "active" || stream.ended_at.is_some() {
        return Ok(Json(EndIngestResponse { ended: false }));
    }

    // Verify WHIP-sourced from the recorded marker. Fail closed: a read
    // failure refuses the end (the liveness sweep remains the backstop).
    let room = state
        .db
        .get_room(stream.room_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream room not found"))?;
    // ADR-0011: the marker under the current name first, then the legacy one
    // (a stream started while the legacy contract was active has both; one
    // started after it was retired has only the current name).
    let current_type = mm_matrix::events::WriteNames::from_config(&state.config().matrix)
        .current(mm_core::event_namespace::EventSuffix::Stream);
    let waiting_source = crate::late_announcement::source_of(&stream.id);
    let marker = match state
        .hs_client
        .get_stream_state_of(&room.matrix_room_id, &current_type)
        .await
    {
        Ok(Some(m)) if m.stream_id == stream.id => Some(m),
        // Not announced yet: the bot is not in the room and could read nothing there.
        _ if waiting_source.is_some() => None,
        _ => state.hs_client.get_stream_state(&room.matrix_room_id).await?,
    };
    // The marker must name THIS stream: a room's marker could already
    // belong to a newer broadcast.
    let marker_source = match marker {
        Some(m) if m.stream_id == stream.id => m.source,
        _ => waiting_source.flatten(),
    };
    match ingest_end_decision(&stream.status, stream.ended_at.is_some(), marker_source.as_deref()) {
        IngestEndDecision::End => {}
        IngestEndDecision::AlreadyEnded => {
            return Ok(Json(EndIngestResponse { ended: false }));
        }
        IngestEndDecision::RefuseNonIngest => {
            return Err(MMError::api(
                ErrorCode::PermissionDenied,
                "stream is not an ingest (WHIP) broadcast",
            )
            .into());
        }
    }

    let cfg = state.config();
    let outcome = crate::stream_lifecycle::end_and_finalise_stream(
        &crate::stream_lifecycle::EndContext::from_state(&state, &cfg),
        &stream,
        crate::stream_lifecycle::RecordingRelease::Publish,
    )
    .await?;
    Ok(Json(EndIngestResponse {
        ended: outcome.ended_now,
    }))
}

/// A caller allowed to post alerts. It is extracted before the body, so a
/// rejected caller's payload is never parsed.
struct AlertSender;

impl FromRequestParts<ConfigHandle> for AlertSender {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        config: &ConfigHandle,
    ) -> Result<Self, ApiError> {
        // Read per request: the token can be rotated without a restart.
        let cfg = config.load();
        let expected = cfg.server.alert_webhook_token.as_str();
        let verdict = if expected.is_empty() {
            direct_from_private_network(parts)
        } else {
            extract_bearer_token(parts).and_then(|token| {
                if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                    Ok(())
                } else {
                    Err(MMError::api(ErrorCode::Forbidden, "invalid alert webhook token").into())
                }
            })
        };
        if verdict.is_err() {
            tracing::warn!(
                client_ip = %extract_client_ip(&parts.headers),
                token_configured = !expected.is_empty(),
                "alert webhook: request rejected"
            );
        }
        verdict.map(|()| AlertSender)
    }
}

/// Headers a reverse proxy adds to every request it forwards. A client can add
/// to them but cannot make the proxy drop them, so a request that carries none
/// did not come through the proxy.
const PROXY_HEADERS: [&str; 3] = ["forwarded", "x-forwarded-for", "x-real-ip"];

/// The fallback when no token is configured: accept only a request that reached
/// mm-core straight from a private address. Without a known peer address (a
/// listener served without connect info) nothing is accepted.
fn direct_from_private_network(parts: &Parts) -> Result<(), ApiError> {
    let proxied = PROXY_HEADERS.iter().any(|h| parts.headers.contains_key(*h));
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    if !proxied && peer.is_some_and(is_private_peer) {
        Ok(())
    } else {
        Err(MMError::api(ErrorCode::Forbidden, "alert webhook: unauthorized").into())
    }
}

/// Addresses a container network hands out: RFC 1918, loopback, link-local and
/// IPv6 unique-local. An IPv4-mapped IPv6 peer (dual-stack listener) is judged
/// as the IPv4 address it carries.
fn is_private_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Subset of the Alertmanager webhook payload (v4) we care about.
#[derive(Debug, Deserialize)]
struct AlertmanagerPayload {
    #[serde(default)]
    status: String,
    #[serde(default)]
    alerts: Vec<Alert>,
}

#[derive(Debug, Deserialize)]
struct Alert {
    #[serde(default)]
    status: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

async fn alert_webhook(
    _sender: AlertSender,
    State(config): State<ConfigHandle>,
    Json(payload): Json<AlertmanagerPayload>,
) -> StatusCode {
    for a in &payload.alerts {
        let name = a
            .labels
            .get("alertname")
            .map(String::as_str)
            .unwrap_or("unknown");
        let sev = a
            .labels
            .get("severity")
            .map(String::as_str)
            .unwrap_or("none");
        let summary = a
            .annotations
            .get("summary")
            .map(String::as_str)
            .unwrap_or("");
        let desc = a
            .annotations
            .get("description")
            .map(String::as_str)
            .unwrap_or("");
        if a.status == "resolved" {
            tracing::warn!(alert = name, severity = sev, "alert RESOLVED: {summary}");
        } else {
            tracing::error!(
                alert = name,
                severity = sev,
                "alert FIRING: {summary} — {desc}"
            );
        }
    }

    let cfg = config.load();
    if let Some(room) = cfg.matrix.alert_matrix_room.as_deref() {
        if !room.is_empty() {
            let text = format_alert_text(&payload);
            if let Err(e) = post_to_matrix_room(&cfg, room, &text).await {
                tracing::error!(error = %e, "failed to post alert to Matrix room");
            }
        }
    }

    // Always 200: the alert is already logged, and returning non-2xx would make
    // Alertmanager retry the same batch indefinitely.
    StatusCode::OK
}

fn format_alert_text(p: &AlertmanagerPayload) -> String {
    let mut lines = vec![format!("MatrixMedia alerts ({})", p.status)];
    for a in &p.alerts {
        let name = a
            .labels
            .get("alertname")
            .map(String::as_str)
            .unwrap_or("unknown");
        let sev = a
            .labels
            .get("severity")
            .map(String::as_str)
            .unwrap_or("none");
        let summary = a
            .annotations
            .get("summary")
            .map(String::as_str)
            .unwrap_or("");
        lines.push(format!("[{}] {} — {} ({})", sev, name, summary, a.status));
    }
    lines.join("\n")
}

/// Post a plaintext message to a Matrix room as the appservice bot (AS token
/// impersonation). The bot must already be a member of the room.
pub(crate) async fn post_to_matrix_room(config: &Config, room: &str, text: &str) -> Result<(), String> {
    let cfg = &config.matrix;
    if cfg.as_token.is_empty() {
        return Err("matrix.as_token not configured".into());
    }
    if cfg.server_name.is_empty() {
        return Err("matrix.server_name not configured".into());
    }
    let bot = format!("@{}:{}", cfg.bot_localpart, cfg.server_name);
    // Never the same twice, also after a restart: Synapse remembers the numbers for half an hour
    // and takes a second message with a known one for the first, without an error.
    let txn = uuid::Uuid::new_v4();
    let url = format!(
        "{}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
        cfg.homeserver_url,
        urlencoding::encode(room),
        txn,
    );
    let resp = mm_core::http::shared()
        .put(&url)
        .bearer_auth(&cfg.as_token)
        .query(&[("user_id", bot.as_str())])
        .json(&serde_json::json!({ "msgtype": "m.text", "body": text }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("homeserver returned {}", resp.status()));
    }
    Ok(())
}

/// LiveKit webhook receiver: verify, log, count, answer 200. Nothing else.
///
/// The body is taken as raw bytes because the signature covers its exact bytes
/// and LiveKit sends `Content-Type: application/webhook+json`, which the `Json`
/// extractor would refuse. Anything that fails verification is a 401; only a
/// correctly signed body we cannot decode is a 400 (LiveKit does not retry 4xx).
///
/// Any future consumer must deduplicate on `event.id`: LiveKit retries failed
/// deliveries, and a captured request verifies again until its JWT expires.
async fn sfu_webhook(
    State(config): State<ConfigHandle>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    // Read per request, like the alert token: the credentials can change
    // without a restart.
    let cfg = config.load();
    let (key, secret) = (
        cfg.sfu.livekit_api_key.as_str(),
        cfg.sfu.livekit_api_secret.as_str(),
    );
    if key.is_empty() || secret.is_empty() {
        // Never verify against an empty secret: a token signed with "" would pass.
        SFU_WEBHOOK_REJECTED_TOTAL
            .with_label_values(&["not_configured"])
            .inc();
        tracing::warn!(
            "LiveKit webhook: MM_SFU_LIVEKIT_API_KEY / MM_SFU_LIVEKIT_API_SECRET not set; \
             cannot verify, rejecting"
        );
        return Err(MMError::api(
            ErrorCode::SfuUnavailable,
            "LiveKit webhook verification is not configured",
        )
        .into());
    }

    // LiveKit sends the bare JWT; tolerate a `Bearer ` prefix as well.
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.strip_prefix("Bearer ").unwrap_or(v));

    let (reason, why) = match parse_webhook(&body, token, key, secret) {
        Ok(event) => {
            SFU_WEBHOOK_EVENTS_TOTAL
                .with_label_values(&[event.event.as_str()])
                .inc();
            log_webhook_event(&event);
            return Ok(StatusCode::OK);
        }
        Err(e @ WebhookParseError::InvalidBody(_)) => {
            SFU_WEBHOOK_REJECTED_TOTAL
                .with_label_values(&["undecodable"])
                .inc();
            tracing::warn!(error = %e, "LiveKit webhook: signed but undecodable body");
            return Err(MMError::api(ErrorCode::WebhookInvalid, "undecodable webhook body").into());
        }
        Err(WebhookParseError::MissingAuth) => ("missing_auth", None),
        Err(WebhookParseError::InvalidSignature(why)) => ("invalid_signature", Some(why)),
    };
    SFU_WEBHOOK_REJECTED_TOTAL
        .with_label_values(&[reason])
        .inc();
    // The peer address, not X-Forwarded-For: any direct caller can set that.
    let peer = peer.map_or_else(
        || "unknown".to_owned(),
        |Extension(ConnectInfo(a))| a.ip().to_string(),
    );
    match why {
        // `why` is one of parse_webhook's fixed words, never caller text.
        Some(why) => tracing::warn!(%peer, reason, why, "LiveKit webhook: request rejected"),
        // LiveKit always signs, so this was not LiveKit; the counter is enough.
        None => tracing::debug!(%peer, reason, "LiveKit webhook: request rejected"),
    }
    Err(MMError::api(ErrorCode::InvalidToken, "invalid LiveKit webhook signature").into())
}

/// Production LiveKit also carries MatrixRTC calls, so room, participant
/// (including aborted connections) and track events arrive for every call join
/// and leave; they stay at debug (the counter still sees them). Egress outcomes and event types we do not know are
/// what this receiver exists to surface.
fn log_webhook_event(event: &WebhookEvent) {
    let room = event.room.as_ref().map_or("", |r| r.name.as_str());
    match &event.event {
        WebhookEventType::EgressStarted
        | WebhookEventType::EgressUpdated
        | WebhookEventType::EgressEnded => tracing::info!(
            event = event.event.as_str(),
            id = %event.id,
            room,
            egress_id = event.egress_id.as_deref().unwrap_or(""),
            egress_status = event.egress_status.as_deref().unwrap_or(""),
            egress_error = event.egress_error.as_deref().unwrap_or(""),
            "LiveKit webhook"
        ),
        WebhookEventType::IngressStarted | WebhookEventType::IngressEnded => tracing::info!(
            event = event.event.as_str(),
            id = %event.id,
            room,
            "LiveKit webhook"
        ),
        WebhookEventType::Unknown(name) => tracing::info!(
            event = %name,
            id = %event.id,
            room,
            "LiveKit webhook: unrecognised event type"
        ),
        _ => tracing::debug!(
            event = event.event.as_str(),
            id = %event.id,
            room,
            participant = event.participant.as_ref().map_or("", |p| p.identity.as_str()),
            "LiveKit webhook"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const TOKEN: &str = "4f1c0e9a7b2d6e8f3a5c9b1d0e7f2a4c6b8d0e1f3a5c7b9d";
    /// The Docker bridge address Alertmanager posts from.
    const DOCKER_PEER: &str = "172.18.0.7:41234";
    const ALERT: &str = r#"{"status":"firing","alerts":[{"status":"firing","labels":{"alertname":"MmCoreDown","severity":"critical"},"annotations":{"summary":"mm-core is down"}}]}"#;

    /// The real route over a config with no alert room, so an accepted alert is
    /// only logged — nothing leaves the process.
    fn app(token: &str) -> (Router, ConfigHandle) {
        let mut c = Config::default();
        c.server.alert_webhook_token = token.into();
        let handle = ConfigHandle::new(c);
        (routes(handle.clone()), handle)
    }

    fn alert(
        authorization: Option<&str>,
        peer: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Request<Body> {
        alert_with_body(authorization, peer, headers, ALERT)
    }

    fn alert_with_body(
        authorization: Option<&str>,
        peer: Option<&str>,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Request<Body> {
        let mut b = Request::post("/alert-webhook").header("content-type", "application/json");
        if let Some(a) = authorization {
            b = b.header("authorization", a);
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::from(body.to_owned())).unwrap();
        if let Some(p) = peer {
            req.extensions_mut()
                .insert(ConnectInfo(p.parse::<SocketAddr>().unwrap()));
        }
        req
    }

    async fn status(app: &Router, req: Request<Body>) -> StatusCode {
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn token_set_rejects_a_request_without_one() {
        let (app, _) = app(TOKEN);
        assert_eq!(
            status(&app, alert(None, Some(DOCKER_PEER), &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn token_set_rejects_a_wrong_token() {
        let (app, _) = app(TOKEN);
        let wrong = format!("Bearer {}", TOKEN.replace('4', "5"));
        assert_eq!(
            status(&app, alert(Some(&wrong), Some(DOCKER_PEER), &[])).await,
            StatusCode::UNAUTHORIZED
        );
        // A prefix of the real token is a different token.
        let prefix = format!("Bearer {}", &TOKEN[..16]);
        assert_eq!(
            status(&app, alert(Some(&prefix), Some(DOCKER_PEER), &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn token_set_rejects_the_right_token_in_another_scheme() {
        let (app, _) = app(TOKEN);
        let basic = format!("Basic {TOKEN}");
        assert_eq!(
            status(&app, alert(Some(&basic), Some(DOCKER_PEER), &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn token_set_accepts_the_right_token() {
        let (app, _) = app(TOKEN);
        let bearer = format!("Bearer {TOKEN}");
        assert_eq!(
            status(&app, alert(Some(&bearer), Some(DOCKER_PEER), &[])).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn token_set_the_token_alone_decides() {
        // With a token configured, where the request came from no longer matters
        // either way: a proxied caller with the token is in, a docker-network
        // caller without it is out.
        let (app, _) = app(TOKEN);
        let bearer = format!("Bearer {TOKEN}");
        let via_proxy = [("x-forwarded-for", "203.0.113.9")];
        assert_eq!(
            status(&app, alert(Some(&bearer), Some("10.0.3.2:443"), &via_proxy)).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&app, alert(Some(&bearer), None, &[])).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&app, alert(None, Some("127.0.0.1:5000"), &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_rejected_caller_gets_401_before_its_body_is_parsed() {
        let (app, _) = app(TOKEN);
        let req = alert_with_body(None, Some(DOCKER_PEER), &[], "{not json");
        assert_eq!(status(&app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_rotated_token_applies_without_a_restart() {
        let (app, handle) = app(TOKEN);
        let mut c = (*handle.load()).clone();
        c.server.alert_webhook_token = "a-new-token-0123456789abcdef0123456789".into();
        handle.store(c);
        let old = format!("Bearer {TOKEN}");
        assert_eq!(
            status(&app, alert(Some(&old), Some(DOCKER_PEER), &[])).await,
            StatusCode::UNAUTHORIZED
        );
        let new = "Bearer a-new-token-0123456789abcdef0123456789";
        assert_eq!(
            status(&app, alert(Some(new), Some(DOCKER_PEER), &[])).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn no_token_accepts_a_direct_docker_network_request() {
        let (app, _) = app("");
        assert_eq!(
            status(&app, alert(None, Some(DOCKER_PEER), &[])).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&app, alert(None, Some("[::ffff:172.18.0.7]:41234"), &[])).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn no_token_rejects_anything_that_came_through_the_proxy() {
        // Traefik itself sits on the docker network, so its peer address is
        // private; the headers it adds are what give it away.
        let (app, _) = app("");
        for header in [
            ("x-forwarded-for", "203.0.113.9"),
            ("x-real-ip", "203.0.113.9"),
            ("forwarded", "for=203.0.113.9"),
        ] {
            assert_eq!(
                status(&app, alert(None, Some("172.18.0.2:55000"), &[header])).await,
                StatusCode::UNAUTHORIZED,
                "{header:?}"
            );
        }
    }

    #[tokio::test]
    async fn no_token_rejects_a_public_peer() {
        // e.g. the client port published through Docker's IPv4 DNAT, which keeps the
        // client's address. (NAT that hides it is why the README says to set a token.)
        let (app, _) = app("");
        assert_eq!(
            status(&app, alert(None, Some("203.0.113.9:40000"), &[])).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, alert(None, Some("[2001:db8::1]:40000"), &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn no_token_and_no_peer_address_fails_closed() {
        let (app, _) = app("");
        assert_eq!(
            status(&app, alert(None, None, &[])).await,
            StatusCode::UNAUTHORIZED
        );
    }

    // --- LiveKit webhook -------------------------------------------------

    const LK_KEY: &str = "lk-test-key";
    const LK_SECRET: &str = "lk-test-secret-0123456789abcdef0123";
    const LK_EVENT: &str = r#"{"event":"egress_ended","egressInfo":{"egressId":"EG_1","roomName":"stream-1","status":"EGRESS_COMPLETE"},"id":"EV_1","createdAt":"1700000000"}"#;

    /// The real routes over a config holding LiveKit credentials and, when given,
    /// an alert token — which must make no difference to this route.
    fn lk_app(key: &str, secret: &str, alert_token: &str) -> Router {
        let mut c = Config::default();
        c.sfu.livekit_api_key = key.into();
        c.sfu.livekit_api_secret = secret.into();
        c.server.alert_webhook_token = alert_token.into();
        routes(ConfigHandle::new(c))
    }

    fn body_sha256(body: &str) -> String {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body.as_bytes()))
    }

    /// What LiveKit sends: a JWT issued under the API key whose sha256 claim is
    /// the hash of the body.
    fn lk_sign(body: &str, key: &str, secret: &str) -> String {
        livekit_api::access_token::AccessToken::with_api_key(key, secret)
            .with_sha256(&body_sha256(body))
            .to_jwt()
            .unwrap()
    }

    /// LiveKit posts the bare JWT as `Authorization`, with its own content type
    /// (which axum's `Json` extractor would refuse).
    fn lk_webhook(authorization: Option<&str>, body: &str) -> Request<Body> {
        let mut b =
            Request::post("/v1/sfu/webhook").header("content-type", "application/webhook+json");
        if let Some(a) = authorization {
            b = b.header("authorization", a);
        }
        b.body(Body::from(body.to_owned())).unwrap()
    }

    #[tokio::test]
    async fn lk_webhook_without_a_signature_is_401() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        assert_eq!(
            status(&app, lk_webhook(None, LK_EVENT)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_signed_with_another_secret_is_401() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, "some-other-secret-0123456789abcdef");
        assert_eq!(
            status(&app, lk_webhook(Some(&token), LK_EVENT)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_issued_under_another_key_is_401() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, "another-key", LK_SECRET);
        assert_eq!(
            status(&app, lk_webhook(Some(&token), LK_EVENT)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_signature_for_another_body_is_401() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        let tampered = LK_EVENT.replace("EGRESS_COMPLETE", "EGRESS_FAILED");
        assert_eq!(
            status(&app, lk_webhook(Some(&token), &tampered)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_refuses_a_client_join_token() {
        // Viewers and hosts hold LiveKit join tokens signed with the same key
        // and secret. They carry no sha256 claim, so one must never pass as a
        // webhook signature.
        use livekit_api::access_token::{AccessToken, VideoGrants};
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let join = AccessToken::with_api_key(LK_KEY, LK_SECRET)
            .with_identity("@viewer:example.org")
            .with_grants(VideoGrants {
                room_join: true,
                room: "stream-1".into(),
                ..Default::default()
            })
            .to_jwt()
            .unwrap();
        assert_eq!(
            status(&app, lk_webhook(Some(&join), LK_EVENT)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_correctly_signed_is_200() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        assert_eq!(
            status(&app, lk_webhook(Some(&token), LK_EVENT)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn lk_webhook_works_with_and_without_a_peer_address() {
        // The real listener attaches the peer address (it is logged on refusal).
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        let mut req = lk_webhook(Some(&token), LK_EVENT);
        req.extensions_mut()
            .insert(ConnectInfo(DOCKER_PEER.parse::<SocketAddr>().unwrap()));
        assert_eq!(status(&app, req).await, StatusCode::OK);
        let mut unsigned = lk_webhook(None, LK_EVENT);
        unsigned
            .extensions_mut()
            .insert(ConnectInfo(DOCKER_PEER.parse::<SocketAddr>().unwrap()));
        assert_eq!(status(&app, unsigned).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn lk_webhook_accepts_a_bearer_prefixed_token() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let bearer = format!("Bearer {}", lk_sign(LK_EVENT, LK_KEY, LK_SECRET));
        assert_eq!(
            status(&app, lk_webhook(Some(&bearer), LK_EVENT)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn lk_webhook_is_not_behind_the_alert_token() {
        // LiveKit's Authorization header carries its own JWT, so the alert
        // webhook's bearer check must not apply here — in either direction.
        let app = lk_app(LK_KEY, LK_SECRET, TOKEN);
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        assert_eq!(
            status(&app, lk_webhook(Some(&token), LK_EVENT)).await,
            StatusCode::OK
        );
        let alert_bearer = format!("Bearer {TOKEN}");
        assert_eq!(
            status(&app, lk_webhook(Some(&alert_bearer), LK_EVENT)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn lk_webhook_without_credentials_is_503_and_never_verifies() {
        // An HMAC check against an empty secret would accept a token anyone can
        // sign with "". Without both key and secret nothing is verified at all.
        let now = chrono::Utc::now().timestamp();
        let claims = serde_json::json!({
            "iss": LK_KEY,
            "sha256": body_sha256(LK_EVENT),
            "nbf": now - 10,
            "exp": now + 300,
        });
        let forged = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(b""),
        )
        .unwrap();

        let no_secret = lk_app(LK_KEY, "", "");
        assert_eq!(
            status(&no_secret, lk_webhook(Some(&forged), LK_EVENT)).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let no_key = lk_app("", LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        assert_eq!(
            status(&no_key, lk_webhook(Some(&token), LK_EVENT)).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn lk_webhook_signed_but_undecodable_is_400() {
        let app = lk_app(LK_KEY, LK_SECRET, "");
        let body = r#"{"event": not json"#;
        let token = lk_sign(body, LK_KEY, LK_SECRET);
        assert_eq!(
            status(&app, lk_webhook(Some(&token), body)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn lk_webhook_outcomes_are_counted() {
        use mm_core::metrics_global::{SFU_WEBHOOK_EVENTS_TOTAL, SFU_WEBHOOK_REJECTED_TOTAL};
        // Other tests touch the same process-wide counters concurrently, but
        // counters only grow, so "went up" is a safe assertion.
        let accepted = SFU_WEBHOOK_EVENTS_TOTAL.with_label_values(&["egress_ended"]);
        let rejected = SFU_WEBHOOK_REJECTED_TOTAL.with_label_values(&["missing_auth"]);
        let (accepted_before, rejected_before) = (accepted.get(), rejected.get());

        let app = lk_app(LK_KEY, LK_SECRET, "");
        let token = lk_sign(LK_EVENT, LK_KEY, LK_SECRET);
        status(&app, lk_webhook(Some(&token), LK_EVENT)).await;
        status(&app, lk_webhook(None, LK_EVENT)).await;

        assert!(accepted.get() > accepted_before);
        assert!(rejected.get() > rejected_before);
    }

    #[test]
    fn private_peers() {
        for ip in [
            "172.18.0.7",
            "10.0.0.1",
            "192.168.1.20",
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fd12:3456::7",
            "fe80::1",
            "::ffff:10.1.2.3",
        ] {
            assert!(
                is_private_peer(ip.parse().unwrap()),
                "{ip} should count as private"
            );
        }
        for ip in [
            "203.0.113.9",
            "8.8.8.8",
            "100.64.0.1",
            "2001:db8::1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                !is_private_peer(ip.parse().unwrap()),
                "{ip} should not count as private"
            );
        }
    }

    // --- Ingest end decision --------------------------------------------

    #[test]
    fn ingest_end_decision_ends_only_live_whip_streams() {
        assert_eq!(
            ingest_end_decision("active", false, Some("whip")),
            IngestEndDecision::End
        );
        // App-published (no source) and any other source are refused.
        assert_eq!(
            ingest_end_decision("active", false, None),
            IngestEndDecision::RefuseNonIngest
        );
        assert_eq!(
            ingest_end_decision("active", false, Some("app")),
            IngestEndDecision::RefuseNonIngest
        );
        // Already ended is idempotent, whatever the source.
        assert_eq!(
            ingest_end_decision("ended", true, Some("whip")),
            IngestEndDecision::AlreadyEnded
        );
        assert_eq!(
            ingest_end_decision("ended", true, None),
            IngestEndDecision::AlreadyEnded
        );
        assert_eq!(
            ingest_end_decision("active", true, Some("whip")),
            IngestEndDecision::AlreadyEnded
        );
    }
}
