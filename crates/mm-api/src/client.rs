use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
};
use utoipa_axum::{router::OpenApiRouter, routes};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

use mm_core::auth::{issue_session_token, refresh_session_token};
use mm_core::cache::TokenCache;
use mm_core::error::{ErrorCode, ErrorResponse, MMError};
use mm_core::fleet::transcode::{TranscodeOptIn, TranscodeOverride};
use mm_core::types::{ParticipantId, ParticipantRole, PauseReason, RoomId, StreamId};
use mm_db::captions_db::{CaptionOverride, CaptionOverrideRefused, CaptionsOptIn};
use mm_db::models::{Recording, RecordingStatus};
use mm_db::moderation_db::ShutOut;
use mm_db::transcode_db::OverrideRefused;

use mm_core::e2ee::{E2eeKey, E2eeStreamInfo};
use mm_sfu::LocalRecordingRequest;
use mm_matrix::events::{self, E2eeKeyEvent, StreamEventContent, StreamVideoConfig};
use mm_sfu::{
    CreateRoomRequest, EgressInfo, EgressS3Config, EgressStatus, HlsEgressRequest, ParticipantInfo,
    ParticipantPermissions, SfuAdapter, SfuMediaConfig, VideoResolution,
};

use crate::error::ApiError;
use crate::google_play::{FromGooglePlay, require_link_sale};
use crate::middleware::{AdminAuth, AuthUser};
use crate::rate_limit::{AD_REQUESTS_PER_MINUTE, SignupRateLimiter};
use crate::recording_format;
use crate::recording_links::RecordingLinks;
use crate::recording_start::{
    RecordingStart, StartFailure, TIER_NOW, begin_row, recording_min_tier, recording_part,
};
use crate::seats::{TakenSeat, take_viewer_seat};
use crate::state::SharedState;

// ---------------------------------------------------------------------------
// Shared state for auth handlers (legacy, kept for auth endpoints)
// ---------------------------------------------------------------------------

/// Shared state needed by the auth handlers, and the limit `get_recording` keeps.
///
/// Passed to routes via `axum::Extension<Arc<ClientState>>`.
pub struct ClientState {
    /// The HS256 JWT signing key.
    pub jwt_signing_key: String,
    /// Homeserver client for OpenID validation.
    pub homeserver_client: mm_matrix::client::HomeserverClient,
    /// Token validation cache (SHA-256(token) -> user_id).
    pub token_cache: TokenCache,
    /// Federated token validation cache (SHA-256(token) -> user_id).
    ///
    /// Separate from `token_cache` because federated validations use a
    /// longer TTL (see `FederationConfig::validation_cache_ttl_secs`).
    pub federated_token_cache: TokenCache,
    /// Ads per person that come with recordings. Not shared with `GET /streams/{id}/ad-decision`:
    /// looking through recordings must not cost a creator the ads of a live stream.
    recording_ads: SignupRateLimiter,
}

// ---------------------------------------------------------------------------
// Request / Response types
// ---------------------------------------------------------------------------

/// OpenID token body as issued by the Matrix client SDK.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct OpenIdToken {
    pub access_token: String,
    pub token_type: String,
    pub matrix_server_name: String,
    pub expires_in: u64,
}

/// Request body for `POST /auth/token`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AuthTokenRequest {
    pub openid_token: OpenIdToken,
}

/// Response body for `POST /auth/token` and `POST /auth/refresh`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AuthTokenResponse {
    pub mm_token: String,
    pub refresh_token: String,
    pub user_id: String,
    pub expires_in: u64,
    /// Which Matrix event names this server reads and writes (ADR-0011).
    /// Clients write their own events (`feed.post`, account data) under
    /// `write`, and recognise events under every namespace in `read`. Always
    /// sent by this server, but absent from servers that predate it, so not
    /// required in the contract.
    #[schema(required = false)]
    pub event_namespaces: crate::event_namespaces::EventNamespaces,
}

/// Request body for `POST /auth/refresh`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AuthRefreshRequest {
    pub refresh_token: String,
}

/// Request body for `POST /streams`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateStreamRequest {
    /// Matrix room ID where the stream is hosted.
    pub room_id: String,
    /// Media type: "audio", "video", or "screen".
    pub media_type: String,
    /// Optional stream title.
    pub title: Option<String>,
    /// Enable E2EE for this stream.
    #[serde(default)]
    pub e2ee: bool,
    /// Minimum subscription tier required to view (0 = open).
    /// If omitted, the creator's `default_stream_min_tier` is used.
    pub min_tier: Option<i32>,
    /// Per-content tier gate persisted on the stream row (V026).
    /// `None` = free (no behavior change); `Some(n)` = requires an
    /// active subscription at level >= n. Enforcement lands in a later
    /// stage; for now this value is persisted and echoed back on read.
    pub min_tier_level: Option<i32>,
    /// Discovery category (V069). `None` keeps the creator default.
    #[serde(default)]
    pub category_id: Option<uuid::Uuid>,
    /// Discovery tags (V069), normalised server-side, at most 5.
    #[serde(default)]
    pub tags: Vec<String>,
    /// BCP-47 language tag (V069).
    #[serde(default)]
    pub language: Option<String>,
    /// Content rating (V069): `"general"` or `"mature"`. `None` keeps
    /// the creator default. Cannot override a moderator-forced rating.
    #[serde(default)]
    pub content_rating: Option<String>,
    /// Discoverability switch (V070). `None` or `true` = listed: in a listed
    /// channel the stream reaches search, trending and the directory. `false`
    /// = unlisted: it is never catalogued; room members still see and join it.
    #[serde(default)]
    pub discoverable: Option<bool>,
    /// "Allow Lightning tips" (V079). `None` or `true` = viewers may tip with
    /// Lightning. `false` = `POST /donations` refuses Lightning for this stream
    /// (card tips are not affected). Fixed at go-live.
    #[serde(default)]
    pub allow_lightning_tips: Option<bool>,
}

/// Response for `POST /streams`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CreateStreamResponse {
    pub stream_id: String,
    pub sfu_url: String,
    pub sfu_token: String,
    pub state_event_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<mm_core::e2ee::E2eeStreamInfo>,
    /// mm-switch HTTP base URL. When present, the host SHOULD publish camera
    /// media directly to mm-switch via `POST {switch_url}/api/publish/offer`
    /// with `id = switch_source_id`. LiveKit is still connected for recording
    /// but viewers consume from mm-switch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_url: Option<String>,
    /// The source id the host should publish as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_source_id: Option<String>,
    /// HMAC-signed publisher token for mm-switch authentication.
    /// Present only when both `switch_url` and `MM_SWITCH_AUTH_SECRET` are configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_publisher_token: Option<String>,
}

/// Response for `GET /streams/{id}`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StreamResponse {
    pub id: String,
    pub room_id: i64,
    pub host_user_id: String,
    pub media_type: String,
    pub title: Option<String>,
    pub status: String,
    pub participant_count: i32,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// STARTED stream state-event id; clients anchor the stream-comments
    /// thread on this. The legacy `com.matrixmedia.stream` event while the
    /// legacy contract is active, `dev.matrixmedia.stream` after (ADR-0011).
    /// None for legacy streams.
    pub state_event_id: Option<String>,
    /// Per-content tier gate (V026). `None` = free; `Some(n)` = requires
    /// an active subscription at level >= n. Clients use this to show a
    /// paywall before connecting.
    pub min_tier_level: Option<i32>,
    /// Anonymous share-link Lightning price in sats (V059). `None` = no
    /// anonymous paywall; `Some(n)` = a share-link viewer must settle an
    /// n-sat invoice before `public-join` admits them. Member viewers
    /// are unaffected. Clients show the paywall sheet from this.
    pub paywall_price_sats: Option<i64>,
    /// Discovery category (V069).
    pub category_id: Option<uuid::Uuid>,
    /// Discovery tags (V069).
    pub tags: Vec<String>,
    /// BCP-47 language tag (V069).
    pub language: Option<String>,
    /// Content rating (V069): `"general"` or `"mature"`.
    pub content_rating: String,
    /// Discoverability switch (V070): `false` = unlisted (never in search,
    /// trending or the directory). Set at go-live or with `PATCH /streams/{id}`.
    pub discoverable: bool,
    /// Whether viewers may tip this stream with Lightning (V079). `false` =
    /// the host turned it off at go-live: clients hide the Lightning option.
    pub allow_lightning_tips: bool,
    /// Whether a TV can show this live stream (`docs/watch-on-tv.md`): `"live"` when it can,
    /// `"none"` when not. Absent while this server does not know yet, and when watching on a TV
    /// is switched off. Only the routes that read a stream have it, not those that change one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tv_way: Option<&'static str>,
    /// Whether the broadcast is paused (the stream stays `active`; no media flows).
    pub paused: bool,
    /// When the pause began (RFC 3339). `None` while not paused.
    pub paused_since: Option<String>,
    /// Why it is paused: `host` or `publisher_gone`. `None` while not paused.
    pub pause_reason: Option<String>,
}

/// Response for `POST /streams/{id}/join`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct JoinStreamResponse {
    pub sfu_url: String,
    pub sfu_token: String,
    pub participant_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<mm_core::e2ee::E2eeStreamInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_source_id: Option<String>,
    /// Server-assigned viewer id. SDK MUST use this exact value as `id` when
    /// calling `POST {switch_url}/api/viewers/offer`. mm-core uses the same
    /// id to route server-side operations (ad switching, etc.) to this viewer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_viewer_id: Option<String>,
    /// HMAC-signed viewer token for mm-switch authentication.
    /// Present only when both `switch_url` and `MM_SWITCH_AUTH_SECRET` are configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_viewer_token: Option<String>,
}

/// Response for `POST /streams/{id}/rotate-key`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RotateKeyResponse {
    pub stream_id: String,
    pub e2ee: mm_core::e2ee::E2eeStreamInfo,
}

/// Response for `POST /streams/{id}/leave` and `POST /streams/{id}/end`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OkResponse {
    pub ok: bool,
}

/// Response for `GET /streams/{id}/participants`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ParticipantsResponse {
    pub participants: Vec<ParticipantEntry>,
}

/// A single participant entry.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ParticipantEntry {
    pub id: String,
    /// Matrix user ID. A share-link guest has none and is shown as `guest-` and eight
    /// characters, a different label for each guest.
    pub user_id: String,
    pub role: String,
    pub joined_at: String,
}

/// Response for `GET /rooms/{room_id}/streams`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RoomStreamsResponse {
    pub streams: Vec<StreamResponse>,
}

/// Query parameters for list endpoints with keyset pagination.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PaginationParams {
    /// Maximum number of items to return (default 20, max 100).
    pub limit: Option<i64>,
    /// Only return items older than this id (keyset pagination).
    pub before_id: Option<String>,
}

/// Public representation of a recording for client API consumers.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RecordingResponse {
    pub id: String,
    pub stream_id: String,
    pub host_user_id: String,
    pub media_type: String,
    pub title: Option<String>,
    pub status: String,
    pub duration_ms: Option<i64>,
    pub size_bytes: Option<i64>,
    /// Preferred playback URL: signed CDN URL if available, otherwise
    /// the raw MXC URL, otherwise the server's own file, otherwise `None`.
    /// The server's own file is WebM, or the MP4 for a broadcast that came
    /// as H.264, as from OBS: such a recording is `processing` until the MP4
    /// is there. A link to the server's own file ends after 12 to 13 hours, as do
    /// `mp4_url` and `caption_urls`: use it as it is, query part included,
    /// and ask again for a new one instead of storing it.
    pub playback_url: Option<String>,
    pub mxc_url: Option<String>,
    /// Poster frame URL extracted at finalise time (`-ss 3s` then a
    /// 0.5s fallback). Only present for `local` storage with status
    /// `ready` and a `.webm` file (mm-switch path); LiveKit egress
    /// MP4s don't get a thumbnail right now. Unlike the playable URLs this
    /// link does not end. Never derive it from `playback_url`.
    pub thumbnail_url: Option<String>,
    /// H.264/AAC faststart MP4 rendition transcoded by mm-switch at
    /// finalise (V030). Present only when the transcode is ready;
    /// clients should prefer it over `playback_url` for native
    /// players (AVPlayer / ExoPlayer / <video>) and fall back to
    /// `playback_url` when absent.
    pub mp4_url: Option<String>,
    /// Caption track URLs by language code (`{ "en": ".../rec_x.en.vtt" }`).
    /// One entry per `ready` track row (`mm_recording_captions`, V057) with
    /// a non-null storage key — a listed language always has a servable
    /// `.vtt` sidecar on nginx's `/_mm/recordings/` route (`text/vtt`),
    /// mirroring the `mp4_url` gating (never hand out a URL that 404s).
    /// Empty when the recording is not `ready`, is not `local`, or has no
    /// tracks yet. Render as `<track kind="subtitles">` (web), AVPlayer
    /// sidecars (iOS), or `SingleSampleMediaSource` (Android).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub caption_urls: BTreeMap<String, String>,
    /// Per-language summaries (`{ "en": "..." }`), from `summary_text` on
    /// the same V057 rows. Empty until the post-finalise summary step writes
    /// them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub summaries: BTreeMap<String, String>,
    /// Source-language summary convenience: the `"en"` entry of `summaries`
    /// when present, else the first language alphabetically. Clients that
    /// render one summary (web, dashboard, mobile) read this; clients with
    /// a language picker read `summaries`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub created_at: String,
    /// Per-content tier gate (V026). `None` = free; `Some(n)` = requires
    /// an active subscription at level >= n. Set when the recording starts,
    /// to the strictest of the stream's tier, the stream's gate and the
    /// creator's default for recordings; a gate on the recording itself
    /// replaces it. Clients use this to show a paywall before playback.
    pub min_tier_level: Option<i32>,
    /// Anonymous share-link Lightning price in sats (V059). `None` = no
    /// anonymous paywall; `Some(n)` = a share-link viewer must settle an
    /// n-sat invoice before the playable URLs are served (until then
    /// `public-view` withholds them). Member viewers are unaffected.
    pub paywall_price_sats: Option<i64>,
    /// Ad policy for VoD playback (pre-roll, mid-rolls, post-roll).
    /// `None` when advertising is disabled or viewer has ad-free perk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ad_policy: Option<serde_json::Value>,
}

impl RecordingResponse {
    /// `links` signs the playable URLs, so call this only for a viewer who passed the access
    /// check, or strip them again with [`Self::withhold_url`].
    pub fn from_recording(r: Recording, links: &RecordingLinks) -> Self {
        let served = r.storage_backend == "local" && r.status == "ready";
        // Prefer cdn_url, then mxc_url, then the local file
        // (/data/recordings/abc.webm → /_mm/recordings/abc.webm?exp=..&sig=..).
        let playback_url = r
            .cdn_url
            .clone()
            .or_else(|| r.mxc_url.clone())
            .or_else(|| served.then(|| links.signed(&recording_format::playable_key(&r)?)).flatten());
        // The poster frame lies next to the recording as {stem}.jpg. mm-switch's
        // WebMRecorder.Finalise writes it (best-effort ffmpeg). Its link is not signed.
        let stem = r
            .storage_key
            .strip_suffix(".webm")
            .or_else(|| r.storage_key.strip_suffix(".mp4"))
            .unwrap_or(&r.storage_key);
        let thumbnail_url = served.then(|| links.picture(&format!("{stem}.jpg"))).flatten();
        // MP4 rendition: gated on mp4_status so we never hand out a URL that 404s.
        let mp4_url = (served && r.mp4_status == "ready")
            .then(|| links.signed(&format!("{stem}.mp4")))
            .flatten();
        let status = recording_format::shown_status(&r).to_owned();
        Self {
            id: r.id,
            stream_id: r.stream_id,
            host_user_id: r.host_user_id,
            media_type: r.media_type,
            title: r.title,
            status,
            duration_ms: r.duration_ms,
            size_bytes: r.size_bytes,
            playback_url,
            mxc_url: r.mxc_url,
            thumbnail_url,
            mp4_url,
            // Caption tracks + summaries load separately (async): attach
            // with `with_captions` once the ready tracks are fetched.
            caption_urls: BTreeMap::new(),
            summaries: BTreeMap::new(),
            summary: None,
            created_at: r.created_at.to_rfc3339(),
            min_tier_level: r.min_tier_level,
            paywall_price_sats: r.paywall_price_sats,
            ad_policy: None,
        }
    }

    /// Attach ready caption tracks and per-language summaries to this
    /// response.
    ///
    /// `tracks` must come from `Database::get_ready_caption_tracks` (ready
    /// rows with a storage key only). Caption URLs ride the same static
    /// route as the other rendition siblings and are gated the same way:
    /// only for `local` recordings whose status is `ready` — never a URL
    /// that 404s. Summaries attach whenever present. Without tracks the
    /// response keeps the empty maps from [`Self::from_recording`].
    pub fn with_captions(
        mut self,
        recording: &Recording,
        links: &RecordingLinks,
        tracks: &[mm_db::models::CaptionTrack],
    ) -> Self {
        if recording.storage_backend == "local" && recording.status == "ready" {
            self.caption_urls =
                crate::caption_tracker::caption_urls_for(links, &recording.id, tracks);
        }
        for t in tracks.iter().filter(|t| t.recording_id == recording.id) {
            if let Some(s) = t.summary_text.as_deref().filter(|s| !s.is_empty()) {
                self.summaries
                    .entry(t.lang.clone())
                    .or_insert_with(|| s.to_string());
            }
        }
        self.summary = self
            .summaries
            .get("en")
            .or_else(|| self.summaries.values().next())
            .cloned();
        self
    }

    /// Attach ad policy from the decision engine for VoD playback.
    fn with_ad_policy(mut self, ad_policy: Option<serde_json::Value>) -> Self {
        self.ad_policy = ad_policy;
        self
    }

    /// Strip the playable URLs for a viewer who is not entitled to this
    /// recording. The row is otherwise preserved — `min_tier_level`, title,
    /// thumbnail, and duration stay — so clients render a paywall tile and the
    /// viewer can subscribe, while the server withholds the media URL itself.
    /// Used by the list endpoint, which (unlike the single-recording GET) must
    /// not 403 the whole request just because one row is gated.
    fn withhold_url(mut self) -> Self {
        self.playback_url = None;
        self.mxc_url = None;
        self.mp4_url = None;
        // Captions are content, not metadata: a viewer who may not watch
        // the recording gets no subtitle URLs or summaries either.
        self.caption_urls.clear();
        self.summaries.clear();
        self.summary = None;
        self
    }
}

/// Response for `GET /rooms/{room_id}/recordings`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RecordingsResponse {
    pub recordings: Vec<RecordingResponse>,
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// Build client API routes.
pub fn routes(state: SharedState) -> Router {
    // Build a ClientState from the shared state for legacy auth handlers.
    // The federated cache uses the longer TTL configured for federation.
    let cfg = state.config();
    let fed_ttl = cfg.federation.validation_cache_ttl_secs.max(1);
    let client_state = Arc::new(ClientState {
        jwt_signing_key: cfg.jwt_signing_key.clone(),
        homeserver_client: state.hs_client.clone(),
        token_cache: TokenCache::default(),
        federated_token_cache: TokenCache::new(10_000, fed_ttl),
        recording_ads: SignupRateLimiter::per_minute(AD_REQUESTS_PER_MINUTE),
    });

    let (router, _openapi) = api_router().split_for_parts();
    router
        .with_state(state)
        .layer(axum::Extension(client_state))
}

/// All client API handlers, registered once via `routes!`.
///
/// The `#[utoipa::path]` attribute on each handler is the single source of
/// truth for both the axum route and the generated OpenAPI path entry, so
/// the two cannot diverge.
fn api_router() -> OpenApiRouter<SharedState> {
    OpenApiRouter::new()
        .routes(routes!(auth_token))
        .routes(routes!(auth_refresh))
        .routes(routes!(create_stream))
        .routes(routes!(get_stream, update_stream_info))
        .routes(routes!(join_stream))
        .routes(routes!(create_share_grant))
        .routes(routes!(delete_share_grant))
        .routes(routes!(public_join))
        .routes(routes!(crate::seats::public_leave))
        .routes(routes!(public_view_stream))
        .routes(routes!(create_recording_share_grant))
        .routes(routes!(delete_recording_share_grant))
        .routes(routes!(public_view_recording))
        .routes(routes!(put_stream_paywall_price))
        .routes(routes!(create_stream_paywall_invoice))
        .routes(routes!(submit_stream_paywall_proof))
        .routes(routes!(get_stream_paywall_status))
        .routes(routes!(put_recording_paywall_price))
        .routes(routes!(create_recording_paywall_invoice))
        .routes(routes!(submit_recording_paywall_proof))
        .routes(routes!(get_recording_paywall_status))
        .routes(routes!(leave_stream))
        .routes(routes!(end_stream))
        .routes(routes!(resume_stream))
        .routes(routes!(pause_stream))
        .routes(routes!(rotate_stream_key))
        .routes(routes!(list_participants))
        .routes(routes!(get_stream_transcode, put_stream_transcode))
        .routes(routes!(get_stream_captions, put_stream_captions))
        .routes(routes!(rerun_recording_captions))
        // GET/DELETE pairs on the same path share one routes!() call.
        .routes(routes!(start_recording, stop_recording))
        .routes(routes!(list_room_streams))
        .routes(routes!(list_active_mine))
        .routes(routes!(get_credits))
        .routes(routes!(get_turn_credentials))
        .routes(routes!(list_room_recordings))
        .routes(routes!(get_recording, delete_recording))
}

/// OpenAPI fragment for this module.
///
/// Paths are relative to the `/_mm/client/v1` mount; `crate::openapi`
/// nests this fragment under that prefix when assembling the full document.
pub fn openapi_fragment() -> utoipa::openapi::OpenApi {
    api_router().split_for_parts().1
}

// ---------------------------------------------------------------------------
// Auth handlers
// ---------------------------------------------------------------------------

/// POST /auth/token -- Exchange Matrix OpenID for MM JWT.
///
/// 1. Validates the OpenID token against the appropriate homeserver:
///    - If `matrix_server_name` matches the local server, validates against
///      the configured homeserver (local flow).
///    - Otherwise, if federation is enabled AND the remote server is
///      allow-listed, validates against the remote homeserver.
/// 2. Issues an MM session JWT + refresh token.
/// 3. Returns `{ mm_token, refresh_token, user_id, expires_in }`.
#[utoipa::path(
    post,
    path = "/auth/token",
    tag = "auth",
    request_body = AuthTokenRequest,
    responses(
        (status = 200, description = "MM session JWT issued", body = AuthTokenResponse),
        (status = 401, description = "OpenID token rejected by the homeserver", body = ErrorResponse),
    ),
)]
async fn auth_token(
    State(shared): State<SharedState>,
    Extension(state): Extension<Arc<ClientState>>,
    Json(body): Json<AuthTokenRequest>,
) -> Result<Json<AuthTokenResponse>, ApiError> {
    let access_token = body.openid_token.access_token.clone();
    let server_name = body.openid_token.matrix_server_name.clone();
    let cfg = shared.config();
    let local_server = cfg.matrix.server_name.clone();

    let user_id = if server_name == local_server || local_server.is_empty() {
        // Local validation (existing flow). If `local_server` is unset in
        // config, we fall back to the local validator -- matching the v1
        // single-server behaviour.
        let hs = state.homeserver_client.clone();
        state
            .token_cache
            .get_or_validate(&access_token, |tok| async move {
                let info = hs.validate_openid(&tok).await.map_err(|e| {
                    MMError::api(
                        ErrorCode::Forbidden,
                        format!("OpenID validation failed: {e}"),
                    )
                })?;
                Ok(info.sub)
            })
            .await?
    } else {
        // Federated validation.
        let fed_cfg = &cfg.federation;
        if !fed_cfg.enabled {
            shared.metrics.federation_rejections_total.inc();
            return Err(MMError::api(ErrorCode::Forbidden, "federation disabled").into());
        }

        use mm_core::federation::{FederationDecision, check_federation};
        let decision = check_federation(
            &server_name,
            fed_cfg.enabled,
            &fed_cfg.allow_list,
            &fed_cfg.deny_list,
        );

        match decision {
            FederationDecision::Allowed => {
                let hs = state.homeserver_client.clone();
                let server_name_for_fn = server_name.clone();
                let timeout_secs = fed_cfg.validation_timeout_secs;
                // Clone the individual counters (prometheus counters are
                // cheaply cloneable -- they're internally Arc'd).
                let ok_ctr = shared.metrics.federation_validations_total.clone();
                let err_ctr = shared.metrics.federation_validation_errors_total.clone();
                state
                    .federated_token_cache
                    .get_or_validate(&access_token, move |tok| {
                        let server_name_inner = server_name_for_fn.clone();
                        let ok_ctr = ok_ctr.clone();
                        let err_ctr = err_ctr.clone();
                        async move {
                            match hs
                                .validate_openid_federated(&tok, &server_name_inner, timeout_secs)
                                .await
                            {
                                Ok(info) => {
                                    ok_ctr.inc();
                                    Ok(info.sub)
                                }
                                Err(e) => {
                                    err_ctr.inc();
                                    Err(MMError::api(
                                        ErrorCode::Forbidden,
                                        format!("federated OpenID validation failed: {e}"),
                                    ))
                                }
                            }
                        }
                    })
                    .await?
            }
            FederationDecision::Denied(reason) => {
                shared.metrics.federation_rejections_total.inc();
                return Err(MMError::api(ErrorCode::Forbidden, reason).into());
            }
            FederationDecision::Disabled => {
                shared.metrics.federation_rejections_total.inc();
                return Err(MMError::api(ErrorCode::Forbidden, "federation disabled").into());
            }
        }
    };

    // Issue MM session JWT + refresh token.
    let (mm_token, refresh_token) = issue_session_token(&user_id, &state.jwt_signing_key)?;
    let event_namespaces =
        crate::event_namespaces::load(&cfg.matrix, shared.db.as_ref()).await;

    Ok(Json(AuthTokenResponse {
        mm_token,
        refresh_token,
        user_id,
        expires_in: 900,
        event_namespaces,
    }))
}

/// POST /auth/refresh -- Refresh an MM session JWT.
///
/// 1. Validates the refresh token.
/// 2. Issues a new session JWT + refresh token pair.
/// 3. Returns `{ mm_token, refresh_token, user_id, expires_in }`.
#[utoipa::path(
    post,
    path = "/auth/refresh",
    tag = "auth",
    request_body = AuthRefreshRequest,
    responses(
        (status = 200, description = "New MM session JWT issued", body = AuthTokenResponse),
        (status = 401, description = "Invalid or expired refresh token", body = ErrorResponse),
    ),
)]
async fn auth_refresh(
    State(shared): State<SharedState>,
    Extension(state): Extension<Arc<ClientState>>,
    Json(body): Json<AuthRefreshRequest>,
) -> Result<Json<AuthTokenResponse>, ApiError> {
    let (mm_token, new_refresh) =
        refresh_session_token(&body.refresh_token, &state.jwt_signing_key)?;

    // Decode the new session token to extract user_id for the response.
    let claims = mm_core::auth::validate_session_token(&mm_token, &state.jwt_signing_key)?;
    let event_namespaces =
        crate::event_namespaces::load(&shared.config().matrix, shared.db.as_ref()).await;

    Ok(Json(AuthTokenResponse {
        mm_token,
        refresh_token: new_refresh,
        user_id: claims.sub,
        expires_in: 900,
        event_namespaces,
    }))
}

// ---------------------------------------------------------------------------
// Stream handlers
// ---------------------------------------------------------------------------

/// The record half of stream creation, shared by `POST /streams` and the
/// ingest-key resolve path (`internal::resolve_ingest_key`): room row, SFU
/// room, stream row, tier gate, host participant and create metrics. The
/// caller publishes the Matrix side via [`publish_stream_started`] and adds
/// whatever credentials its own flow needs (SFU token, E2EE key, …).
pub(crate) struct CreatedStreamRecord {
    pub stream: mm_db::models::Stream,
    pub sfu_room: mm_sfu::SfuRoom,
    pub has_video: bool,
    /// The bot is not in the room, and for so long the homeserver takes no invitation of it.
    pub bot_refused_for: Option<std::time::Duration>,
}

/// The media path state a stream starting now is fixed in, stored on its row:
/// `fleet.media_path` under `fleet.mode` ([`mm_core::fleet::media_path::effective`]), both
/// read from `cfg`, the live configuration of the request that starts the stream.
pub fn starting_media_path(cfg: &mm_core::config::Config) -> mm_core::config::MediaPath {
    mm_core::fleet::media_path::effective(cfg.fleet.media_path, cfg.fleet.mode)
}

pub(crate) async fn create_stream_record(
    state: &SharedState,
    host_user_id: &mm_core::types::UserId,
    matrix_room_id: &str,
    media_type: &str,
    title: Option<&str>,
    e2ee_requested: bool,
    min_tier: Option<i32>,
    min_tier_level: Option<i32>,
    switches: mm_db::models::StreamSwitches,
) -> Result<CreatedStreamRecord, ApiError> {
    let cfg = state.config();

    // Only a joined member of a real room goes live in it (SEARCH-18). Runs before
    // any Matrix call or write below.
    // The block first: nobody is in a closed channel any more, and "not a member" would not say why.
    crate::channels::refuse_if_blocked(&state.db_pool, Some(matrix_room_id)).await?;
    crate::access::require_joined_room(&cfg, &host_user_id.0, matrix_room_id).await?;

    // Per-room stream-host permission check (no-op when room is in 'open' mode).
    crate::rooms::check_can_host(state, matrix_room_id, &host_user_id.0).await?;

    // Ensure @mmbot is a room member before any Matrix work below.
    let mut bot_refused_for = None;
    if let Err(e) =
        crate::rooms::ensure_bot_in_room(state, &host_user_id.0, matrix_room_id).await
    {
        tracing::warn!(
            room_id = %matrix_room_id,
            user_id = %host_user_id.0,
            error = %e.0,
            "Failed to ensure bot in room (continuing; downstream Matrix sends may 403)"
        );
        bot_refused_for = crate::rooms::invites_refused_for(&e);
    }
    // ADR-0011: write the MM-room marker if it is missing or out of date
    // (best-effort; repairs any room the backfill missed).
    if bot_refused_for.is_none() {
        crate::room_marker::ensure_room_marker_for(state, matrix_room_id).await;
    }

    let room = state
        .db
        .get_or_create_room(&RoomId(matrix_room_id.to_string()))
        .await?;

    // Check no active stream in the room.
    if let Some(active) = state.db.get_active_stream(room.id).await? {
        return Err(MMError::api(
            ErrorCode::StreamActive,
            format!("Room already has active stream: {}", active.id),
        )
        .into());
    }

    // The go-live gate: an account below zero may not start a new stream, and one
    // without a relay-hour of credit starts on the core. It runs after the 409 above,
    // so a host whose stream is already live here still gets the answer apps resume by.
    let relays = match crate::credit_gate::start_decision(state, &cfg, &host_user_id.0).await {
        crate::credit_gate::StartDecision::Refuse => {
            return Err(MMError::api(
                ErrorCode::BalanceTooLow,
                crate::credit_gate::GO_LIVE_REFUSED,
            )
            .into());
        }
        crate::credit_gate::StartDecision::Go { relays } => relays,
    };

    // E2EE feature-flag gating.
    let e2ee_cfg = &cfg.e2ee;
    if e2ee_requested && !e2ee_cfg.enabled {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "E2EE is not enabled on this server",
        )
        .into());
    }
    if e2ee_cfg.required && !e2ee_requested {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "E2EE is required but was not requested",
        )
        .into());
    }

    let video_cfg = &cfg.video;
    let is_video = media_type == "video";
    let is_screen = media_type == "screen";
    let has_video = is_video || is_screen;

    let sfu_media_config = SfuMediaConfig {
        audio_enabled: true,
        video_enabled: is_video,
        screen_share_enabled: is_screen,
        audio_codec: "opus".to_string(),
        max_audio_bitrate: 48_000,
        max_video_bitrate: if has_video {
            Some(video_cfg.max_bitrate)
        } else {
            None
        },
        max_video_resolution: if has_video {
            Some(VideoResolution {
                width: video_cfg.max_resolution_width,
                height: video_cfg.max_resolution_height,
                frame_rate: video_cfg.max_frame_rate,
            })
        } else {
            None
        },
        simulcast_enabled: has_video && video_cfg.simulcast_enabled,
    };

    let sfu_room = state
        .sfu
        .create_room(CreateRoomRequest {
            name: format!("mm-{}", uuid::Uuid::new_v4()),
            max_participants: room.max_participants as u32,
            enable_recording: false,
            media_config: sfu_media_config,
        })
        .await
        .map_err(|e| MMError::Sfu(format!("{e}")))?;

    // The media path state is fixed here, from the live settings at this moment; a later
    // change of `fleet.media_path` (or `fleet.mode`) applies to new streams only. A
    // stream the gate kept off relays is fixed in `core`.
    let media_path = if relays {
        starting_media_path(&cfg)
    } else {
        mm_core::config::MediaPath::Core
    };
    let stream = state
        .db
        .create_stream_with_switches(
            room.id,
            host_user_id,
            title,
            media_type,
            Some(&sfu_room.name),
            min_tier_level,
            media_path.as_str(),
            switches,
        )
        .await?;

    // Apply min-tier gating: explicit value wins; otherwise fall back to the
    // creator's stored default. 0 = open, no gate created. With payments off the
    // gate does not close the live stream, but its recording takes the tier over.
    let effective_min_tier = match min_tier {
        Some(v) if (0..=5).contains(&v) => v,
        Some(_) => 0,
        None => sqlx::query_scalar::<_, i32>(
            "SELECT default_stream_min_tier FROM mm_creator_defaults WHERE creator_user_id = $1",
        )
        .bind(host_user_id.0.as_str())
        .fetch_optional(&state.db_pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(0),
    };
    if effective_min_tier > 0 {
        if let Err(e) = state
            .db
            .create_content_gate("stream", &stream.id, &host_user_id.0, effective_min_tier, 120)
            .await
        {
            tracing::warn!(stream_id = %stream.id, error = %e, "Failed to create content gate");
        }
    }

    state
        .db
        .add_participant(
            &StreamId(stream.id.clone()),
            host_user_id,
            ParticipantRole::Host,
            None,
        )
        .await?;

    state.metrics.streams_created_total.inc();
    state.metrics.streams_active.inc();
    state.metrics.participant_joins_total.inc();
    state.metrics.participant_count.inc();

    // Asked at the beginning as well. But a suspension ends the broadcasts it finds, and while
    // this one was being prepared there was none to find.
    if mm_db::moderation_db::is_user_suspended(&state.db_pool, &host_user_id.0)
        .await
        .unwrap_or(false)
    {
        crate::moderation::actuate_force_stop_stream(state, &stream.id).await?;
        return Err(MMError::api(ErrorCode::Forbidden, "account suspended").into());
    }
    // The same with a channel that is blocked meanwhile.
    if let Err(blocked) = crate::channels::refuse_if_blocked(&state.db_pool, Some(matrix_room_id)).await {
        crate::moderation::actuate_force_stop_stream(state, &stream.id).await?;
        return Err(blocked.into());
    }

    Ok(CreatedStreamRecord {
        stream,
        sfu_room,
        has_video,
        bot_refused_for,
    })
}

/// The Matrix half of stream creation, shared by `POST /streams` and the
/// ingest-key resolve path: the `com.matrixmedia.stream` state event (via
/// the bot) plus the `feed.broadcast.started` timeline event, each persisted
/// on the stream row best-effort. Returns the state-event id ("" on
/// failure, exactly like the original inline flow). `source` marks
/// non-app publishers (`Some("whip")` for ingest); `None` keeps the
/// app-published payload unchanged. With `bot_refused_for` nothing is sent into
/// the channel now: [`crate::late_announcement`] does it when the bot may come.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn publish_stream_started(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    title: Option<&str>,
    media_type: &str,
    has_video: bool,
    e2ee_info: &Option<E2eeStreamInfo>,
    source: Option<&str>,
    bot_refused_for: Option<std::time::Duration>,
) -> String {
    let state_event_id = match bot_refused_for {
        Some(wait) => {
            crate::late_announcement::spawn(state, stream, matrix_room_id, has_video, source, wait);
            String::new()
        }
        None => {
            announce_in_channel(
                state,
                stream,
                matrix_room_id,
                title,
                media_type,
                has_video,
                e2ee_info,
                source,
            )
            .await
        }
    };
    // Go-live follow fan-out (V065): best-effort, spawned so stream
    // creation never waits on followers' rooms.
    crate::follow_rooms::spawn_notify_go_live(state, stream, title.map(str::to_string));
    state_event_id
}

/// The part of [`publish_stream_started`] that needs the bot in the channel: its marker and its
/// feed event, and the lists that take only a channel the bot can read.
#[allow(clippy::too_many_arguments)]
async fn announce_in_channel(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    title: Option<&str>,
    media_type: &str,
    has_video: bool,
    e2ee_info: &Option<E2eeStreamInfo>,
    source: Option<&str>,
) -> String {
    let cfg = state.config();
    let ctx = crate::stream_lifecycle::MarkerContext::from_state(state, &cfg);
    let state_event_id = publish_stream_started_with(
        &ctx,
        &cfg,
        stream,
        matrix_room_id,
        title,
        media_type,
        has_video,
        e2ee_info,
        source,
    )
    .await;
    crate::directory_announce::announce_started(
        state,
        stream,
        matrix_room_id,
        title.map(str::to_string),
    );
    // Public catalogue (V070, C1): live entry for discoverable streams.
    // Spawned/best-effort like the follow fan-out.
    {
        let stream = stream.clone();
        let matrix_room_id = matrix_room_id.to_string();
        let state = state.clone();
        tokio::spawn(async move {
            crate::catalogue::on_stream_started(&state, &stream, &matrix_room_id).await;
        });
    }
    state_event_id
}

/// The announcement of a start that had to wait for the bot, from the stream as it is stored now,
/// with the key of an encrypted broadcast.
pub(crate) async fn announce_late(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    has_video: bool,
    source: Option<&str>,
) {
    let e2ee_info = if stream.e2ee_enabled {
        stored_e2ee_info(state, &stream.id).await.unwrap_or_else(|e| {
            tracing::warn!(stream_id = %stream.id, error = %e, "late announcement: no E2EE key");
            None
        })
    } else {
        None
    };
    announce_in_channel(
        state,
        stream,
        matrix_room_id,
        stream.title.as_deref(),
        &stream.media_type,
        has_video,
        &e2ee_info,
        source,
    )
    .await;
    if let Some(info) = &e2ee_info {
        publish_e2ee_key(state, &stream.id, matrix_room_id, info).await;
    }
}

/// The current key of an encrypted broadcast.
async fn stored_e2ee_info(
    state: &SharedState,
    stream_id: &str,
) -> Result<Option<E2eeStreamInfo>, MMError> {
    Ok(state.db.get_stream_e2ee_key(stream_id).await?.map(
        |(key_id, generation, key_b64, algorithm)| E2eeStreamInfo {
            enabled: true,
            algorithm,
            key_id,
            key_generation: generation,
            key_b64,
        },
    ))
}

/// Publish the E2EE key state event of a start (best-effort).
async fn publish_e2ee_key(
    state: &SharedState,
    stream_id: &str,
    matrix_room_id: &str,
    info: &E2eeStreamInfo,
) {
    let cfg = state.config();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let rotates_next_ms = if cfg.e2ee.key_rotation_interval_secs > 0 {
        Some(now_ms + (cfg.e2ee.key_rotation_interval_secs as i64) * 1000)
    } else {
        None
    };
    let key_event = E2eeKeyEvent {
        stream_id: stream_id.to_string(),
        algorithm: info.algorithm.clone(),
        key_id: info.key_id.clone(),
        key_generation: info.key_generation,
        key_b64: info.key_b64.clone(),
        rotated_at_ms: now_ms,
        rotates_next_ms,
    };
    let marker_ctx = crate::stream_lifecycle::MarkerContext::from_state(state, &cfg);
    if let Err(e) =
        crate::matrix_writes::publish_stream_e2ee_key(&marker_ctx, matrix_room_id, &key_event).await
    {
        tracing::warn!(
            stream_id = %stream_id,
            room_id = %matrix_room_id,
            key_id = %info.key_id,
            key_generation = info.key_generation,
            error = %e,
            "Failed to publish E2EE key event"
        );
    }
}

/// [`publish_stream_started`] over the slice of state it actually uses (the
/// homeserver client, the database and a config snapshot), so the wire
/// contract tests can drive it against a stub homeserver without an
/// `AppState`. Same steps, same order, same best-effort error handling.
#[allow(clippy::too_many_arguments)]
pub async fn publish_stream_started_with(
    ctx: &crate::stream_lifecycle::MarkerContext<'_>,
    cfg: &mm_core::config::Config,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    title: Option<&str>,
    media_type: &str,
    has_video: bool,
    e2ee_info: &Option<E2eeStreamInfo>,
    source: Option<&str>,
) -> String {
    let viewer_url = cfg
        .server
        .public_url
        .as_ref()
        .map(|u| format!("{u}/view/{}", stream.id))
        .unwrap_or_default();

    let stream_video_config = if has_video {
        Some(StreamVideoConfig {
            max_bitrate: cfg.video.max_bitrate,
            max_width: cfg.video.max_resolution_width,
            max_height: cfg.video.max_resolution_height,
            max_frame_rate: cfg.video.max_frame_rate,
            simulcast_enabled: cfg.video.simulcast_enabled,
        })
    } else {
        None
    };

    let event_content = StreamEventContent {
        stream_id: stream.id.clone(),
        status: "active".to_string(),
        host_user_id: stream.host_user_id.clone(),
        title: title.map(str::to_string),
        media_type: media_type.to_string(),
        video_config: stream_video_config,
        viewer_url: if viewer_url.is_empty() {
            None
        } else {
            Some(viewer_url.clone())
        },
        mm_server_url: cfg.server.public_url.clone(),
        mm_matrix_server: if cfg.matrix.server_name.is_empty() {
            None
        } else {
            Some(cfg.matrix.server_name.clone())
        },
        federation_enabled: Some(cfg.federation.enabled),
        participant_count: 1,
        e2ee_enabled: if e2ee_info.is_some() { Some(true) } else { None },
        e2ee_algorithm: e2ee_info.as_ref().map(|i| i.algorithm.clone()),
        e2ee_key_id: e2ee_info.as_ref().map(|i| i.key_id.clone()),
        e2ee_key_generation: e2ee_info.as_ref().map(|i| i.key_generation),
        started_at_ms: stream.started_at.timestamp_millis(),
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
        marker_generation: 1,
        source: source.map(str::to_string),
        category_id: stream.category_id.map(|u| u.to_string()),
        tags: stream.tags.clone(),
        language: stream.language.clone(),
        content_rating: if stream.content_rating == "general" {
            None
        } else {
            Some(stream.content_rating.clone())
        },
    };

    // ADR-0011: the stream marker goes out under the legacy name first (while
    // the legacy contract is active), then under the current name. The legacy
    // event's id stays `state_event_id`; the current one's is kept beside it.
    let names = crate::matrix_writes::write_names(ctx);
    let write = crate::matrix_writes::write_state(
        ctx,
        matrix_room_id,
        names.state_names(mm_core::event_namespace::EventSuffix::Stream, names.legacy_active()),
        crate::matrix_writes::StatePayload::Active(&event_content),
    )
    .await;
    if let Some(e) = write.first_error() {
        tracing::warn!(
            stream_id = %stream.id,
            room_id = %matrix_room_id,
            user_id = %stream.host_user_id,
            error = %e,
            "Failed to publish stream state event"
        );
    }
    crate::matrix_writes::persist_state_ids(ctx, &stream.id, &write).await;
    let state_event_id = write.anchor_id().unwrap_or_default().to_string();

    let started_at_ms = stream.started_at.timestamp_millis();
    let feed_started_content = events::build_feed_broadcast_started(
        &stream.id,
        &stream.host_user_id,
        title,
        started_at_ms,
    );
    match crate::matrix_writes::emit_feed_broadcast_started(ctx, matrix_room_id, &feed_started_content)
        .await
    {
        Ok(event_id) => {
            if let Err(e) = ctx
                .db
                .set_stream_feed_started_event_id(&StreamId(stream.id.clone()), &event_id)
                .await
            {
                tracing::warn!(
                    stream_id = %stream.id,
                    error = %e,
                    "Failed to persist feed_started_event_id"
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                stream_id = %stream.id,
                room_id = %matrix_room_id,
                error = %e,
                "Failed to emit feed broadcast.started event"
            );
        }
    }

    state_event_id
}

/// POST /streams -- Create/start a stream. Requires auth.
///
/// 1. Validates the authenticated user, the room id's shape, and that the caller
///    has joined the room (fails closed, SEARCH-18).
/// 2. Gets or creates the room in DB.
/// 3. Checks no active stream exists (409 if one does).
/// 4. Creates an SFU room.
/// 5. Creates the stream in DB.
/// 6. Publishes stream state event to Matrix.
/// 7. Sends m.notice notification.
/// 8. Generates an SFU token for the host.
/// 9. Returns 201 with stream details + SFU token.
#[utoipa::path(
    post,
    path = "/streams",
    tag = "streams",
    request_body = CreateStreamRequest,
    responses(
        (status = 201, description = "Stream created", body = CreateStreamResponse),
        (status = 400, description = "MM_INVALID_REQUEST: `room_id` is not a Matrix room id, or `content_rating` is not \"general\" or \"mature\". Nothing is created", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT; or MM_FORBIDDEN: the caller has not joined the room, or membership could not be checked (fails closed)", body = ErrorResponse),
        (status = 403, description = "Caller lacks streaming permission or is suspended", body = ErrorResponse),
        (status = 402, description = "The account balance is below zero (MM_BALANCE_TOO_LOW)", body = ErrorResponse),
        (status = 409, description = "A stream is already active in this room", body = ErrorResponse),
        (status = 501, description = "E2EE flag conflicts with server config: requested but disabled, or required but not requested (MM_FEATURE_DISABLED)", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn create_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(body): Json<CreateStreamRequest>,
) -> Result<(axum::http::StatusCode, Json<CreateStreamResponse>), ApiError> {
    // E3 moderation: suspended users may not start a stream.
    if mm_db::moderation_db::is_user_suspended(&state.db_pool, &auth.user_id.0)
        .await
        .unwrap_or(false)
    {
        return Err(MMError::api(ErrorCode::Forbidden, "account suspended").into());
    }
    // Validated before anything is created (SEARCH-19): a refusal after
    // create_stream_record would leave an active stream with no marker, and the
    // room would answer 409 to every start until it was ended.
    if !matches!(
        body.content_rating.as_deref(),
        None | Some("general") | Some("mature")
    ) {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "content_rating must be \"general\" or \"mature\"",
        )
        .into());
    }

    let cfg = state.config();

    // Room row, SFU room, stream row, tier gate, host participant, metrics
    // (shared with the ingest-key resolve path; see create_stream_record).
    let record = create_stream_record(
        &state,
        &auth.user_id,
        &body.room_id,
        &body.media_type,
        body.title.as_deref(),
        body.e2ee,
        body.min_tier,
        body.min_tier_level,
        mm_db::models::StreamSwitches {
            discoverable: body.discoverable.unwrap_or(true),
            allow_lightning_tips: body.allow_lightning_tips.unwrap_or(true),
        },
    )
    .await?;
    let mut stream = record.stream;
    let sfu_room = record.sfu_room;
    let has_video = record.has_video;
    let e2ee_cfg = &cfg.e2ee;

    // Discovery metadata (V069): explicit request fields win, then the
    // creator's defaults. Applied before the marker publish below so the
    // marker and the row agree from the first publish.
    {
        // `body.content_rating` was validated before the stream was created.
        let mut default_category: Option<uuid::Uuid> = None;
        let mut default_language: Option<String> = None;
        let mut default_rating: Option<String> = None;
        if let Some(pool) = state.payments_pool() {
            let row: Option<(Option<uuid::Uuid>, Option<String>, Option<String>)> =
                sqlx::query_as(
                    "SELECT default_category_id, default_language, default_content_rating \
                     FROM mm_creator_defaults WHERE creator_user_id = $1",
                )
                .bind(auth.user_id.0.as_str())
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
            if let Some((c, l, r)) = row {
                default_category = c;
                default_language = l;
                default_rating = r;
            }
        }
        let category_id = body.category_id.or(default_category);
        let language = body.language.clone().or(default_language);
        let content_rating = body.content_rating.clone().or(default_rating);
        let wants_metadata = category_id.is_some()
            || !body.tags.is_empty()
            || language.is_some()
            || content_rating.is_some();
        if wants_metadata {
            let tags = mm_db::models::normalise_tags(&body.tags);
            state
                .db
                .update_stream_metadata(
                    &StreamId(stream.id.clone()),
                    category_id,
                    tags.clone(),
                    language.clone(),
                    content_rating.clone(),
                    // Stored with the row already (create_stream_record).
                    None,
                )
                .await?;
            stream.category_id = category_id;
            stream.tags = tags;
            stream.language = language;
            if let Some(rating) = content_rating {
                stream.content_rating = rating;
            }
        }
    }

    // Generate initial E2EE key (if requested) and persist to DB.
    let e2ee_info: Option<E2eeStreamInfo> = if body.e2ee {
        let key = E2eeKey::generate(1);
        let key_b64 = key.to_base64();
        state
            .db
            .set_stream_e2ee_key(
                &stream.id,
                &key.key_id,
                key.generation,
                &key_b64,
                &e2ee_cfg.algorithm,
            )
            .await?;
        // The copy must say so too: the announcements below read it, and an
        // encrypted broadcast is never announced or catalogued.
        stream.e2ee_enabled = true;
        state.metrics.streams_e2ee_active.inc();
        state.metrics.e2ee_key_distributions_total.inc();
        Some(E2eeStreamInfo {
            enabled: true,
            algorithm: e2ee_cfg.algorithm.clone(),
            key_id: key.key_id,
            key_generation: key.generation,
            key_b64,
        })
    } else {
        None
    };

    // State event + feed.broadcast.started (shared with the ingest path).
    let state_event_id = publish_stream_started(
        &state,
        &stream,
        &body.room_id,
        body.title.as_deref(),
        &body.media_type,
        has_video,
        &e2ee_info,
        None,
        record.bot_refused_for,
    )
    .await;

    // Publish the E2EE key state event (if applicable). A late announcement brings it along.
    if let Some(info) = &e2ee_info
        && record.bot_refused_for.is_none()
    {
        publish_e2ee_key(&state, &stream.id, &body.room_id, info).await;
    }

    // Generate SFU token for host with media-type-appropriate permissions.
    // Host gets full permissions -- can enable mic, camera, AND screen share
    // regardless of the stream's primary media type. The media_type field
    // indicates the intended content, not a restriction on the host.
    let host_permissions = ParticipantPermissions::full_host();

    let sfu_token = state
        .sfu
        .generate_token(
            &sfu_room,
            &ParticipantInfo {
                sfu_participant_id: String::new(),
                identity: auth.user_id.0.clone(),
                name: None,
            },
            host_permissions,
        )
        .await
        .map_err(|e| MMError::Sfu(format!("{e}")))?;

    // Start HLS egress in the background for video/screen streams if the
    // SFU adapter supports it and S3 storage is configured.
    if state.sfu.supports_egress()
        && has_video
        && let Some(egress_s3) = build_egress_s3_config(&cfg.storage.s3)
    {
        let egress_state = Arc::clone(&state);
        let room_name = sfu_room.name.clone();
        let sid = stream.id.clone();
        tokio::spawn(async move {
            let hls_req = HlsEgressRequest::new(
                room_name,
                EgressS3Config {
                    path_prefix: format!("streams/{sid}/"),
                    ..egress_s3
                },
            );
            if let Err(e) = egress_state.sfu.start_hls_egress(hls_req).await {
                tracing::warn!(stream_id = %sid, error = %e, "Failed to start HLS egress");
            } else {
                tracing::info!(stream_id = %sid, "HLS egress started");
            }
        });
    }

    // mm-switch source registration (legacy LiveKit-subscribe fallback).
    //
    // The new flow: SDK calls `MMStream.publishToSwitch()` and creates the
    // source via `POST /api/publish/offer` itself — mm-core does nothing.
    // mm-switch can PLI the publisher directly, so keyframes are fast.
    //
    // The legacy flow (for SDKs that don't support direct publish; every
    // shipped host app does): mm-core spawns a background task that subscribes
    // mm-switch to the LK room as a backup source. After the host publishes
    // directly, the LK subscription becomes redundant — but harmless because
    // the source id already exists (POST /api/sources/livekit will fail-fast
    // on duplicate). Such a broadcast is never auto-ended by the sweep (the
    // switch's bot is a LiveKit participant).
    //
    // Off by default; MM_SWITCH_LEGACY_LK_SOURCE=1 (or the dashboard) enables it.
    let enable_legacy = cfg.advertising.switch_legacy_lk_source;
    if enable_legacy {
        if let Some(switch) = state.origin_switch() {
            let source_id = mm_core::switch_client::switch_source_id(&stream.id);
            let lk_url = cfg.sfu.livekit_url.clone().unwrap_or_default()
                .replace("http://", "ws://").replace("https://", "wss://");
            let api_key = cfg.sfu.livekit_api_key.clone();
            let api_secret = cfg.sfu.livekit_api_secret.clone();
            let room_name = sfu_room.name.clone();

            let switch2 = switch.clone();
            tokio::spawn(async move {
                // Give the host time to direct-publish first; this LK source
                // is only used if the host doesn't.
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;

                match switch2.add_livekit_source(&source_id, &lk_url, &api_key, &api_secret, &room_name).await {
                    Ok(()) => tracing::info!(source_id = %source_id, room = %room_name, "Stream source registered in mm-switch (LK fallback)"),
                    Err(e) => tracing::debug!(error = %e, "LK source registration skipped (likely already direct-published): {e}"),
                }
            });
        }
    }

    // mm-switch publish hint for the host. SDKs that support direct publish
    // will use this to send camera media to mm-switch (skipping LK for the
    // streaming path). With `switch_legacy_lk_source` on, mm-core also registers
    // a LiveKitSource above as a fallback for SDKs that don't support direct publish.
    let (switch_url, switch_source_id, switch_publisher_token) = if state.switch_pool.is_some() {
        let public = cfg.server.public_url.as_deref().unwrap_or("");
        let source_id = mm_core::switch_client::switch_source_id(&stream.id);
        let token = cfg.advertising.switch_auth_secret_opt().map(|secret| {
            mm_core::switch_auth::generate_switch_token(secret, "publisher", &source_id, 300)
        });
        (
            Some(format!("{public}/_mm/switch")),
            Some(source_id),
            token,
        )
    } else {
        (None, None, None)
    };

    // Live captions at launch: push the effective opt-in to the switch so a
    // captioned stream overlays live captions without waiting for the record
    // press. The switch stores pre-publish consent and attaches the tap when
    // the source registers; consent also rides record-start, so a failed
    // push only logs. Fail-closed: unreadable consent means no push.
    if let Some(switch) = state.origin_switch() {
        let wants_live_captions: bool =
            mm_db::captions_db::for_broadcast(&state.db_pool, &stream.id)
                .await
                .map(|b| b.map(|b| b.opt_in.opted_in()).unwrap_or(false))
                .unwrap_or(false);
        if wants_live_captions {
            let source_id = mm_core::switch_client::switch_source_id(&stream.id);
            if let Err(e) = switch.set_source_captions(&source_id, true).await {
                tracing::warn!(stream_id = %stream.id, error = %e,
                    "live captions launch push to switch failed; tap syncs on record-start");
            }
        }
    }

    Ok((
        axum::http::StatusCode::CREATED,
        Json(CreateStreamResponse {
            stream_id: stream.id,
            sfu_url: sfu_token.url,
            sfu_token: sfu_token.token,
            state_event_id,
            e2ee: e2ee_info,
            switch_url,
            switch_source_id,
            switch_publisher_token,
        }),
    ))
}

/// Whether `caller` may see `stream` at all (watch it, read it, list its
/// viewers): they host it, or they have joined its room. Holding the stream id
/// is not enough; live streams are members-only.
///
/// Membership comes from [`crate::membership::joined_rooms`]: when Synapse does
/// not answer, this is neither yes nor no but an error (503). The host needs no
/// lookup. Tier gates are separate and run after this.
///
/// Public, and taking its dependencies as arguments, so tests can drive it
/// against a real database and a stub Synapse.
pub async fn stream_visible_to(
    db: &dyn mm_db::Database,
    http: &reqwest::Client,
    homeserver_url: &str,
    synapse_admin_token: &str,
    stream: &mm_db::models::Stream,
    caller: &mm_core::types::UserId,
) -> Result<bool, MMError> {
    if stream.host_user_id == caller.0 {
        return Ok(true);
    }
    let Some(room) = db.get_room(stream.room_id).await? else {
        return Ok(false);
    };
    let joined = crate::membership::joined_rooms(
        http,
        homeserver_url,
        synapse_admin_token,
        &caller.0,
    )
    .await?;
    Ok(joined.contains(&room.matrix_room_id))
}

/// The stream `id`, if `caller` may see it ([`stream_visible_to`]). A stream
/// the caller may not see is reported exactly like one that does not exist:
/// 404, not 403. Clients read 403 `MM_PERMISSION_DENIED` as a tier gate and
/// would show a paywall that buying a tier could never lift. They read the 404
/// as "you may not watch this any more", so a silent homeserver is 503. Only
/// then a stream that exists differs from one that does not; ids are random.
pub(crate) async fn visible_stream_or_404(
    state: &SharedState,
    id: &str,
    caller: &mm_core::types::UserId,
) -> Result<mm_db::models::Stream, ApiError> {
    let cfg = state.config();
    visible_stream(&ViewerGate::from_state(state, &cfg), id, caller).await
}

/// Who may see which live stream, as (stream, person): [`watched_stream_or_404`] let them in
/// less than two minutes ago. Nobody is in here for having been refused.
static LET_IN: std::sync::LazyLock<moka::future::Cache<(String, String), ()>> =
    std::sync::LazyLock::new(|| {
        moka::future::Cache::builder()
            .max_capacity(50_000)
            .time_to_live(std::time::Duration::from_secs(120))
            .build()
    });

/// [`visible_stream_or_404`] for what every viewer asks again and again while they watch. For
/// a live stream a yes holds for two minutes, so that the homeserver gets fewer questions.
pub(crate) async fn watched_stream_or_404(
    state: &SharedState,
    id: &str,
    caller: &mm_core::types::UserId,
) -> Result<mm_db::models::Stream, ApiError> {
    let key = (id.to_string(), caller.0.clone());
    if LET_IN.get(&key).await.is_some()
        && let Some(stream) = state.db.get_stream(&StreamId(id.to_string())).await?
        && stream.status == "active"
    {
        return Ok(stream);
    }
    let stream = visible_stream_or_404(state, id, caller).await?;
    if stream.status == "active" {
        LET_IN.insert(key, ()).await;
    }
    Ok(stream)
}

#[cfg(test)]
mod let_in_tests {
    /// Two minutes from the yes itself: polling must not make it last longer.
    #[test]
    fn a_yes_holds_for_two_minutes_however_often_it_is_used() {
        let policy = super::LET_IN.policy();
        assert_eq!(policy.time_to_live(), Some(std::time::Duration::from_secs(120)));
        assert_eq!(policy.time_to_idle(), None);
        assert!(policy.max_capacity().is_some(), "bounded");
    }
}

async fn visible_stream(
    gate: &ViewerGate<'_>,
    id: &str,
    caller: &mm_core::types::UserId,
) -> Result<mm_db::models::Stream, ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, "stream not found");
    let stream = gate
        .db
        .get_stream(&StreamId(id.to_string()))
        .await?
        .ok_or_else(not_found)?;
    let visible = stream_visible_to(
        gate.db,
        gate.http,
        gate.homeserver_url,
        gate.synapse_admin_token,
        &stream,
        caller,
    )
    .await?;
    if !visible {
        return Err(not_found().into());
    }
    Ok(stream)
}

/// What the live viewer gate ([`authorize_viewer`]) reads, borrowed from the
/// handler state. Taken as a value rather than `AppState`, like
/// `stream_lifecycle::MarkerContext`, so tests can drive the gate against a real
/// database, a stub Synapse and real subscription rows.
#[derive(Clone, Copy)]
pub struct ViewerGate<'a> {
    pub db: &'a dyn mm_db::Database,
    pub http: &'a reqwest::Client,
    pub homeserver_url: &'a str,
    pub synapse_admin_token: &'a str,
    /// `monetization.enabled`. The legacy `mm_content_gates` gate is read only
    /// when it is on.
    pub monetization_enabled: bool,
    /// `None` without a monetization backend, and then neither the content gate
    /// nor the tier gate applies.
    pub entitlements: Option<&'a mm_payment::EntitlementService>,
    pub permissions_cache:
        &'a moka::future::Cache<(String, String), mm_core::permissions::TierPermissions>,
    /// `None` with payments off: nobody's tier is looked up then.
    pub payments_pool: Option<&'a sqlx::PgPool>,
    /// The pool share grants live on, NOT [`Self::payments_pool`]: a public
    /// share link must work on a deployment with monetization off.
    pub share_pool: &'a sqlx::PgPool,
}

impl<'a> ViewerGate<'a> {
    pub fn from_state(state: &'a SharedState, cfg: &'a mm_core::config::Config) -> Self {
        Self {
            db: state.db.as_ref(),
            http: mm_core::http::shared(),
            homeserver_url: &cfg.matrix.homeserver_url,
            synapse_admin_token: &cfg.matrix.synapse_admin_token,
            monetization_enabled: cfg.monetization.enabled,
            entitlements: state.entitlement_service.as_deref(),
            permissions_cache: &state.permissions_cache,
            payments_pool: state.payments_pool(),
            share_pool: &state.db_pool,
        }
    }
}

/// The stream `id`, if `caller` may watch it. This is the one viewer gate for
/// every way a live stream is watched: `POST /streams/{id}/join` and the fleet
/// viewer proxy (`switch_proxy::admit_offer`) both call it, so the two cannot
/// drift apart again. 1, 3 and 4 hold for as long as somebody watches
/// ([`crate::viewer_access`]); the others are for who comes in. In order:
///
/// 1. Membership ([`stream_visible_to`]). Anyone but the host and members of
///    the stream's room gets 404, first, so they learn nothing about the stream:
///    not whether it ended, nor its gate.
/// 2. Ended: 410. The host as their own watcher: 401 `MM_FORBIDDEN`.
/// 3. Suspended by a moderator, or blocked by the host ([`shut_out`]): 401
///    `MM_FORBIDDEN`.
/// 4. The gate and the tier ([`require_tier`]): 402 or 403.
/// 5. Capacity: 409 `MM_ROOM_FULL` when every seat is taken, unless the caller
///    already holds one. A re-join, or the proxied offer that follows a join,
///    takes no new seat. This only looks: the seat is taken after the gate
///    ([`crate::seats::take_viewer_seat`]), which counts again.
///
/// The apps read the 402s and 403s of 4 as "show the paywall", which is why 1
/// must answer 404 and never 403.
pub async fn authorize_viewer(
    gate: &ViewerGate<'_>,
    id: &str,
    caller: &mm_core::types::UserId,
) -> Result<mm_db::models::Stream, ApiError> {
    let stream = visible_stream(gate, id, caller).await?;
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }
    // The streamer must not join their own stream as a watcher: it would
    // seat them as a viewer (ad decisions, watch-time, capacity) on top of
    // hosting. Host-side paths (resume/monitor) do not come through here.
    if stream.host_user_id == caller.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "the streamer cannot join their own stream as a watcher",
        )
        .into());
    }
    let room = gate
        .db
        .get_room(stream.room_id)
        .await?
        .ok_or_else(|| MMError::Internal("room not found for stream".to_string()))?;

    let shut_out = shut_out(gate, &stream, &[caller.0.as_str()]).await?;
    if let Some((_, why)) = shut_out.first() {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            match why {
                ShutOut::Suspended => "account suspended",
                ShutOut::Blocked => "blocked by creator",
            },
        )
        .into());
    }
    let content_gate = stream_content_gate(gate, &stream).await?;
    require_tier(gate, &stream, &room.matrix_room_id, content_gate.as_ref(), &caller.0).await?;

    let participants = gate.db.list_participants(&StreamId(stream.id.clone())).await?;
    let seated = participants.iter().any(|p| p.user_id == caller.0);
    if !seated && participants.len() >= room.max_participants as usize {
        return Err(MMError::api(ErrorCode::RoomFull, "room has reached maximum capacity").into());
    }
    Ok(stream)
}

/// Who of `users` may not watch the stream whatever they pay: a moderator has suspended them,
/// or its host has blocked them. Blocking belongs to following: without monetization nobody can
/// follow, block or lift a block, so an old block does not count.
pub(crate) async fn shut_out(
    gate: &ViewerGate<'_>,
    stream: &mm_db::models::Stream,
    users: &[&str],
) -> Result<Vec<(String, ShutOut)>, MMError> {
    let host = gate.monetization_enabled.then_some(stream.host_user_id.as_str());
    mm_db::moderation_db::shut_out(gate.share_pool, host, users)
        .await
        .map_err(|e| MMError::Database(e.to_string()))
}

/// The legacy content gate (`mm_content_gates`) on the stream, where a member is asked for it.
pub(crate) async fn stream_content_gate(
    gate: &ViewerGate<'_>,
    stream: &mm_db::models::Stream,
) -> Result<Option<mm_db::models::ContentGate>, MMError> {
    if !gate.monetization_enabled || gate.entitlements.is_none() {
        return Ok(None);
    }
    gate.db.get_content_gate("stream", &stream.id).await
}

/// Without subscriptions nobody is asked for a tier: what costs money elsewhere is free here. Not
/// what a creator has made only for people they let in. It was never about money, and nobody can
/// show now that they were let in.
fn closed_without_tiers() -> MMError {
    MMError::api(
        ErrorCode::TierTooLow,
        "This is only for people whom its creator has let in, and tiers are switched off on this server",
    )
}

/// [`closed_without_tiers`] for a recording. Its own tier is the whole answer, it includes the
/// stream's from the start.
async fn refuse_if_closed(pool: &sqlx::PgPool, recording: &Recording) -> Result<(), MMError> {
    let (host, tier) = (&recording.host_user_id, recording.min_tier_level);
    let closed = mm_db::monetization_db::only_let_in(pool, host, tier).await?;
    if closed { Err(closed_without_tiers()) } else { Ok(()) }
}

/// Does `caller`, not the host, have what the stream asks for? A server that sells nothing asks
/// for nothing, but see [`closed_without_tiers`]. An error that is not one of these refusals means
/// that it could not be found out:
///
/// * The [`stream_content_gate`]: 402 `MM_CONTENT_GATED` without a subscription to the creator,
///   403 `MM_INSUFFICIENT_TIER` below its level.
/// * The per-tier gate (V026/V027), only for a stream with `min_tier_level > 0`: 403
///   `MM_PERMISSION_DENIED` without `can_join_live`, 402 `MM_TIER_TOO_LOW` below the level. A
///   free stream is for everyone in the room; a Spectator lacks `can_join_live`, and that must
///   not paywall it.
pub(crate) async fn require_tier(
    gate: &ViewerGate<'_>,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    content_gate: Option<&mm_db::models::ContentGate>,
    caller: &str,
) -> Result<(), MMError> {
    let Some(entitlements) = gate.entitlements else {
        let closed = mm_db::monetization_db::stream_only_let_in(gate.share_pool, &stream.id).await?;
        return if closed { Err(closed_without_tiers()) } else { Ok(()) };
    };
    let subscription = async |creator: &str| {
        entitlements
            .try_check(caller, creator)
            .await
            .map_err(|e| MMError::Database(e.to_string()))
    };
    if let Some(content_gate) = content_gate {
        match subscription(&content_gate.creator_user_id).await? {
            Some(entitlement) if entitlement.tier_level < content_gate.min_tier_level => {
                return Err(MMError::api(
                    ErrorCode::InsufficientTier,
                    format!(
                        "Requires tier level {} or higher (you have {})",
                        content_gate.min_tier_level, entitlement.tier_level
                    ),
                ));
            }
            Some(_) => {}
            None => {
                return Err(MMError::api(
                    ErrorCode::ContentGated,
                    format!(
                        "This stream requires a tier {} subscription to the creator",
                        content_gate.min_tier_level
                    ),
                ));
            }
        }
    }

    if let Some(min) = stream.min_tier_level
        && min > 0
    {
        crate::middleware::tier_gate::require_permission_in(
            gate.permissions_cache,
            gate.payments_pool,
            caller,
            &stream.host_user_id,
            matrix_room_id,
            |p| p.can_join_live,
        )
        .await
        .map_err(|ApiError(e)| e)?;
        let level =
            subscription(&stream.host_user_id).await?.map(|e| e.tier_level).unwrap_or(0);
        if level < min {
            return Err(MMError::api(
                ErrorCode::TierTooLow,
                format!("Requires tier level {min} or higher to watch this stream"),
            ));
        }
    }
    Ok(())
}

/// The tier [`authorize_viewer`] asks of a viewer of `stream_id`, as stored now; `None` or 0 is
/// free. For telling people about a stream, never for letting them in.
pub(crate) async fn tier_to_watch(
    state: &SharedState,
    stream_id: &str,
) -> Result<Option<i32>, MMError> {
    mm_db::monetization_db::tier_to_watch(&state.db_pool, stream_id, gates_count(state)).await
}

/// Does [`authorize_viewer`] ask anybody for the gate on a stream?
pub(crate) fn gates_count(state: &SharedState) -> bool {
    state.entitlement_service.is_some() && state.config().monetization.enabled
}

/// The stream `id` and its grant, if an anonymous caller holding share
/// grant `grant_id` may know about it at all. The 404 half of the public
/// stream gate, shared by [`authorize_public_viewer`] (watch) and
/// [`authorize_public_stream_info`] (info): the stream exists and its
/// standing `link_access` is `"public"`, and the grant exists, is live
/// (unrevoked, unexpired, unconsumed), is a `stream` grant, and targets
/// this stream. Every failure here is the same 404: a dead or foreign
/// link must not reveal which check it failed. The grant rides along
/// because its [`mm_db::share_grants_db::ShareType`] drives the
/// paywall and single-use halves of the gates.
async fn public_stream_or_404(
    gate: &ViewerGate<'_>,
    id: &str,
    grant_id: &str,
) -> Result<(mm_db::models::Stream, mm_db::share_grants_db::ShareGrant), ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, "stream not found");
    let stream = gate
        .db
        .get_stream(&StreamId(id.to_string()))
        .await?
        .ok_or_else(not_found)?;
    if stream.link_access != "public" {
        return Err(not_found().into());
    }
    let grant = mm_db::share_grants_db::grant_by_id(gate.share_pool, grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(not_found)?;
    if !link_opens(&stream, &grant)
        || !mm_db::share_grants_db::grant_is_live(&grant, chrono::Utc::now())
    {
        return Err(not_found().into());
    }
    Ok((stream, grant))
}

/// Is this a link to the stream that its host has not taken back, on a stream open to links?
/// This holds for as long as a guest watches. That the link's time has run out, or that a
/// single-use link is used, keeps others out and nobody who is in.
pub(crate) fn link_opens(
    stream: &mm_db::models::Stream,
    grant: &mm_db::share_grants_db::ShareGrant,
) -> bool {
    stream.link_access == "public"
        && grant.kind == "stream"
        && grant.target_id == stream.id
        && grant.revoked_at.is_none()
}

/// The paywall price *this link* charges: `*_PAID` grants charge the
/// target's `paywall_price_sats`; `*_FREE` grants charge nothing, even
/// for a priced target (a free link is a comp pass — the grant type
/// the host minted decides, per link). Responses shown to a link
/// holder carry this effective price, so the viewer only renders the
/// paywall sheet for links that actually charge.
fn effective_paywall_price(
    grant: &mm_db::share_grants_db::ShareGrant,
    target_price_sats: Option<i64>,
) -> Option<i64> {
    if grant.share_type().is_paid() {
        target_price_sats
    } else {
        None
    }
}

/// Record a successful connection on the grant, as the last step of a
/// public gate — every refusal (ended, gated, unpaid, full) must
/// return before this, so a refused viewer never spends the link.
/// Multi-use grants just stamp `last_used_at` (best-effort, as
/// before). A single-use grant is consumed atomically
/// ([`mm_db::share_grants_db::consume_share_grant`]): exactly one
/// concurrent connection wins it, and a loser gets the gate's 404 —
/// from this moment the link is expired for everyone, the winner
/// included (their connection credentials are already issued).
async fn redeem_share_grant(
    gate: &ViewerGate<'_>,
    grant: &mm_db::share_grants_db::ShareGrant,
    not_found: MMError,
) -> Result<(), ApiError> {
    let grant_id = grant.id.to_string();
    if grant.share_type().is_single_use() {
        let rows = mm_db::share_grants_db::consume_share_grant(gate.share_pool, &grant_id)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        if rows == 0 {
            return Err(not_found.into());
        }
    } else {
        let _ = mm_db::share_grants_db::touch_grant_used(gate.share_pool, &grant_id).await;
    }
    Ok(())
}

/// The subscription half of the public stream gate, shared by
/// [`authorize_public_viewer`] and [`authorize_public_stream_info`]: an
/// anonymous viewer has no account to subscribe with, so a stream with
/// `min_tier_level > 0`, or a legacy `mm_content_gates` row while
/// monetization is on, is 402 `MM_CONTENT_GATED` — paying the Lightning
/// paywall price (slice 2) does not lift a subscription gate either. The
/// same for one that is only for people its host lets in, monetization or not.
/// The sats price is checked separately ([`require_paywall_admission`]).
pub(crate) async fn reject_public_stream_tier_gate(
    gate: &ViewerGate<'_>,
    stream: &mm_db::models::Stream,
) -> Result<(), ApiError> {
    if let Some(min) = stream.min_tier_level
        && min > 0
    {
        return Err(MMError::api(
            ErrorCode::ContentGated,
            format!("This stream requires a tier {min} subscription to the creator"),
        )
        .into());
    }
    if gate.monetization_enabled
        && let Some(content_gate) = gate.db.get_content_gate("stream", &stream.id).await?
    {
        return Err(MMError::api(
            ErrorCode::ContentGated,
            format!(
                "This stream requires a tier {} subscription to the creator",
                content_gate.min_tier_level
            ),
        )
        .into());
    }
    if !gate.monetization_enabled
        && mm_db::monetization_db::stream_only_let_in(gate.share_pool, &stream.id).await?
    {
        return Err(MMError::api(
            ErrorCode::ContentGated,
            "This stream is only for people whom its creator has let in",
        )
        .into());
    }
    Ok(())
}

/// The Lightning-paywall half of the public gates (slice 2, V059): if
/// this link's effective price ([`effective_paywall_price`] — a paid
/// type at the target's `paywall_price_sats`, free types pass `None`)
/// is set, the anonymous caller must present the bearer access token
/// a settled paywall claim minted for this share grant + target
/// ([`mm_db::paywall_db::claim_by_token`]).
/// A settled claim admits even if the host has since changed the price:
/// the viewer paid the price asked when their invoice was issued, and
/// the amount was asserted against the invoice at issue time.
/// No price, no check; missing/unknown token is 402
/// `MM_PAYMENT_REQUIRED` — distinct from the subscription gate's
/// `MM_CONTENT_GATED`, because this one the viewer can fix in-page.
async fn require_paywall_admission(
    gate: &ViewerGate<'_>,
    kind: &str,
    target_id: &str,
    paywall_price_sats: Option<i64>,
    grant_id: &str,
    access_token: Option<&str>,
) -> Result<(), ApiError> {
    let Some(price) = paywall_price_sats.filter(|p| *p > 0) else {
        return Ok(());
    };
    let paid = match access_token.filter(|t| !t.is_empty()) {
        Some(token) => {
            let hash = mm_db::paywall_db::hash_access_token(token);
            mm_db::paywall_db::claim_by_token(gate.share_pool, grant_id, kind, target_id, &hash)
                .await
                .map_err(|e| MMError::Database(e.to_string()))?
                .is_some()
        }
        None => false,
    };
    if !paid {
        return Err(MMError::api(
            ErrorCode::PaymentRequired,
            format!("This {kind} costs {price} sats to watch via a share link"),
        )
        .into());
    }
    Ok(())
}

/// One seat on a share link: `guest:{grant}:{join}`, with a fresh random
/// `join` per public join, so every browser on a link is its own seat (and
/// its own switch viewer, derived verbatim in [`issue_viewer_join`]).
/// Sharing one `guest:{grant}` id collapsed every browser into a single
/// switch session — each new offer displacing the last, with the fleet
/// census counting one viewer no matter how many were watching.
///
/// The grant id is written in its canonical spelling ([`canonical_grant_id`]),
/// whatever the request sent.
pub fn guest_seat_user_id(grant_id: &str) -> mm_core::types::UserId {
    let grant_id = canonical_grant_id(grant_id);
    mm_core::types::UserId(format!("guest:{grant_id}:{}", uuid::Uuid::new_v4()))
}

/// The one spelling of a share grant id that goes into a seat's name: lower case
/// with hyphens, as a share link carries it.
///
/// A join and an offer take the grant id from the request, and the lookup that
/// admits them (`Uuid::parse_str` in `grant_by_id`) also reads upper case, braces,
/// `urn:uuid:` and bare hex. A name built from what the client sent would carry that
/// spelling into the switch viewer id and the ad source id, past the log's share
/// grant redaction (`mm_core::log_redact`), which knows the canonical one.
///
/// Anything that is not a UUID is returned as it came: no such id gets past the
/// lookup, so no seat is ever named after one.
pub(crate) fn canonical_grant_id(grant_id: &str) -> std::borrow::Cow<'_, str> {
    match uuid::Uuid::parse_str(grant_id) {
        Ok(id) => std::borrow::Cow::Owned(id.hyphenated().to_string()),
        Err(_) => std::borrow::Cow::Borrowed(grant_id),
    }
}

/// Whether `user_id` is a seat on `grant_id`'s link: a fresh
/// [`guest_seat_user_id`] row, or a bare `guest:{grant}` row seated before
/// per-join identity existed. Grant ids are UUIDs (no colons), so the
/// trailing colon keeps one link's prefix from matching another's.
fn is_grant_seat(user_id: &str, grant_id: &str) -> bool {
    let base = format!("guest:{}", canonical_grant_id(grant_id));
    user_id == base || user_id.starts_with(&format!("{base}:"))
}

/// The name other people see for the seat `user_id`, when it is a share-link guest's:
/// `guest-` and the SHA-256 of the seat's name in hex. The seat's name is internal; other
/// people see this label. The database keeps the real name: seats are found by it. `None`
/// for a member, who is shown under their Matrix id.
fn guest_alias(user_id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    user_id
        .starts_with("guest:")
        .then(|| format!("guest-{}", hex::encode(Sha256::digest(user_id))))
}

/// How much of a [`guest_alias`] a list shows: `guest-` and eight digits.
const GUEST_LABEL_LEN: usize = "guest-".len() + 8;

/// The stream `id`, if an anonymous caller holding share grant `grant_id`
/// may watch it (`POST /streams/{id}/public-join`). The public counterpart
/// of [`authorize_viewer`]: room membership is replaced by the grant, so
/// this is a separate gate rather than [`authorize_viewer`] with a flag —
/// the member path must not change. In order:
///
/// 1. The shared grant/stream checks ([`public_stream_or_404`]): 404.
/// 2. Ended: 410.
/// 3. Subscription gates ([`reject_public_stream_tier_gate`]): 402
///    `MM_CONTENT_GATED`.
/// 4. Lightning paywall ([`require_paywall_admission`]) at this link's
///    effective price ([`effective_paywall_price`]): a `*_PAID` link to
///    a priced stream needs `access_token` from a settled paywall
///    claim, else 402 `MM_PAYMENT_REQUIRED`; a `*_FREE` link never
///    charges.
/// 5. The link's new viewers per minute: 429 `MM_RATE_LIMITED`
///    ([`crate::seats::LINK_JOINS_PER_MINUTE`]).
/// 6. A seat, taken here and returned: 409 `MM_ROOM_FULL` without a free one.
///    Each join mints a fresh `guest:{grant}:{join}` seat, so a re-join is a
///    new seat — there is no "already seated" exemption.
///
/// On success the connection is redeemed on the grant
/// ([`redeem_share_grant`]): multi-use links stamp `last_used_at`;
/// a single-use link is consumed atomically and expires from this
/// moment (a concurrent loser gets 404). Refusals above return
/// first, so an unpaid or turned-away viewer never spends a
/// single-use link; the loser gives their seat back.
pub async fn authorize_public_viewer(
    gate: &ViewerGate<'_>,
    id: &str,
    grant_id: &str,
    access_token: Option<&str>,
) -> Result<(mm_db::models::Stream, TakenSeat), ApiError> {
    let (stream, grant) = public_stream_or_404(gate, id, grant_id).await?;
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }

    reject_public_stream_tier_gate(gate, &stream).await?;
    require_paywall_admission(
        gate,
        "stream",
        &stream.id,
        effective_paywall_price(&grant, stream.paywall_price_sats),
        grant_id,
        access_token,
    )
    .await?;

    // The seat before the link: a viewer without a seat must not spend it.
    crate::seats::link_join_allowed(grant_id)?;
    let seat = take_viewer_seat(gate.db, &stream.id, &guest_seat_user_id(grant_id)).await?;
    let not_found = MMError::api(ErrorCode::NotFound, "stream not found");
    if let Err(refusal) = redeem_share_grant(gate, &grant, not_found).await {
        let seat_id = ParticipantId(seat.participant.id);
        gate.db.remove_participant(&StreamId(stream.id), &seat_id).await?;
        return Err(refusal);
    }
    Ok((stream, seat))
}

/// The `(stream, viewer id)` for an anonymous share-link viewer's proxied
/// offer (`POST /_mm/fleet/v1/streams/{id}/api/viewers/offer` with no member
/// JWT). The offer-time counterpart of [`authorize_public_viewer`]: the
/// bearer switch token the join minted (carried in the body as
/// `viewer_token`, since these callers hold no `Authorization` credential)
/// is verified first, then every join-time check is re-run — EXCEPT the two
/// that a re-check would get wrong:
///
/// - Single-use consumption is NOT re-run. The join consumed the link; the
///   winner proves it by presenting a token whose subject matches a live
///   participant seat for this grant. A loser holds no seat and lands on
///   401, so the link stays single-winner without a second consume.
/// - Capacity is NOT re-checked for a guest who holds their seat. The join
///   took it; re-checking could turn the winner's own seat away if the room
///   filled in the meantime. A guest whose seat was freed (they left, or were
///   gone too long) takes it again here: 409 when none is free.
///
/// In order: 401 for a missing/foreign/expired token; then the join gate
/// verbatim (404 revoked/expired/unknown grant or non-public stream, 410
/// ended, 402/403 tier, 402 paywall); 401 for a token no seat of this link
/// was ever behind; 400 for another stream's source; multi-use links stamp
/// `last_used_at` as at join. Refusals return before any stamp, as at join.
pub async fn authorize_anonymous_offer(
    gate: &ViewerGate<'_>,
    id: &str,
    grant_id: &str,
    access_token: Option<&str>,
    viewer_token: &str,
    secret: &str,
    requested_source: Option<&str>,
) -> Result<(mm_db::models::Stream, String), ApiError> {
    let invalid = |msg: &str| -> ApiError { MMError::api(ErrorCode::InvalidToken, msg).into() };
    let claims =
        mm_core::switch_auth::verify_switch_token(secret, viewer_token, "viewer").map_err(|_| {
            invalid("anonymous offer needs the viewer token its join minted")
        })?;
    if !claims
        .sub
        .starts_with(&mm_core::switch_client::switch_viewer_prefix(id))
    {
        return Err(invalid("viewer token is for a different stream"));
    }

    let not_found = || MMError::api(ErrorCode::NotFound, "stream not found");
    let stream = gate
        .db
        .get_stream(&StreamId(id.to_string()))
        .await?
        .ok_or_else(not_found)?;
    if stream.link_access != "public" {
        return Err(not_found().into());
    }
    let grant = mm_db::share_grants_db::grant_by_id(gate.share_pool, grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(not_found)?;
    if !link_opens(&stream, &grant) || grant.expires_at <= chrono::Utc::now() {
        // Matches the join gate: an expired or revoked link is 404, even for
        // the single-use winner still holding a seat — revocation is the
        // host's kill switch and takes effect promptly.
        return Err(not_found().into());
    }
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }

    reject_public_stream_tier_gate(gate, &stream).await?;
    require_paywall_admission(
        gate,
        "stream",
        &stream.id,
        effective_paywall_price(&grant, stream.paywall_price_sats),
        grant_id,
        access_token,
    )
    .await?;

    // The winner's proof: a participant seat for this grant, live or freed, whose
    // derived viewer id is exactly the token's subject. The subject is
    // server-verified above, so matching recomputes — never string surgery
    // on untrusted input — and a bare pre-change `guest:{grant}` seat
    // matches too, keeping sessions from before this change working.
    let participants = gate.db.list_participants(&StreamId(stream.id.clone())).await?;
    let seated = participants.iter().any(|p| {
        is_grant_seat(&p.user_id, grant_id)
            && mm_core::switch_client::switch_viewer_id(&stream.id, &p.user_id) == claims.sub
    });
    let returning = if seated {
        None
    } else {
        let freed = crate::seats::freed_guest(gate.share_pool, &stream.id, &claims.sub).await?;
        match freed {
            Some(guest) if is_grant_seat(&guest.0, grant_id) => Some(guest),
            _ => return Err(invalid("viewer token matches no seat for this link")),
        }
    };

    if let Some(requested) = requested_source
        && requested != mm_core::switch_client::switch_source_id(&stream.id)
    {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "source_id must be this stream's source",
        )
        .into());
    }
    if let Some(guest) = returning {
        take_viewer_seat(gate.db, &stream.id, &guest).await?;
    }
    if !grant.share_type().is_single_use() {
        let _ = mm_db::share_grants_db::touch_grant_used(gate.share_pool, grant_id).await;
    }
    Ok((stream, claims.sub))
}

/// The stream `id`, if an anonymous caller holding share grant `grant_id`
/// may see its info (`POST /streams/{id}/public-view`). The info-only
/// counterpart of [`authorize_public_viewer`]: the same shared 404 checks
/// ([`public_stream_or_404`]) and subscription gates
/// ([`reject_public_stream_tier_gate`]), but an ended stream is still
/// viewable (the viewer shows its ended state), no seat is taken so there
/// is no capacity check, and reading info is not a redemption — the
/// grant's `last_used_at` is NOT stamped — and a single-use grant is
/// NOT consumed: info is how the holder learns the price and waits
/// for the stream, so it must stay repeatable until they connect.
/// Polling clients call this repeatedly while waiting for a stream to
/// start; [`authorize_public_viewer`] redeems the grant when the
/// holder actually joins. The Lightning paywall is deliberately NOT
/// enforced here: the returned info carries this link's effective
/// `paywall_price_sats` ([`effective_paywall_price`] — null for a
/// free link), which is what the viewer needs to render the paywall
/// sheet; [`authorize_public_viewer`] enforces payment at join.
pub async fn authorize_public_stream_info(
    gate: &ViewerGate<'_>,
    id: &str,
    grant_id: &str,
) -> Result<mm_db::models::Stream, ApiError> {
    let (mut stream, grant) = public_stream_or_404(gate, id, grant_id).await?;
    reject_public_stream_tier_gate(gate, &stream).await?;
    stream.paywall_price_sats = effective_paywall_price(&grant, stream.paywall_price_sats);
    Ok(stream)
}

/// The recording `recording_id`, if an anonymous caller holding share
/// grant `grant_id` may know about it at all. The 404 half of the public
/// recording gate, the recording counterpart of
/// [`public_stream_or_404`]: the recording exists, is not deleted, and
/// its standing `link_access` is `"public"`, and the grant exists, is
/// live (unrevoked, unexpired, unconsumed), is a `recording` grant, and targets this
/// recording. Every failure here is the same 404: a dead or foreign
/// link must not reveal which check it failed. A moderation-hidden
/// recording is part of "does not exist": `Recording` carries no
/// `hidden` field — `Database::get_recording` already withholds
/// hidden rows, so one reads back as `None` here.
async fn public_recording_or_404(
    gate: &ViewerGate<'_>,
    recording_id: &str,
    grant_id: &str,
) -> Result<(mm_db::models::Recording, mm_db::share_grants_db::ShareGrant), ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, "recording not found");
    let recording = gate
        .db
        .get_recording(recording_id)
        .await?
        .ok_or_else(not_found)?;
    if recording.status == RecordingStatus::Deleted.as_str() {
        return Err(not_found().into());
    }
    if recording.link_access != "public" {
        return Err(not_found().into());
    }
    let grant = mm_db::share_grants_db::grant_by_id(gate.share_pool, grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(not_found)?;
    if grant.kind != "recording"
        || grant.target_id != recording.id
        || !mm_db::share_grants_db::grant_is_live(&grant, chrono::Utc::now())
    {
        return Err(not_found().into());
    }
    Ok((recording, grant))
}

/// The subscription half of the public recording gate, the recording
/// counterpart of [`reject_public_stream_tier_gate`]: a recording with
/// `min_tier_level > 0`, or a legacy `mm_content_gates` row while
/// monetization is on, is 402 `MM_CONTENT_GATED` for anonymous viewers.
/// Shared by [`authorize_public_recording`] and the recording paywall
/// invoice handler — never sell access a subscription gate still blocks.
async fn reject_public_recording_tier_gate(
    gate: &ViewerGate<'_>,
    recording: &mm_db::models::Recording,
) -> Result<(), ApiError> {
    if let Some(min) = recording.min_tier_level
        && min > 0
    {
        return Err(MMError::api(
            ErrorCode::ContentGated,
            format!("This recording requires a tier {min} subscription to the creator"),
        )
        .into());
    }
    if gate.monetization_enabled
        && let Some(content_gate) = gate.db.get_content_gate("recording", &recording.id).await?
    {
        return Err(MMError::api(
            ErrorCode::ContentGated,
            format!(
                "This recording requires a tier {} subscription to the creator",
                content_gate.min_tier_level
            ),
        )
        .into());
    }
    Ok(())
}

/// The recording `recording_id`, if an anonymous caller holding share
/// grant `grant_id` may view its media (`POST /recordings/{recording_id}/
/// public-view`). The recording counterpart of [`authorize_public_viewer`]:
/// room membership is replaced by the grant, so this is a separate gate
/// rather than the member recording path with a flag. In order:
///
/// 1. The shared grant/recording checks ([`public_recording_or_404`]): 404.
/// 2. Subscription gates: a recording with `min_tier_level > 0`, or a
///    legacy `mm_content_gates` row while monetization is on, is 402
///    `MM_CONTENT_GATED` — paying the Lightning price does not lift these.
/// 3. Lightning paywall ([`require_paywall_admission`]) at this link's
///    effective price ([`effective_paywall_price`]): a `*_PAID` link to
///    a priced recording needs `access_token` from a settled paywall
///    claim, else 402 `MM_PAYMENT_REQUIRED`. The handler turns that one
///    refusal into a metadata-only response (URLs withheld) so the
///    viewer can render the paywall tile in place.
///
/// There is no capacity check: a recording view takes no seat. On
/// success the view is redeemed on the grant ([`redeem_share_grant`]):
/// multi-use links stamp `last_used_at`; a single-use link is
/// consumed atomically and expires from this moment. The unpaid
/// refusal in 3 returns before redemption, so a single-use paid link
/// survives its own paywall tile and is spent only by the view that
/// paid. The returned recording carries the link's effective price.
pub async fn authorize_public_recording(
    gate: &ViewerGate<'_>,
    recording_id: &str,
    grant_id: &str,
    access_token: Option<&str>,
) -> Result<mm_db::models::Recording, ApiError> {
    let (mut recording, grant) = public_recording_or_404(gate, recording_id, grant_id).await?;

    reject_public_recording_tier_gate(gate, &recording).await?;

    require_paywall_admission(
        gate,
        "recording",
        &recording.id,
        effective_paywall_price(&grant, recording.paywall_price_sats),
        grant_id,
        access_token,
    )
    .await?;

    redeem_share_grant(
        gate,
        &grant,
        MMError::api(ErrorCode::NotFound, "recording not found"),
    )
    .await?;
    recording.paywall_price_sats = effective_paywall_price(&grant, recording.paywall_price_sats);
    Ok(recording)
}

/// GET /streams/:id -- Get stream details.
///
/// Only the host and members of the stream's room see it; anyone else gets the
/// same 404 as for a stream that does not exist.
#[utoipa::path(
    get,
    path = "/streams/{id}",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Stream details", body = StreamResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 404, description = "Stream not found, or the caller is neither its host nor in its room", body = ErrorResponse),
        (status = 503, description = "MM_HOMESERVER_UNREACHABLE: the homeserver does not say whether the caller is in the stream's room. Try again", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<StreamResponse>, ApiError> {
    let stream = visible_stream_or_404(&state, &id, &auth.user_id).await?;

    Ok(Json(stream_response_for_members(&state, stream).await))
}

/// [`stream_response`] with what only members need to know.
async fn stream_response_for_members(
    state: &SharedState,
    stream: mm_db::models::Stream,
) -> StreamResponse {
    let tv_way = crate::tv::way::for_the_apps(state, &stream).await;
    StreamResponse { tv_way, ..stream_response(stream) }
}

/// The wire shape of a stream row, shared by the member GET above and
/// `POST /streams/{id}/public-view`.
fn stream_response(stream: mm_db::models::Stream) -> StreamResponse {
    StreamResponse {
        id: stream.id,
        room_id: stream.room_id,
        host_user_id: stream.host_user_id,
        media_type: stream.media_type,
        title: stream.title,
        status: stream.status,
        participant_count: stream.participant_count,
        started_at: stream.started_at.to_rfc3339(),
        ended_at: stream.ended_at.map(|t| t.to_rfc3339()),
        state_event_id: stream.state_event_id,
        min_tier_level: stream.min_tier_level,
        paywall_price_sats: stream.paywall_price_sats,
        category_id: stream.category_id,
        tags: stream.tags,
        language: stream.language,
        content_rating: stream.content_rating,
        discoverable: stream.discoverable,
        allow_lightning_tips: stream.allow_lightning_tips,
        tv_way: None,
        paused: stream.paused_since.is_some(),
        paused_since: stream.paused_since.map(|t| t.to_rfc3339()),
        pause_reason: stream.pause_reason,
    }
}

/// Request body for `PATCH /streams/{id}` (stream-info editing).
/// Every field is optional: an absent field keeps the current value, a present
/// one replaces it.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateStreamInfoRequest {
    /// Trimmed, then 1 to 140 characters (Unicode scalar values, not bytes);
    /// anything else is 400. The title cannot be cleared: `null` keeps it.
    pub title: Option<String>,
    /// `null` clears the category.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<uuid::Uuid>)]
    pub category_id: Option<Option<uuid::Uuid>>,
    /// `[]` clears the tags; `null` keeps them.
    pub tags: Option<Vec<String>>,
    /// `null` clears the language.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub language: Option<Option<String>>,
    pub content_rating: Option<String>,
    /// Discoverability switch (V070): `false` unlists the stream, `true`
    /// lists it again; absent keeps it. Unlisting removes the live entry and
    /// the stream's recordings from search at once; relisting restores them.
    /// Only the host may list an unlisted stream again; a room manager may
    /// only unlist.
    pub discoverable: Option<bool>,
}

/// Absent = `None` (keep); `null` = `Some(None)` (clear); a value = `Some(Some(v))`.
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// The longest stream title, in characters, after trimming.
const MAX_TITLE_CHARS: usize = 140;

/// A stream title as an edit stores it: trimmed, 1 to [`MAX_TITLE_CHARS`] characters.
fn valid_stream_title(title: &str) -> Result<&str, MMError> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "title must be 1 to 140 characters",
        ));
    }
    Ok(title)
}

/// The marker an edit republishes. `stored` is built from the stream row (and the
/// config), so it carries every field the row stores, edits included. `current` is the
/// stream's marker as the room holds it: the fields the row does not store (`source`,
/// `video_config`, the server URLs) are kept from it.
fn edited_marker_content(
    stored: StreamEventContent,
    current: StreamEventContent,
) -> StreamEventContent {
    StreamEventContent {
        stream_id: stored.stream_id,
        status: stored.status,
        host_user_id: stored.host_user_id,
        title: stored.title,
        media_type: stored.media_type,
        participant_count: stored.participant_count,
        e2ee_enabled: stored.e2ee_enabled,
        e2ee_algorithm: stored.e2ee_algorithm,
        e2ee_key_id: stored.e2ee_key_id,
        e2ee_key_generation: stored.e2ee_key_generation,
        category_id: stored.category_id,
        tags: stored.tags,
        language: stored.language,
        content_rating: stored.content_rating,
        ..current
    }
}

#[cfg(test)]
mod stream_info_edit_tests {
    use super::*;

    #[test]
    fn a_title_is_trimmed_and_counted_in_characters() {
        assert_eq!(valid_stream_title("  Live now \n").unwrap(), "Live now");
        let emoji = "\u{1F600}".repeat(MAX_TITLE_CHARS);
        assert_eq!(valid_stream_title(&emoji).unwrap(), emoji);
        for bad in [
            String::new(),
            " \t ".into(),
            "x".repeat(MAX_TITLE_CHARS + 1),
        ] {
            let err = valid_stream_title(&bad).unwrap_err();
            assert!(
                err.to_string()
                    .contains("title must be 1 to 140 characters"),
                "{err}"
            );
        }
    }

    #[test]
    fn null_and_absent_differ() {
        let absent: UpdateStreamInfoRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.category_id, None);
        assert_eq!(absent.language, None);
        let cleared: UpdateStreamInfoRequest =
            serde_json::from_str(r#"{"category_id":null,"language":null}"#).unwrap();
        assert_eq!(cleared.category_id, Some(None));
        assert_eq!(cleared.language, Some(None));
        let set: UpdateStreamInfoRequest = serde_json::from_str(
            r#"{"category_id":"6f1c2f43-5e8e-4c55-9f2e-0d1b2a3c4d5e","language":"en"}"#,
        )
        .unwrap();
        assert!(matches!(set.category_id, Some(Some(_))));
        assert_eq!(set.language, Some(Some("en".to_string())));
    }
}

/// The unlist switch a stream edit may write. Listing an unlisted stream again is
/// the host's call (owner ruling 2026-12-06): a room manager may unlist but never
/// relist, so a non-host's `true` is refused while the stored switch is off. A
/// non-host resending the stored `true` (apps send their whole form) is no change
/// and is dropped, so a non-host never writes `true` and a host's unlist racing
/// the edit always wins.
fn writable_discoverable(
    requested: Option<bool>,
    stored: bool,
    is_host: bool,
) -> Result<Option<bool>, MMError> {
    match requested {
        Some(true) if !is_host && stored => Ok(None),
        Some(true) if !is_host => Err(MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can list it in search again",
        )),
        other => Ok(other),
    }
}

#[cfg(test)]
mod writable_discoverable_tests {
    use super::writable_discoverable;

    #[test]
    fn the_host_writes_either_value() {
        for stored in [true, false] {
            assert_eq!(writable_discoverable(Some(true), stored, true).unwrap(), Some(true));
            assert_eq!(writable_discoverable(Some(false), stored, true).unwrap(), Some(false));
            assert_eq!(writable_discoverable(None, stored, true).unwrap(), None);
        }
    }

    #[test]
    fn a_manager_may_unlist_or_leave_the_switch_alone() {
        for stored in [true, false] {
            assert_eq!(writable_discoverable(Some(false), stored, false).unwrap(), Some(false));
            assert_eq!(writable_discoverable(None, stored, false).unwrap(), None);
        }
    }

    /// The race guard: a manager's resent `true` on a listed stream is dropped, never
    /// written, so a host's unlist committed meanwhile is not undone.
    #[test]
    fn a_managers_resent_true_is_dropped_not_written() {
        assert_eq!(writable_discoverable(Some(true), true, false).unwrap(), None);
    }

    #[test]
    fn a_manager_cannot_relist() {
        let err = writable_discoverable(Some(true), false, false).unwrap_err();
        assert!(err.to_string().contains("only the stream host"), "{err}");
    }
}

/// PATCH /streams/{id} -- Edit title/category/tags/language/rating and the
/// unlist switch before, during or after a broadcast. Host, or a room manager
/// (in the stream's room, with power level >= 50 there); listing an unlisted
/// stream again is the host's alone. An absent field is kept; `null` clears
/// `category_id` and `language`, `[]` clears `tags`. The title is trimmed and
/// must be 1 to 140 characters; `"title": null` keeps it. A PATCH with no field to change
/// answers the stream as stored and changes nothing. At most 10 edits per
/// stream per minute (a burst; the quota refills over the minute). A live
/// stream's marker is republished with a bumped generation, keeping every
/// field the edit does not change, so viewers see the change without
/// reconnecting; the stream's comment anchor (`state_event_id`) does not move.
/// When the current marker cannot be read, the edit is still stored (200) but
/// the marker is not republished. Search follows the edit; followers' feed
/// items take a new title shortly after the answer.
#[utoipa::path(
    patch,
    path = "/streams/{id}",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = UpdateStreamInfoRequest,
    responses(
        (status = 200, description = "Updated stream info", body = StreamResponse),
        (status = 400, description = "MM_INVALID_REQUEST: the trimmed title is empty or longer than 140 characters (`title must be 1 to 140 characters`), or `content_rating` is neither `general` nor `mature`. Nothing is stored", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT; or MM_FORBIDDEN: the caller is neither the host nor a room manager, or whether they are in the room could not be checked, or a moderator forced the stream's rating and the PATCH carries a different `content_rating` (resending the stored one is accepted), or a room manager sends `discoverable: true` for an unlisted stream (only the host lists it again; resending `true` for a listed stream is accepted). Nothing is stored", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 429, description = "MM_RATE_LIMITED: more than 10 edits to this stream within a minute (`too many changes to this stream; try again in a minute`, with `retry_after_ms`). Counted per stream after every MM_FORBIDDEN refusal, so a refused caller spends none of the host's edits; a PATCH with no field to change spends none either. Nothing is stored", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn update_stream_info(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateStreamInfoRequest>,
) -> Result<Json<StreamResponse>, ApiError> {
    let cfg = state.config();
    let stream_id = StreamId(id.clone());
    let mut stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Host, or room manager (PL >= 50 in the stream's Matrix room; a
    // room-v12 creator counts although power_levels never lists them).
    let room = state.db.get_room(stream.room_id).await?;
    let matrix_room_id = room.as_ref().map(|r| r.matrix_room_id.clone());
    let is_manager = match &matrix_room_id {
        Some(room_id) => state
            .hs_client
            .get_room_power(room_id)
            .await
            .map(|p| p.level_of(auth.user_id.0.as_str()) >= 50)
            .unwrap_or(false),
        None => false,
    };
    if stream.host_user_id != auth.user_id.0 && !is_manager {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the stream host or a room manager can edit stream info",
        )
        .into());
    }
    // The level of someone who left the room is still listed there.
    if stream.host_user_id != auth.user_id.0
        && let Some(room_id) = &matrix_room_id
    {
        crate::access::require_in_room(&cfg, auth.user_id.0.as_str(), room_id).await?;
    }
    // No field to change: no edit. Nothing is written or republished, and no edit is spent.
    if body.title.is_none()
        && body.category_id.is_none()
        && body.tags.is_none()
        && body.language.is_none()
        && body.content_rating.is_none()
        && body.discoverable.is_none()
    {
        return Ok(Json(stream_response(stream)));
    }
    if let Some(rating) = body.content_rating.as_deref()
        && rating != "general"
        && rating != "mature"
    {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "content_rating must be \"general\" or \"mature\"",
        )
        .into());
    }
    // A moderator-forced rating: resending the stored value (apps send their whole
    // form) is no change and is dropped; a different value refuses the whole edit
    // before anything is written. The update below still refuses a rating forced
    // after this read.
    let content_rating = match body.content_rating {
        Some(r) if stream.rating_forced && r == stream.content_rating => None,
        Some(_) if stream.rating_forced => {
            return Err(MMError::api(
                ErrorCode::Forbidden,
                "content rating is forced by a moderator",
            )
            .into());
        }
        other => other,
    };
    // Only the host relists (see `writable_discoverable`); refused before any write.
    let discoverable = writable_discoverable(
        body.discoverable,
        stream.discoverable,
        stream.host_user_id == auth.user_id.0,
    )?;
    // An edit of a live stream republishes its marker: a per-stream budget, spent by any
    // edit the caller may make (valid or not), never by a refused caller.
    if let Err(retry_after_ms) = state.stream_edit_limiter.allow(&stream.id) {
        return Err(MMError::Api {
            code: ErrorCode::RateLimited,
            message: "too many changes to this stream; try again in a minute".to_string(),
            retry_after_ms: Some(retry_after_ms),
        }
        .into());
    }
    let title = body.title.as_deref().map(valid_stream_title).transpose()?;

    if let Some(title) = title {
        state
            .db
            .update_stream_title(&stream_id, Some(title))
            .await?;
        stream.title = Some(title.to_string());
    }
    let tags = body
        .tags
        .as_ref()
        .map(|t| mm_db::models::normalise_tags(t));
    // Whether the stored switch changed, read by the write itself under the row lock.
    let mut switch_changed = false;
    if body.category_id.is_some()
        || tags.is_some()
        || body.language.is_some()
        || content_rating.is_some()
        || discoverable.is_some()
    {
        switch_changed = state
            .db
            .update_stream_metadata(
                &stream_id,
                body.category_id.unwrap_or(stream.category_id),
                tags.clone().unwrap_or_else(|| stream.tags.clone()),
                body.language
                    .clone()
                    .unwrap_or_else(|| stream.language.clone()),
                content_rating.clone(),
                discoverable,
            )
            .await?;
        if let Some(d) = discoverable {
            stream.discoverable = d;
        }
        if let Some(c) = body.category_id {
            stream.category_id = c;
        }
        if let Some(t) = tags {
            stream.tags = t;
        }
        if let Some(l) = body.language {
            stream.language = l;
        }
        if let Some(r) = content_rating {
            stream.content_rating = r;
        }
    }
    // A non-host's resent `true` was dropped and wrote nothing: answer with the switch
    // as stored now, since a host's unlist may have landed after the read above.
    if body.discoverable.is_some()
        && discoverable.is_none()
        && let Some(stored) = state.db.get_stream(&stream_id).await?
    {
        stream.discoverable = stored.discoverable;
    }

    // Followers' feed cards carry the title the stream went live with: carry the edit
    // into them. Best-effort after the stream's own write; a failure is logged only. One
    // row per follower, so the update runs in its own task and the answer does not wait
    // for it.
    let new_category = body.category_id.flatten();
    if title.is_some() || new_category.is_some() {
        let pool = state.db_pool.clone();
        let stream_id = stream.id.clone();
        let title = title.map(str::to_string);
        let body_line = title
            .as_deref()
            .map(|t| mm_matrix::events::feed_broadcast_started_body(&stream.host_user_id, Some(t)));
        tokio::spawn(async move {
            if let Err(e) = mm_db::feed_db::update_stream_feed_items(
                &pool,
                &stream_id,
                title.as_deref(),
                body_line.as_deref(),
                new_category,
            )
            .await
            {
                tracing::warn!(
                    stream_id = %stream_id,
                    error = %e,
                    "stream edit: feed items not updated"
                );
            }
        });
    }

    // Search follows every successful edit (best-effort, errors logged). Spawned right
    // after the writes, so a dropped request (or the homeserver I/O below) cannot cancel
    // it; awaited before the answer, so the answer reflects search. It reads the stream
    // as stored. Any edit carrying the switch, changed or not, reconciles the host: a
    // cleanup an overlapping edit skipped is repaired by the next one. Only a change
    // drops trending's cache. A stream without a room row can be catalogued nowhere:
    // "" makes the hook remove. A manager's resent `true` (dropped above) still
    // carried the switch, so it reconciles too.
    let switch = match body.discoverable {
        None => crate::catalogue::SwitchEdit::Absent,
        Some(_) if switch_changed => crate::catalogue::SwitchEdit::Changed,
        Some(_) => crate::catalogue::SwitchEdit::Unchanged,
    };
    let search_refresh = {
        let state = state.clone();
        let stream = stream.clone();
        let matrix_room_id = matrix_room_id.clone().unwrap_or_default();
        tokio::spawn(async move {
            crate::catalogue::on_stream_changed(&state, &stream, &matrix_room_id, switch).await;
        })
    };
    // A live stream this edit unlisted (it was listed): its go-live "started" in the
    // directory rooms gets its "ended".
    let unlisting_live =
        discoverable == Some(false) && switch_changed && stream.status == "active";
    let directory_ended = if unlisting_live {
        let duration_ms = chrono::Utc::now()
            .signed_duration_since(stream.started_at)
            .num_milliseconds()
            .max(0);
        crate::directory_announce::announce_unlisted(&state, &stream, duration_ms)
    } else {
        None
    };

    // Republish the marker (bumped generation) for live streams so the
    // change reaches viewers without a reconnect.
    if stream.status == "active"
        && let Some(room_id) = &matrix_room_id
    {
        let stored = StreamEventContent {
            stream_id: stream.id.clone(),
            status: "active".to_string(),
            host_user_id: stream.host_user_id.clone(),
            title: stream.title.clone(),
            media_type: stream.media_type.clone(),
            video_config: None,
            viewer_url: cfg
                .server
                .public_url
                .as_ref()
                .map(|u| format!("{u}/view/{}", stream.id)),
            mm_server_url: cfg.server.public_url.clone(),
            mm_matrix_server: if cfg.matrix.server_name.is_empty() {
                None
            } else {
                Some(cfg.matrix.server_name.clone())
            },
            federation_enabled: Some(cfg.federation.enabled),
            participant_count: stream.participant_count.max(0) as u32,
            e2ee_enabled: if stream.e2ee_enabled { Some(true) } else { None },
            e2ee_algorithm: stream.e2ee_algorithm.clone(),
            e2ee_key_id: stream.e2ee_key_id.clone(),
            e2ee_key_generation: stream.e2ee_key_generation,
            started_at_ms: 0,
            updated_at_ms: 0,
            marker_generation: 1,
            source: None,
            category_id: stream.category_id.map(|u| u.to_string()),
            tags: stream.tags.clone(),
            language: stream.language.clone(),
            content_rating: if stream.content_rating == "general" {
                None
            } else {
                Some(stream.content_rating.clone())
            },
        };
        let ctx = crate::stream_lifecycle::MarkerContext::from_state(&state, &cfg);
        // The fields the row does not store (`source`, `video_config`, ...) are only in
        // the marker go-live wrote: keep them. Without that marker the republish is
        // skipped, never sent short: a marker missing them would stay short (later edits
        // copy it), and a WHIP stream without `source` could no longer be ended by its
        // encoder. The edit itself is stored either way.
        let read = crate::stream_lifecycle::read_active_marker(&ctx, &stream.id, room_id).await;
        match read {
            Ok(Some(current)) => {
                let content = edited_marker_content(stored, current);
                crate::stream_lifecycle::republish_active_marker(&ctx, &stream, room_id, content)
                    .await;
            }
            Ok(None) => {
                tracing::warn!(
                    stream_id = %stream.id,
                    room_id = %room_id,
                    "stream edit: the room holds no marker of this stream; marker not republished"
                );
            }
            Err(e) => {
                tracing::warn!(
                    stream_id = %stream.id,
                    room_id = %room_id,
                    error = %e,
                    "stream edit: no active marker of this stream could be read; marker not republished"
                );
            }
        }
    }

    if let Err(e) = search_refresh.await {
        tracing::warn!(stream_id = %stream.id, error = %e, "catalogue: stream refresh task failed");
    }
    if let Some(task) = directory_ended
        && let Err(e) = task.await
    {
        tracing::warn!(stream_id = %stream.id, error = %e, "directory announce (unlisted) task failed");
    }

    Ok(Json(stream_response(stream)))
}

/// POST /streams/:id/resume -- Re-mint HOST publish credentials for an
/// existing ACTIVE stream so the original host can reconnect after an app
/// crash / network drop without orphaning or duplicating the broadcast.
///
/// Auth: the caller MUST be the stream's `host_user_id`. The stream must
/// still be `active`. Reuses the existing SFU room, mm-switch source id, and
/// Matrix state event -- a fresh SFU token + publisher token are issued for
/// the SAME room, so viewers stay connected to the existing broadcast.
///
/// Resume writes no room event and leaves the pause mark alone: comments and
/// reactions hang on the stream's `state_event_id`, which must not move. The
/// "host is back" signal is the switch's `resumed` message; the pause watcher
/// clears the mark once the switch shows media from the new source.
#[utoipa::path(
    post,
    path = "/streams/{id}/resume",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Fresh publish credentials for the still-active stream", body = CreateStreamResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the host or is suspended", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn resume_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<CreateStreamResponse>, ApiError> {
    // Parity with create_stream: suspended users may not (re)publish.
    if mm_db::moderation_db::is_user_suspended(&state.db_pool, &auth.user_id.0)
        .await
        .unwrap_or(false)
    {
        return Err(MMError::api(ErrorCode::Forbidden, "account suspended").into());
    }

    let cfg = state.config();
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Only the original host may resume.
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(ErrorCode::Forbidden, "only the stream host can resume").into());
    }
    // Cannot resume an ended stream -- the host should start a new one.
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }
    let channel = state.db.get_room(stream.room_id).await?;
    let channel = channel.as_ref().map(|room| room.matrix_room_id.as_str());
    crate::channels::refuse_if_blocked(&state.db_pool, channel).await?;

    // Reconstruct the EXISTING SFU room (sfu_room_id stores the LiveKit room
    // NAME), so the re-issued host token references the same room viewers are
    // already watching.
    let sfu_room_name = stream.sfu_room_id.clone().ok_or_else(|| {
        MMError::Internal("stream has no sfu_room_id; cannot resume".to_string())
    })?;
    let sfu_room = mm_sfu::SfuRoom {
        sfu_room_id: sfu_room_name.clone(),
        name: sfu_room_name,
        num_participants: stream.participant_count as u32,
    };

    // Fresh host SFU token (full publish permissions) for the existing room.
    let sfu_token = state
        .sfu
        .generate_token(
            &sfu_room,
            &ParticipantInfo {
                sfu_participant_id: String::new(),
                identity: auth.user_id.0.clone(),
                name: None,
            },
            ParticipantPermissions::full_host(),
        )
        .await
        .map_err(|e| MMError::Sfu(format!("{e}")))?;

    // E2EE: hand back the current key so the resuming host re-encrypts with
    // the same generation (viewers keep decrypting without a rotation).
    let e2ee_info = if stream.e2ee_enabled {
        stored_e2ee_info(&state, &stream.id).await?
    } else {
        None
    };

    // mm-switch publish hint + fresh HMAC publisher token for the SAME source
    // id. mm-switch replaces a stale publisher session on the same source id,
    // so the reconnecting host takes over cleanly.
    let (switch_url, switch_source_id, switch_publisher_token) = if state.switch_pool.is_some() {
        let public = cfg.server.public_url.as_deref().unwrap_or("");
        let source_id = mm_core::switch_client::switch_source_id(&stream.id);
        let token = cfg.advertising.switch_auth_secret_opt().map(|secret| {
            mm_core::switch_auth::generate_switch_token(secret, "publisher", &source_id, 300)
        });
        (Some(format!("{public}/_mm/switch")), Some(source_id), token)
    } else {
        (None, None, None)
    };

    tracing::info!(
        stream_id = %stream.id,
        host = %auth.user_id.0,
        "host resumed live stream"
    );

    Ok(Json(CreateStreamResponse {
        stream_id: stream.id,
        sfu_url: sfu_token.url,
        sfu_token: sfu_token.token,
        state_event_id: stream.state_event_id.unwrap_or_default(),
        e2ee: e2ee_info,
        switch_url,
        switch_source_id,
        switch_publisher_token,
    }))
}

/// POST /streams/:id/pause -- The host pauses their own live broadcast.
///
/// Marks the stream paused (reason `host`) and tells mm-switch to hold the
/// programme source. Idempotent: a repeat keeps the first `paused_since` and is not
/// counted again. No credit gate and no suspension check: pausing only stops a stream.
/// A switch failure is logged and does not fail the call: the mark stays, and the pause
/// watcher clears it within 5 s if the switch still lists the source live.
#[utoipa::path(
    post,
    path = "/streams/{id}/pause",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "The stream, paused", body = StreamResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn pause_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<StreamResponse>, ApiError> {
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(ErrorCode::Forbidden, "only the stream host can pause").into());
    }
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }

    let reason = PauseReason::Host;
    if state
        .db
        .mark_stream_paused(&stream_id, reason, chrono::Utc::now())
        .await?
    {
        mm_core::metrics_global::STREAM_PAUSES_TOTAL
            .with_label_values(&[reason.as_str()])
            .inc();
    }

    if let Some(switch) = state.origin_switch_ref() {
        let source = mm_core::switch_client::switch_source_id(&stream_id.0);
        let timeout = std::time::Duration::from_secs(crate::stream_lifecycle::SWITCH_LIST_TIMEOUT_SECS);
        match tokio::time::timeout(timeout, switch.pause_source(&source)).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                tracing::info!(
                    stream_id = %stream_id.0,
                    "mm-switch does not know the source (404); the mark stays"
                );
            }
            Ok(Err(e)) => {
                tracing::warn!(stream_id = %stream_id.0, error = %e, "mm-switch pause failed");
            }
            Err(_) => {
                tracing::warn!(stream_id = %stream_id.0, "mm-switch pause timed out");
            }
        }
    } else {
        tracing::debug!(stream_id = %stream_id.0, "no mm-switch configured; pause is a mark only");
    }

    // Re-read: a repeat must answer the stored mark, not this call's clock.
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;
    Ok(Json(stream_response(stream)))
}

/// Mint the join credentials of a viewer who has just taken `seat` on an
/// already-authorized stream: join metrics, SFU viewer token, the
/// current E2EE key, and the mm-switch viewer fields. Shared by the member
/// join (`POST /streams/{id}/join`, after [`authorize_viewer`]) and the
/// public share-link join (`POST /streams/{id}/public-join`, after
/// [`authorize_public_viewer`], with the seat of `guest:{grant_id}:{join}`),
/// so both return the identical [`JoinStreamResponse`] shape. Authorization
/// is the caller's job; this must only run for an admitted viewer.
/// The identity the switch viewer is keyed by.
///
/// The viewer id is derived from the participant's user id verbatim, for
/// members and share-link guests alike: members keep their bare Matrix id
/// (the shipped apps receive switch viewer ids derived from it, and ad
/// switching re-derives the same id), and each public join mints a fresh
/// `guest:{grant}:{join}` user id, so every browser on a link is its own
/// switch viewer — no shared canvas, no session displacement, and the fleet
/// census counts browsers instead of links.
async fn issue_viewer_join(
    state: &SharedState,
    cfg: &mm_core::config::Config,
    stream: &mm_db::models::Stream,
    seat: TakenSeat,
) -> Result<JoinStreamResponse, ApiError> {
    let TakenSeat { participant, took } = seat;
    let user_id = &participant.user_id;

    // Record participant join metrics.
    state.metrics.participant_joins_total.inc();
    state.metrics.participant_count.inc();
    state
        .metrics
        .join_latency_seconds
        .observe(took.as_secs_f64());

    // Build SFU room info from stream. The sfu_room_id column stores the
    // LiveKit room NAME (not the internal SID) so the viewer's token
    // references the same room the host created.
    // Viewers connect directly to the LiveKit room.
    // mm-switch relay routing is WIP — disabled until RTP forwarding is stable.
    let sfu_room_name = stream.sfu_room_id.clone().unwrap_or_else(|| {
        tracing::warn!(stream_id = %stream.id, "stream has no sfu_room_id, viewer may fail to connect");
        stream.id.clone()
    });
    let sfu_room = mm_sfu::SfuRoom {
        sfu_room_id: sfu_room_name.clone(),
        name: sfu_room_name,
        num_participants: stream.participant_count as u32,
    };

    // Generate SFU token with subscriber (viewer) permissions. LiveKit shows this identity
    // to everyone in the room. A guest gets the whole alias, not the short label: LiveKit
    // disconnects a participant when another one joins under the same identity.
    let sfu_token = state
        .sfu
        .generate_token(
            &sfu_room,
            &ParticipantInfo {
                sfu_participant_id: participant.id.clone(),
                identity: guest_alias(user_id).unwrap_or_else(|| user_id.clone()),
                name: None,
            },
            ParticipantPermissions::viewer(),
        )
        .await
        .map_err(|e| MMError::Sfu(format!("{e}")))?;

    // If the stream is E2EE-enabled, include the current key so the joining
    // client can decrypt media.
    let e2ee_info = if stream.e2ee_enabled {
        state.db.get_stream_e2ee_key(&stream.id).await?.map(
            |(key_id, generation, key_b64, algorithm)| E2eeStreamInfo {
                enabled: true,
                algorithm,
                key_id,
                key_generation: generation,
                key_b64,
            },
        )
    } else {
        None
    };

    let (switch_url, switch_source_id, switch_viewer_id, switch_viewer_token) = if state.switch_pool.is_some() {
        let public = cfg.server.public_url.as_deref().unwrap_or("");
        // Deterministic, unique viewer id the SDK MUST use. Ties the
        // WebRTC viewer to the mm-core participant record so ad switching
        // and cleanup can target it. The user id is already unique per
        // browser (`guest:{grant}:{join}` for share-link guests), so deriving
        // verbatim keeps each browser its own switch viewer.
        let vid = mm_core::switch_client::switch_viewer_id(&stream.id, user_id);
        let token = cfg.advertising.switch_auth_secret_opt().map(|secret| {
            mm_core::switch_auth::generate_switch_token(secret, "viewer", &vid, 300)
        });
        // FR-346: when the proxy is on, the client talks to mm-core and mm-core
        // forwards to whichever node holds the viewer — which is what lets a
        // multi-node fleet serve the apps already in both stores with no update.
        // Off by default: this is the code path every viewer join traverses.
        // Decided per stream: one that started in a relay state keeps the proxy
        // (where its relays are) after the setting moved. The stored state is on
        // the row already in hand, so this costs no extra read.
        let switch_base = crate::switch_proxy::viewer_switch_url(
            public,
            &stream.id,
            mm_core::config::MediaPath::parse(&stream.media_path)
                .unwrap_or(mm_core::config::MediaPath::Core),
            cfg,
        );
        (
            Some(switch_base),
            Some(mm_core::switch_client::switch_source_id(&stream.id)),
            Some(vid),
            token,
        )
    } else {
        (None, None, None, None)
    };

    Ok(JoinStreamResponse {
        sfu_url: sfu_token.url,
        sfu_token: sfu_token.token,
        participant_id: participant.id,
        e2ee: e2ee_info,
        switch_url,
        switch_source_id,
        switch_viewer_id,
        switch_viewer_token,
    })
}

/// POST /streams/:id/join -- Join as viewer (returns SFU token). Requires auth.
///
/// 1. Admits the caller through [`authorize_viewer`]: membership (anyone but
///    the host and members of its room gets 404), not ended, neither suspended
///    nor blocked by the host, the content and tier gates, and capacity.
/// 2. Takes a seat.
/// 3. Generates SFU token with subscriber permissions.
/// 4. Returns SFU URL + token + participant ID.
#[utoipa::path(
    post,
    path = "/streams/{id}/join",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Viewer credentials for the stream", body = JoinStreamResponse),
        (status = 401, description = "Missing/invalid MM JWT; or MM_FORBIDDEN: the caller's account is suspended, or the host has blocked them, or the caller is the host", body = ErrorResponse),
        (status = 402, description = "Stream is tier-gated and the caller is not entitled", body = ErrorResponse),
        (status = 403, description = "The caller's tier lacks can_join_live, or is below the stream's content gate", body = ErrorResponse),
        (status = 404, description = "Stream not found, or the caller is neither its host nor in its room", body = ErrorResponse),
        (status = 409, description = "Every seat is taken and the caller holds none", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
        (status = 503, description = "MM_HOMESERVER_UNREACHABLE: the homeserver does not say whether the caller is in the stream's room. Try again", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn join_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<JoinStreamResponse>, ApiError> {
    let cfg = state.config();
    // Membership, ended, content gate, tier gate, capacity: the same gate the
    // fleet viewer proxy applies to the offer.
    let stream = authorize_viewer(&ViewerGate::from_state(&state, &cfg), &id, &auth.user_id).await?;

    let seat = take_viewer_seat(state.db.as_ref(), &stream.id, &auth.user_id).await?;
    let joined = issue_viewer_join(&state, &cfg, &stream, seat).await?;

    // If this user lives on a different homeserver than the local one,
    // treat it as a federated join so we can track cross-server usage.
    // The MM JWT was already issued after validating the caller's OpenID
    // token against their homeserver, so we trust the user_id here.
    // Auth-only: a public share-link guest has no homeserver.
    let user_server = extract_server_from_user_id(&auth.user_id.0);
    let local_server = cfg.matrix.server_name.as_str();
    if !user_server.is_empty() && !local_server.is_empty() && user_server != local_server {
        state.metrics.federated_joins_total.inc();
        tracing::info!(
            user_id = %auth.user_id.0,
            user_server,
            local_server,
            stream_id = %stream.id,
            "federated join"
        );
    }

    Ok(Json(joined))
}

// ---------------------------------------------------------------------------
// Share links: the host mints/revokes public share grants for a stream, and
// an anonymous holder of a live grant joins as a viewer.
// ---------------------------------------------------------------------------

/// Request body for `POST /streams/{id}/share-grants`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateShareGrantRequest {
    /// Grant lifetime in seconds. Defaults to 86400 (24h) and is clamped
    /// to 60..=2592000 (1 minute..=30 days).
    pub ttl_secs: Option<i64>,
    /// New standing link-access posture for the stream: `"members"` or
    /// `"public"`. When present it is applied before the grant is minted.
    pub link_access: Option<String>,
    /// One of the 4 share-link types (V060): `SHARE_FOR_ALL_FREE` and
    /// `SHARE_FOR_ALL_PAID` admit unlimited viewers; `SINGLE_SHARE_FREE`
    /// and `SINGLE_SHARE_PAID` admit exactly one connection and expire
    /// as soon as it connects. `*_PAID` viewers first settle the
    /// target's Lightning paywall price; `*_FREE` viewers never pay,
    /// even for a priced target. Absent, the type follows the target's
    /// price: priced mints `SHARE_FOR_ALL_PAID`, unpriced
    /// `SHARE_FOR_ALL_FREE` (the pre-V060 behavior).
    pub share_type: Option<String>,
    /// New anonymous Lightning paywall price in sats for the target.
    /// When present it is applied before the grant is minted (like
    /// `link_access`; requires monetization, must be positive) — the
    /// one-call way to mint a `*_PAID` link for an unpriced target.
    pub paywall_price_sats: Option<i64>,
}

/// Resolve a mint's [`ShareType`]: the requested type, or the
/// price-derived default when absent
/// ([`ShareType::default_for_price`]). A noncanonical value is 400,
/// and a `*_PAID` type without a positive effective price is 400 —
/// it would mint a "paid" link nothing can ever charge for. Validated
/// before any mutation, so a refused mint changes nothing.
fn resolve_share_type(
    requested: Option<&str>,
    effective_price_sats: Option<i64>,
) -> Result<mm_db::share_grants_db::ShareType, ApiError> {
    use mm_db::share_grants_db::ShareType;
    let share_type = match requested {
        Some(s) => ShareType::parse(s).ok_or_else(|| {
            MMError::api(
                ErrorCode::InvalidRequest,
                "share_type must be one of SHARE_FOR_ALL_FREE, SHARE_FOR_ALL_PAID, \
                 SINGLE_SHARE_FREE, SINGLE_SHARE_PAID",
            )
        })?,
        None => ShareType::default_for_price(effective_price_sats),
    };
    if share_type.is_paid() && effective_price_sats.filter(|p| *p > 0).is_none() {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            format!(
                "{} needs a Lightning paywall price: set paywall_price_sats \
                 on the target (or in this request) first",
                share_type.as_str()
            ),
        )
        .into());
    }
    Ok(share_type)
}

#[cfg(test)]
mod share_type_tests {
    use super::{effective_paywall_price, resolve_share_type};
    use mm_core::error::{ErrorCode, MMError};
    use mm_db::share_grants_db::{ShareGrant, ShareType};

    fn resolved(r: Result<ShareType, crate::error::ApiError>) -> ShareType {
        // ApiError has no Debug, so no .unwrap() on these results.
        match r {
            Ok(t) => t,
            Err(e) => panic!("expected a share type, got refusal {:?}", e.0),
        }
    }

    fn refusal_code(r: Result<ShareType, crate::error::ApiError>) -> ErrorCode {
        match r {
            Err(e) => match e.0 {
                MMError::Api { code, .. } => code,
                other => panic!("expected an API error, got {other:?}"),
            },
            Ok(t) => panic!("expected a refusal, got {t:?}"),
        }
    }

    fn grant(share_type: ShareType) -> ShareGrant {
        ShareGrant {
            id: uuid::Uuid::new_v4(),
            kind: "stream".to_string(),
            target_id: "stream-1".to_string(),
            created_by: "@host:hs".to_string(),
            expires_at: chrono::Utc::now(),
            revoked_at: None,
            created_at: chrono::Utc::now(),
            last_used_at: None,
            share_type: share_type.as_str().to_string(),
            consumed_at: None,
        }
    }

    #[test]
    fn explicit_types_resolve_and_paid_needs_a_price() {
        for t in ShareType::ALL {
            assert_eq!(resolved(resolve_share_type(Some(t.as_str()), Some(250))), t);
        }
        for paid in [ShareType::ShareForAllPaid, ShareType::SingleSharePaid] {
            assert_eq!(
                refusal_code(resolve_share_type(Some(paid.as_str()), None)),
                ErrorCode::InvalidRequest
            );
            assert_eq!(
                refusal_code(resolve_share_type(Some(paid.as_str()), Some(0))),
                ErrorCode::InvalidRequest
            );
        }
        for free in [ShareType::ShareForAllFree, ShareType::SingleShareFree] {
            assert_eq!(
                resolved(resolve_share_type(Some(free.as_str()), None)),
                free
            );
        }
    }

    #[test]
    fn noncanonical_share_type_is_a_400() {
        for bad in ["SHARE_FOR_ALL_PAIED", "SINGLE_SHRE_FREE", "free", ""] {
            assert_eq!(
                refusal_code(resolve_share_type(Some(bad), Some(1))),
                ErrorCode::InvalidRequest,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn absent_share_type_derives_from_the_price() {
        assert_eq!(
            resolved(resolve_share_type(None, None)),
            ShareType::ShareForAllFree
        );
        assert_eq!(
            resolved(resolve_share_type(None, Some(250))),
            ShareType::ShareForAllPaid
        );
    }

    #[test]
    fn free_links_charge_nothing_and_paid_links_charge_the_target_price() {
        for free in [ShareType::ShareForAllFree, ShareType::SingleShareFree] {
            assert_eq!(effective_paywall_price(&grant(free), Some(250)), None);
            assert_eq!(effective_paywall_price(&grant(free), None), None);
        }
        for paid in [ShareType::ShareForAllPaid, ShareType::SingleSharePaid] {
            assert_eq!(effective_paywall_price(&grant(paid), Some(250)), Some(250));
            assert_eq!(effective_paywall_price(&grant(paid), None), None);
        }
    }
}

/// Response for `POST /streams/{id}/share-grants`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ShareGrantResponse {
    pub grant_id: String,
    pub stream_id: String,
    /// Grant expiry, RFC 3339.
    pub expires_at: String,
    pub link_access: String,
    /// The minted link's type (V060): one of `SHARE_FOR_ALL_FREE`,
    /// `SHARE_FOR_ALL_PAID`, `SINGLE_SHARE_FREE`, `SINGLE_SHARE_PAID`.
    pub share_type: String,
    /// What a holder of *this link* pays in sats: the stream's
    /// Lightning paywall price for a `*_PAID` link, `null` for a
    /// `*_FREE` link (even when the stream itself is priced).
    pub paywall_price_sats: Option<i64>,
}

/// Response for `POST /recordings/{recording_id}/share-grants`. The
/// recording counterpart of [`ShareGrantResponse`], which names a
/// `stream_id` and so cannot be reused here.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RecordingShareGrantResponse {
    pub grant_id: String,
    pub recording_id: String,
    /// Grant expiry, RFC 3339.
    pub expires_at: String,
    pub link_access: String,
    /// The minted link's type (V060): one of `SHARE_FOR_ALL_FREE`,
    /// `SHARE_FOR_ALL_PAID`, `SINGLE_SHARE_FREE`, `SINGLE_SHARE_PAID`.
    pub share_type: String,
    /// What a holder of *this link* pays in sats: the recording's
    /// Lightning paywall price for a `*_PAID` link, `null` for a
    /// `*_FREE` link (even when the recording itself is priced).
    pub paywall_price_sats: Option<i64>,
}

/// Response for `DELETE /streams/{id}/share-grants/{grant_id}`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RevokeShareGrantResponse {
    pub revoked: bool,
}

/// Request body for `POST /streams/{id}/public-join`, and likewise for
/// `POST /streams/{id}/public-view` and
/// `POST /recordings/{recording_id}/public-view`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PublicJoinRequest {
    /// The share grant id from the share link.
    pub grant_id: String,
    /// Bearer access token minted when a Lightning paywall claim for
    /// this grant settled (V059). Only needed for priced targets;
    /// the server stores just its SHA-256 hash.
    #[serde(default)]
    pub access_token: Option<String>,
}

/// POST /streams/{id}/share-grants -- Mint a public share link for a
/// stream. Requires auth; host only.
///
/// 1. The caller must see the stream ([`visible_stream_or_404`]) and be its
///    host, else 403.
/// 2. `share_type`, when given, must be one of the 4 types (else 400);
///    a `*_PAID` type needs an effective paywall price — the stream's,
///    or `paywall_price_sats` in the same request (else 400). All of
///    this validates before anything is mutated.
/// 3. `link_access` and `paywall_price_sats`, when given, are applied
///    (`link_access` must be `"members"` or `"public"`, else 400).
/// 4. The effective posture must be `"public"` (else 400): a grant for a
///    members-only stream would authorize no one.
#[utoipa::path(
    post,
    path = "/streams/{id}/share-grants",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = CreateShareGrantRequest,
    responses(
        (status = 200, description = "Share grant minted", body = ShareGrantResponse),
        (status = 400, description = "link_access is not \"members\"/\"public\", share_type is not one of the 4 types, a paid type has no paywall price, or the stream's link access is not public", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the stream host", body = ErrorResponse),
        (status = 404, description = "Stream not found, or the caller is neither its host nor in its room", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn create_share_grant(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<CreateShareGrantRequest>,
) -> Result<Json<ShareGrantResponse>, ApiError> {
    let stream = visible_stream_or_404(&state, &id, &auth.user_id).await?;
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can create share links",
        )
        .into());
    }

    let ttl_secs = body.ttl_secs.unwrap_or(86_400).clamp(60, 2_592_000);

    // The price this mint will leave on the stream, and the link type
    // it implies — validated before any mutation.
    let effective_price = body.paywall_price_sats.or(stream.paywall_price_sats);
    let share_type = resolve_share_type(body.share_type.as_deref(), effective_price)?;

    let mut link_access = stream.link_access.clone();
    if let Some(requested) = body.link_access.as_deref() {
        if requested != "members" && requested != "public" {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "link_access must be \"members\" or \"public\"",
            )
            .into());
        }
        sqlx::query("UPDATE mm_streams SET link_access = $1 WHERE id = $2")
            .bind(requested)
            .bind(&stream.id)
            .execute(&state.db_pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        link_access = requested.to_string();
    }
    if let Some(price) = body.paywall_price_sats {
        set_paywall_price(&state, "mm_streams", &stream.id, Some(price)).await?;
    }
    if link_access != "public" {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "stream link_access must be \"public\" to create a share link",
        )
        .into());
    }

    let grant_id = mm_db::share_grants_db::new_share_grant_id();
    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(ttl_secs);
    mm_db::share_grants_db::insert_share_grant(
        &state.db_pool,
        &grant_id,
        "stream",
        &stream.id,
        &auth.user_id.0,
        expires_at,
        share_type,
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(ShareGrantResponse {
        grant_id,
        stream_id: stream.id.clone(),
        expires_at: expires_at.to_rfc3339(),
        link_access,
        share_type: share_type.as_str().to_string(),
        paywall_price_sats: if share_type.is_paid() {
            effective_price
        } else {
            None
        },
    }))
}

/// DELETE /streams/{id}/share-grants/{grant_id} -- Revoke a stream's
/// share link. Requires auth; host only. Revoking an already-revoked
/// grant still succeeds.
#[utoipa::path(
    delete,
    path = "/streams/{id}/share-grants/{grant_id}",
    tag = "streams",
    params(
        ("id" = String, Path, description = "Stream id"),
        ("grant_id" = String, Path, description = "Share grant id"),
    ),
    responses(
        (status = 200, description = "Share grant revoked", body = RevokeShareGrantResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the stream host", body = ErrorResponse),
        (status = 404, description = "Stream not found, or no such share grant for this stream", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn delete_share_grant(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path((id, grant_id)): Path<(String, String)>,
) -> Result<Json<RevokeShareGrantResponse>, ApiError> {
    let stream = visible_stream_or_404(&state, &id, &auth.user_id).await?;
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can revoke share links",
        )
        .into());
    }

    let grant = mm_db::share_grants_db::grant_by_id(&state.db_pool, &grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "share grant not found"))?;
    if grant.kind != "stream" || grant.target_id != stream.id {
        return Err(MMError::api(ErrorCode::NotFound, "share grant not found").into());
    }

    mm_db::share_grants_db::revoke_share_grant(&state.db_pool, &grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(RevokeShareGrantResponse { revoked: true }))
}

/// POST /streams/{id}/public-join -- Join as an anonymous viewer via a
/// share link. No auth: the grant id in the body is the credential.
///
/// 1. Admits the caller through [`authorize_public_viewer`]: a public
///    stream, a live grant for it, not ended, no subscription gate, the
///    Lightning paywall settled when the stream is priced, capacity.
/// 2. Seats the viewer as `guest:{grant_id}:{join}` (one seat per browser)
///    and returns the same credentials as the member join
///    ([`issue_viewer_join`]).
#[utoipa::path(
    post,
    path = "/streams/{id}/public-join",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PublicJoinRequest,
    responses(
        (status = 200, description = "Viewer credentials for the stream", body = JoinStreamResponse),
        (status = 402, description = "Stream is subscription-gated (MM_CONTENT_GATED), or priced and unpaid (MM_PAYMENT_REQUIRED)", body = ErrorResponse),
        (status = 404, description = "Stream not found, not public, or the grant is unknown, revoked, expired, or for another stream", body = ErrorResponse),
        (status = 409, description = "Every seat is taken", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
        (status = 429, description = "Too many new viewers over this link in the last minute", body = ErrorResponse),
    ),
)]
async fn public_join(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<PublicJoinRequest>,
) -> Result<Json<JoinStreamResponse>, ApiError> {
    let cfg = state.config();
    let (stream, seat) = authorize_public_viewer(
        &ViewerGate::from_state(&state, &cfg),
        &id,
        &body.grant_id,
        body.access_token.as_deref(),
    )
    .await?;
    let joined = issue_viewer_join(&state, &cfg, &stream, seat).await?;
    Ok(Json(joined))
}

/// POST /streams/{id}/public-view -- Stream info for an anonymous
/// share-link holder. No auth: the grant id in the body is the credential.
///
/// Admits the caller through [`authorize_public_stream_info`]: a public
/// stream and a live grant for it, no subscription gate. A Lightning
/// price does not block info — the response carries
/// `paywall_price_sats` for the paywall sheet. Unlike `public-join` an
/// ended stream is still viewable here (info only — the viewer shows its
/// ended state), and reading info stamps nothing and takes no seat, so
/// polling clients can call this while waiting for the stream to start.
/// Returns the same [`StreamResponse`] as the member GET.
#[utoipa::path(
    post,
    path = "/streams/{id}/public-view",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PublicJoinRequest,
    responses(
        (status = 200, description = "Stream details for the share-link holder", body = StreamResponse),
        (status = 402, description = "Stream is subscription-gated; anonymous viewers cannot subscribe", body = ErrorResponse),
        (status = 404, description = "Stream not found, not public, or the grant is unknown, revoked, expired, or for another stream", body = ErrorResponse),
    ),
)]
async fn public_view_stream(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<PublicJoinRequest>,
) -> Result<Json<StreamResponse>, ApiError> {
    let cfg = state.config();
    let stream = authorize_public_stream_info(
        &ViewerGate::from_state(&state, &cfg),
        &id,
        &body.grant_id,
    )
    .await?;
    Ok(Json(stream_response(stream)))
}

// ---------------------------------------------------------------------------
// Share links (recordings): the host mints/revokes public share grants for
// a recording, and an anonymous holder of a live grant views it. The
// recording counterparts of the stream handlers above.
// ---------------------------------------------------------------------------

/// The recording `recording_id`, if `caller` may see it
/// ([`recording_visible_to`]). A recording the caller may not see — or a
/// deleted one — is reported exactly like one that does not exist: 404.
/// The recording counterpart of [`visible_stream_or_404`], for the
/// share-grant mint/revoke handlers (the member recording GET inlines
/// these checks).
async fn visible_recording_or_404(
    state: &SharedState,
    recording_id: &str,
    caller: &mm_core::types::UserId,
) -> Result<Recording, ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, "recording not found");
    let recording = state
        .db
        .get_recording(recording_id)
        .await?
        .ok_or_else(not_found)?;
    if recording.status == RecordingStatus::Deleted.as_str() {
        return Err(not_found().into());
    }
    let cfg = state.config();
    let visible = recording_visible_to(
        state.db.as_ref(),
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &recording,
        caller,
    )
    .await?;
    if !visible {
        return Err(not_found().into());
    }
    Ok(recording)
}

/// POST /recordings/{recording_id}/share-grants -- Mint a public share
/// link for a recording. Requires auth; host only.
///
/// 1. The caller must see the recording ([`visible_recording_or_404`])
///    and be its host, else 403.
/// 2. `share_type`, when given, must be one of the 4 types (else 400);
///    a `*_PAID` type needs an effective paywall price — the
///    recording's, or `paywall_price_sats` in the same request (else
///    400). All of this validates before anything is mutated.
/// 3. `link_access` and `paywall_price_sats`, when given, are applied
///    (`link_access` must be `"members"` or `"public"`, else 400).
/// 4. The effective posture must be `"public"` (else 400): a grant for a
///    members-only recording would authorize no one.
#[utoipa::path(
    post,
    path = "/recordings/{recording_id}/share-grants",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = CreateShareGrantRequest,
    responses(
        (status = 200, description = "Share grant minted", body = RecordingShareGrantResponse),
        (status = 400, description = "link_access is not \"members\"/\"public\", share_type is not one of the 4 types, a paid type has no paywall price, or the recording's link access is not public", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the recording host", body = ErrorResponse),
        (status = 404, description = "Recording not found, or the caller is neither its host nor in its room", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn create_recording_share_grant(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    Json(body): Json<CreateShareGrantRequest>,
) -> Result<Json<RecordingShareGrantResponse>, ApiError> {
    let recording = visible_recording_or_404(&state, &recording_id, &auth.user_id).await?;
    if recording.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the recording host can create share links",
        )
        .into());
    }

    let ttl_secs = body.ttl_secs.unwrap_or(86_400).clamp(60, 2_592_000);

    // The price this mint will leave on the recording, and the link
    // type it implies — validated before any mutation.
    let effective_price = body.paywall_price_sats.or(recording.paywall_price_sats);
    let share_type = resolve_share_type(body.share_type.as_deref(), effective_price)?;

    let mut link_access = recording.link_access.clone();
    if let Some(requested) = body.link_access.as_deref() {
        if requested != "members" && requested != "public" {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "link_access must be \"members\" or \"public\"",
            )
            .into());
        }
        sqlx::query("UPDATE mm_recordings SET link_access = $1 WHERE id = $2")
            .bind(requested)
            .bind(&recording.id)
            .execute(&state.db_pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
        link_access = requested.to_string();
    }
    if let Some(price) = body.paywall_price_sats {
        set_paywall_price(&state, "mm_recordings", &recording.id, Some(price)).await?;
    }
    if link_access != "public" {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "recording link_access must be \"public\" to create a share link",
        )
        .into());
    }

    let grant_id = mm_db::share_grants_db::new_share_grant_id();
    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(ttl_secs);
    mm_db::share_grants_db::insert_share_grant(
        &state.db_pool,
        &grant_id,
        "recording",
        &recording.id,
        &auth.user_id.0,
        expires_at,
        share_type,
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(RecordingShareGrantResponse {
        grant_id,
        recording_id: recording.id.clone(),
        expires_at: expires_at.to_rfc3339(),
        link_access,
        share_type: share_type.as_str().to_string(),
        paywall_price_sats: if share_type.is_paid() {
            effective_price
        } else {
            None
        },
    }))
}

/// DELETE /recordings/{recording_id}/share-grants/{grant_id} -- Revoke a
/// recording's share link. Requires auth; host only. Revoking an
/// already-revoked grant still succeeds.
#[utoipa::path(
    delete,
    path = "/recordings/{recording_id}/share-grants/{grant_id}",
    tag = "recordings",
    params(
        ("recording_id" = String, Path, description = "Recording id"),
        ("grant_id" = String, Path, description = "Share grant id"),
    ),
    responses(
        (status = 200, description = "Share grant revoked", body = RevokeShareGrantResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the recording host", body = ErrorResponse),
        (status = 404, description = "Recording not found, or no such share grant for this recording", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn delete_recording_share_grant(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path((recording_id, grant_id)): Path<(String, String)>,
) -> Result<Json<RevokeShareGrantResponse>, ApiError> {
    let recording = visible_recording_or_404(&state, &recording_id, &auth.user_id).await?;
    if recording.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the recording host can revoke share links",
        )
        .into());
    }

    let grant = mm_db::share_grants_db::grant_by_id(&state.db_pool, &grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "share grant not found"))?;
    if grant.kind != "recording" || grant.target_id != recording.id {
        return Err(MMError::api(ErrorCode::NotFound, "share grant not found").into());
    }

    mm_db::share_grants_db::revoke_share_grant(&state.db_pool, &grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(Json(RevokeShareGrantResponse { revoked: true }))
}

/// POST /recordings/{recording_id}/public-view -- View a recording as an
/// anonymous share-link holder. No auth: the grant id in the body is the
/// credential.
///
/// Admits the caller through [`authorize_public_recording`] (a public
/// recording, a live grant for it, no subscription gate) and returns the
/// same [`RecordingResponse`] as the member GET, minus the ad policy
/// (there is no viewer identity to decide ads for). When the recording
/// is Lightning-priced and the caller has not paid, the gate's
/// `MM_PAYMENT_REQUIRED` refusal becomes a 200 with the playable URLs
/// and captions withheld ([`RecordingResponse::withhold_url`]) — the
/// metadata (title, thumbnail, `paywall_price_sats`) is what the viewer
/// renders the paywall tile from. Every other refusal stays an error.
#[utoipa::path(
    post,
    path = "/recordings/{recording_id}/public-view",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = PublicJoinRequest,
    responses(
        (status = 200, description = "Recording details for the share-link holder; playable URLs withheld while a Lightning price is unpaid", body = RecordingResponse),
        (status = 402, description = "Recording is subscription-gated; anonymous viewers cannot subscribe", body = ErrorResponse),
        (status = 404, description = "Recording not found, not public, or the grant is unknown, revoked, expired, or for another recording", body = ErrorResponse),
    ),
)]
async fn public_view_recording(
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    Json(body): Json<PublicJoinRequest>,
) -> Result<Json<RecordingResponse>, ApiError> {
    let cfg = state.config();
    let gate = ViewerGate::from_state(&state, &cfg);
    let recording = match authorize_public_recording(
        &gate,
        &recording_id,
        &body.grant_id,
        body.access_token.as_deref(),
    )
    .await
    {
        Ok(recording) => recording,
        Err(err)
            if matches!(
                &err.0,
                MMError::Api { code: ErrorCode::PaymentRequired, .. }
            ) =>
        {
            // Unpaid priced recording: metadata only. The full gate
            // already passed the 404 and subscription checks to reach
            // the paywall, so the 404-only fetch cannot widen access.
            // The price on it is the paid link's charge (this refusal
            // only happens for a `*_PAID` grant), so it rides as-is.
            let (recording, _grant) =
                public_recording_or_404(&gate, &recording_id, &body.grant_id).await?;
            let links = RecordingLinks::from_config(&cfg);
            return Ok(Json(
                RecordingResponse::from_recording(recording, &links).withhold_url(),
            ));
        }
        Err(err) => return Err(err),
    };

    // Ready caption tracks (V057). Degrades to no tracks on failure — the
    // recording itself must stay servable when captions are unavailable.
    let caption_tracks = match state.db.get_ready_caption_tracks(&[recording.id.clone()]).await {
        Ok(tracks) => tracks,
        Err(e) => {
            tracing::warn!(recording_id = %recording.id, error = %e,
                "recording public view: caption tracks unavailable, serving without them");
            Vec::new()
        }
    };
    let links = RecordingLinks::from_config(&cfg);
    let resp = RecordingResponse::from_recording(recording.clone(), &links)
        .with_captions(&recording, &links, &caption_tracks);

    Ok(Json(resp))
}

// ---------------------------------------------------------------------------
// Share-link Lightning paywall (slice 2, V059): the host prices a stream
// or recording in sats; an anonymous share-link viewer pays a BOLT11
// invoice (LNURL-pay to the host's own Lightning address; a host without
// one is refused). The money never passes through this server. It learns
// of a payment in two ways: it asks the creator's wallet service, when
// that can be asked (LUD-21), or the viewer brings the invoice preimage.
// Both count only with SHA256(preimage) == payment_hash, the same
// cryptographic proof as donations. A settled claim opens the target for
// whoever holds its secret (only the hash is stored), via
// require_paywall_admission: the browser makes the secret before paying,
// so it can ask again when an answer gets lost. (A link for one viewer
// is used up by the first view all the same, also for whoever paid.)
// Claims live in mm_paywall_claims on the server's own pool, like share
// grants; invoice creation needs the payment rails, so it (and setting a
// price) requires monetization — clearing a price never does.
// ---------------------------------------------------------------------------

/// How long the page waits for a payment at most. An invoice names its own end (minutes to 30
/// days, by wallet service), and a claim ends with it, but not later than this. A payment that
/// comes after it still counts.
const PAYWALL_CLAIM_MAX_HOURS: i64 = 24;

/// Nothing is sold over a link that ends sooner than this: the payment would open little or
/// nothing.
const PAYWALL_LINK_MIN_LEFT_MINS: i64 = 10;

/// New invoices over one link in a minute, for one visitor and for all. Every invoice is two
/// requests to the creator's wallet service, and later its status one more now and then. One
/// visitor has less, so that a script does not take the invoices of everybody else.
const PAYWALL_INVOICES_PER_VISITOR: u32 = 10;
const PAYWALL_INVOICES_PER_LINK: u32 = 120;

/// How many questions whether something is paid are open at the same time: for one creator, so
/// that a wallet service that hangs holds up nobody else, and for all. Who finds no place asks
/// again in a moment.
const PAYWALL_QUESTIONS_PER_CREATOR: usize = 4;
const PAYWALL_QUESTIONS_AT_ONCE: usize = 64;

/// A place for one question to a creator's wallet service, given back when it is dropped.
struct WalletQuestion(String);

impl WalletQuestion {
    fn open() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, usize>> {
        static OPEN: std::sync::Mutex<std::collections::BTreeMap<String, usize>> =
            std::sync::Mutex::new(std::collections::BTreeMap::new());
        OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn start(creator: &str) -> Option<Self> {
        let mut open = Self::open();
        let theirs = open.get(creator).copied().unwrap_or_default();
        if theirs >= PAYWALL_QUESTIONS_PER_CREATOR
            || open.values().sum::<usize>() >= PAYWALL_QUESTIONS_AT_ONCE
        {
            return None;
        }
        open.insert(creator.to_owned(), theirs + 1);
        Some(Self(creator.to_owned()))
    }
}

impl Drop for WalletQuestion {
    fn drop(&mut self) {
        let mut open = Self::open();
        match open.get_mut(&self.0) {
            Some(more) if *more > 1 => *more -= 1,
            _ => drop(open.remove(&self.0)),
        }
    }
}

/// Request body for `PUT /streams/{id}/paywall` and
/// `PUT /recordings/{recording_id}/paywall`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SetPaywallPriceRequest {
    /// Anonymous share-link price in sats. `null` (or absent) clears
    /// the paywall; a value must be positive.
    pub paywall_price_sats: Option<i64>,
}

/// Response for `PUT /streams/{id}/paywall`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StreamPaywallPriceResponse {
    pub stream_id: String,
    pub paywall_price_sats: Option<i64>,
}

/// Response for `PUT /recordings/{recording_id}/paywall`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RecordingPaywallPriceResponse {
    pub recording_id: String,
    pub paywall_price_sats: Option<i64>,
}

/// Request body for the paywall invoice endpoints
/// (`POST /streams/{id}/paywall/invoice`,
/// `POST /recordings/{recording_id}/paywall/invoice`).
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PaywallInvoiceRequest {
    /// The share grant id from the share link.
    pub grant_id: String,
    /// A secret the viewer's browser has just made and keeps: 32 to 128 letters, digits, `-`
    /// or `_`. It becomes the access token as soon as the invoice is paid. Without it the
    /// answer that settles the claim carries a token, once.
    #[serde(default)]
    pub access_token: Option<String>,
}

/// A fresh paywall claim and the invoice that settles it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PaywallInvoiceResponse {
    pub claim_id: String,
    /// BOLT11 invoice for exactly `amount_sats` (amount-asserted by the
    /// server before it is handed out).
    pub bolt11: String,
    pub payment_hash: String,
    pub amount_sats: i64,
    /// Until when the invoice can be paid, RFC 3339.
    pub expires_at: String,
    /// The same in seconds from now, for a viewer whose clock is wrong.
    pub payable_for_secs: i64,
    /// When the link ends, RFC 3339. Afterwards it opens nothing any more, paid or not.
    pub link_ends_at: String,
    /// The link is for one viewer: it opens once, and not again after that.
    pub single_use: bool,
    /// The creator's wallet service can be asked whether the invoice is paid, so the status
    /// route will tell. When it cannot, only the preimage from the paying wallet proves the
    /// payment: say so before the viewer pays.
    pub wallet_confirms: bool,
    /// The invoice came from a mock provider (sandbox); clients must
    /// badge it, never present it as real money.
    pub is_mock: bool,
}

/// Request body for the paywall proof endpoints.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PaywallProofRequest {
    pub grant_id: String,
    pub claim_id: String,
    /// Hex-encoded BOLT11 preimage (64 chars / 32 raw bytes) from the
    /// paying wallet.
    pub preimage: String,
}

/// Response for the paywall proof endpoints.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PaywallProofResponse {
    pub claim_id: String,
    pub status: String,
    /// Bearer access token, for a claim whose invoice was asked for without
    /// one: present exactly once, on the answer that settles the claim. The
    /// server stores only its hash, so it cannot be re-issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
}

/// Request body for the paywall status endpoints.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PaywallStatusRequest {
    pub grant_id: String,
    pub claim_id: String,
}

/// Response for the paywall status endpoints.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PaywallStatusResponse {
    pub claim_id: String,
    /// `pending` | `succeeded` | `expired`.
    pub status: String,
    /// Settled amount in sats.
    pub amount_sats: i64,
    /// Claim expiry, RFC 3339.
    pub expires_at: String,
    /// As in [`PaywallProofResponse::access_token`], when this question
    /// found the invoice paid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
}

/// The target's price, or a 400 when it is not paywalled — an invoice
/// for a free target would mint a claim nothing can redeem.
fn paywall_price(kind: &str, paywall_price_sats: Option<i64>) -> Result<i64, ApiError> {
    paywall_price_sats.filter(|p| *p > 0).ok_or_else(|| {
        MMError::api(
            ErrorCode::InvalidRequest,
            format!("this {kind} has no Lightning paywall price"),
        )
        .into()
    })
}

/// Store a host's new paywall price (`None` clears it). Setting a price
/// requires monetization — priced content on a monetization-off
/// deployment could never be paid for — but clearing one never does,
/// so a price can always be removed. `table` is an internal constant
/// (`mm_streams`/`mm_recordings`), never caller input.
async fn set_paywall_price(
    state: &SharedState,
    table: &str,
    target_id: &str,
    paywall_price_sats: Option<i64>,
) -> Result<(), ApiError> {
    if let Some(price) = paywall_price_sats {
        if price <= 0 {
            return Err(MMError::api(
                ErrorCode::InvalidRequest,
                "paywall_price_sats must be positive (or null to clear the paywall)",
            )
            .into());
        }
        crate::guards::require_monetization(state)?;
    }
    sqlx::query(&format!(
        "UPDATE {table} SET paywall_price_sats = $1 WHERE id = $2"
    ))
    .bind(paywall_price_sats)
    .bind(target_id)
    .execute(&state.db_pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(())
}

/// Fetch a claim and check it belongs to this grant + target, and that
/// the grant is still live. One 404 for every mismatch, matching the
/// public gates: a claim id for another link — or for a link the host
/// has since revoked — reveals nothing, and never settles.
async fn scoped_paywall_claim(
    state: &SharedState,
    kind: &str,
    target_id: &str,
    grant_id: &str,
    claim_id: &str,
) -> Result<(mm_db::paywall_db::PaywallClaim, mm_db::share_grants_db::ShareGrant), ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, "paywall claim not found");
    let claim = mm_db::paywall_db::claim_by_id(&state.db_pool, claim_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(not_found)?;
    let grant_ok = uuid::Uuid::parse_str(grant_id)
        .map(|g| g == claim.share_grant_id)
        .unwrap_or(false);
    if claim.kind != kind || claim.target_id != target_id || !grant_ok {
        return Err(not_found().into());
    }
    let grant = mm_db::share_grants_db::grant_by_id(&state.db_pool, grant_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(not_found)?;
    if grant.kind != kind
        || grant.target_id != target_id
        || !mm_db::share_grants_db::grant_is_live(&grant, chrono::Utc::now())
    {
        return Err(not_found().into());
    }
    Ok((claim, grant))
}

/// Refuse when the link is for one viewer and somebody has paid through it: two people cannot
/// use it, so it is not sold a second time. `claim` is the visitor's own, if they have one.
async fn refuse_sold_link(
    state: &SharedState,
    grant: &mm_db::share_grants_db::ShareGrant,
    claim: Option<&mm_db::paywall_db::PaywallClaim>,
) -> Result<(), ApiError> {
    let own = claim.map(|c| c.id);
    if grant.share_type().is_single_use()
        && mm_db::paywall_db::grant_is_paid(&state.db_pool, &grant.id.to_string(), own)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?
    {
        return Err(MMError::api(
            ErrorCode::PermissionDenied,
            "This link is for one viewer, and it is already paid.",
        )
        .into());
    }
    Ok(())
}

/// Settle a claim that is proven paid. Returns the access token when this
/// call minted it: the claim came without the browser's own secret, and no
/// racing proof settled it before.
async fn settle_paywall_claim(
    state: &SharedState,
    claim: &mm_db::paywall_db::PaywallClaim,
) -> Result<Option<String>, ApiError> {
    let token = mm_db::paywall_db::new_access_token();
    let hash = mm_db::paywall_db::hash_access_token(&token);
    let rows = mm_db::paywall_db::settle_claim_with_token(
        &state.db_pool,
        &claim.id.to_string(),
        &claim.payment_hash,
        &hash,
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    if rows == 1 {
        tracing::info!(
            claim_id = %claim.id,
            kind = %claim.kind,
            target_id = %claim.target_id,
            amount_sats = claim.amount_sats,
            is_mock = claim.is_mock,
            "share-link paywall claim settled"
        );
    }
    Ok((rows == 1 && claim.access_token_hash.is_none()).then_some(token))
}

/// Create the invoice + claim for one priced target: LNURL-pay to the
/// recipient's own Lightning address (true P2P, no operator custody). A
/// recipient without one is refused (412); there is no operator wallet
/// to invoice instead. The returned BOLT11 is amount-asserted against
/// the price and its payment hash parsed server-side before anything is
/// stored — an invoice we cannot verify later is never handed out.
async fn create_paywall_invoice(
    state: &SharedState,
    kind: &str,
    target_id: &str,
    grant: &mm_db::share_grants_db::ShareGrant,
    access_token: Option<&str>,
    recipient_user_id: &str,
    price_sats: i64,
) -> Result<PaywallInvoiceResponse, ApiError> {
    let secret = access_token.map(browser_secret_hash).transpose()?;
    refuse_sold_link(state, grant, None).await?;
    let link_left = grant.expires_at - chrono::Utc::now();
    if link_left < chrono::Duration::minutes(PAYWALL_LINK_MIN_LEFT_MINS) {
        return Err(MMError::api(
            ErrorCode::PermissionDenied,
            "This link ends in a few minutes. Ask the creator for a new one before you pay.",
        )
        .into());
    }
    let claim_id = mm_db::paywall_db::new_claim_id();
    let creator = state.db.get_creator_profile(recipient_user_id).await?;
    let lnurl_address = creator
        .as_ref()
        .and_then(|c| c.lightning_address.as_deref())
        .filter(|a| !a.is_empty());

    let Some(addr) = lnurl_address else {
        return Err(MMError::api(
            ErrorCode::CreatorNotOnboarded,
            crate::monetization::LIGHTNING_ADDRESS_REQUIRED,
        )
        .into());
    };
    // The price and the comment below are not the viewer's, so the viewer hears no reason.
    let unusable = |detail: String| crate::monetization::lightning_wallet_failed(addr, detail);
    let amount_msat = (price_sats as u64).saturating_mul(1_000);
    let invoice = state
        .lnurl_client
        .request_invoice(
            addr,
            amount_msat,
            Some("MatrixMedia share-link access"),
        )
        .await
        .map_err(|e| unusable(e.to_string()))?;
    let bolt11 = invoice.pr.clone();
    // Invoices come from the host's wallet, never from a mock rail.
    let is_mock = false;

    // The wallet must have invoiced exactly the price: a
    // cheaper invoice would settle for less than the host asked, an
    // amountless one for whatever the payer chose.
    mm_payment::bolt11::assert_invoice_amount_sats(&bolt11, price_sats as u64).map_err(|e| {
        unusable(format!("invoice amount does not match the paywall price: {e}"))
    })?;
    let payment_hash = mm_payment::bolt11::extract_payment_hash(&bolt11)
        .map_err(|e| unusable(format!("invoice we could not parse: {e}")))?;

    let now = chrono::Utc::now();
    // Not longer than the link lives either: afterwards the payment opens nothing.
    let latest = grant.expires_at.min(now + chrono::Duration::hours(PAYWALL_CLAIM_MAX_HOURS));
    let expires_at = mm_payment::bolt11::payable_until(&bolt11)
        .map_err(|e| unusable(format!("invoice we could not parse: {e}")))?
        .map_or(latest, |end| end.min(latest));
    if expires_at <= now {
        return Err(unusable("invoice that is over already".into()).into());
    }
    mm_db::paywall_db::insert_claim(
        &state.db_pool,
        &mm_db::paywall_db::NewClaim {
            id: &claim_id,
            share_grant_id: &grant.id.to_string(),
            kind,
            target_id,
            recipient_user_id,
            amount_sats: price_sats,
            bolt11: &bolt11,
            payment_hash: &payment_hash,
            expires_at,
            is_mock,
            access_token_hash: secret.as_deref(),
            verify_url: invoice.verify.as_deref(),
        },
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;

    Ok(PaywallInvoiceResponse {
        claim_id,
        bolt11,
        payment_hash,
        amount_sats: price_sats,
        expires_at: expires_at.to_rfc3339(),
        payable_for_secs: (expires_at - now).num_seconds(),
        link_ends_at: grant.expires_at.to_rfc3339(),
        single_use: grant.share_type().is_single_use(),
        wallet_confirms: invoice.verify.is_some(),
        is_mock,
    })
}

/// One more invoice over the share link `grant_id`: 429 past [`PAYWALL_INVOICES_PER_VISITOR`]
/// and [`PAYWALL_INVOICES_PER_LINK`]. Without a proxy that names the visitor's address only the
/// second one counts.
fn invoice_allowed(grant_id: &str, headers: &axum::http::HeaderMap) -> Result<(), ApiError> {
    use crate::rate_limit::SignupRateLimiter;
    static VISITOR: std::sync::OnceLock<SignupRateLimiter> = std::sync::OnceLock::new();
    static LINK: std::sync::OnceLock<SignupRateLimiter> = std::sync::OnceLock::new();
    let refused = |retry_after_ms| MMError::rate_limited(retry_after_ms);
    let address = crate::client_ip::extract_client_ip(headers);
    if address != "unknown" {
        VISITOR
            .get_or_init(|| SignupRateLimiter::per_minute(PAYWALL_INVOICES_PER_VISITOR))
            .allow(&format!("{grant_id} {address}"))
            .map_err(refused)?;
    }
    LINK.get_or_init(|| SignupRateLimiter::per_minute(PAYWALL_INVOICES_PER_LINK))
        .allow(grant_id)
        .map_err(refused)?;
    Ok(())
}

/// Refuse when the stream or recording is not given out over this link any more, by the rules of
/// the invoice: nobody should go on looking at an invoice for something that is gone.
async fn refuse_withdrawn(
    state: &SharedState,
    kind: &str,
    target_id: &str,
    grant_id: &str,
) -> Result<(), ApiError> {
    let cfg = state.config();
    let gate = ViewerGate::from_state(state, &cfg);
    if kind == "stream" {
        let (stream, _) = public_stream_or_404(&gate, target_id, grant_id).await?;
        reject_public_stream_tier_gate(&gate, &stream).await
    } else {
        let (recording, _) = public_recording_or_404(&gate, target_id, grant_id).await?;
        reject_public_recording_tier_gate(&gate, &recording).await
    }
}

/// The hash of a secret made by the viewer's browser, when it is long enough to be one.
fn browser_secret_hash(secret: &str) -> Result<String, ApiError> {
    let good = (32..=128).contains(&secret.len())
        && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !good {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "access_token must be 32 to 128 letters, digits, '-' or '_'",
        )
        .into());
    }
    Ok(mm_db::paywall_db::hash_access_token(secret))
}

/// Shared proof core for both kinds: verify the preimage against the
/// claim's stored payment hash (never anything client-supplied), then
/// settle. A proof for an already-settled claim is idempotent — it
/// reports success but cannot re-issue the token (only its hash is
/// stored).
async fn submit_paywall_proof(
    state: &SharedState,
    kind: &str,
    target_id: &str,
    body: &PaywallProofRequest,
) -> Result<PaywallProofResponse, ApiError> {
    let (claim, grant) =
        scoped_paywall_claim(state, kind, target_id, &body.grant_id, &body.claim_id).await?;

    if claim.status == "succeeded" {
        return Ok(PaywallProofResponse {
            claim_id: claim.id.to_string(),
            status: claim.status,
            access_token: None,
        });
    }
    // A claim past its expiry settles too: a preimage proves the payment itself, whenever
    // the proof arrives.
    mm_payment::bolt11::verify_preimage(&body.preimage, &claim.payment_hash).map_err(|e| {
        match e {
            mm_payment::bolt11::Bolt11Error::PreimageMismatch => MMError::api(
                ErrorCode::InvalidRequest,
                "Preimage does not match this claim's payment_hash",
            ),
            mm_payment::bolt11::Bolt11Error::BadPreimage => MMError::api(
                ErrorCode::InvalidRequest,
                "Preimage must be 32 bytes hex-encoded (64 hex characters)",
            ),
            other => MMError::Internal(format!("preimage verification failed: {other}")),
        }
    })?;

    if let Err(sold) = refuse_sold_link(state, &grant, Some(&claim)).await {
        // Two invoices were out, and both are paid. Only the creator can give the money back.
        tracing::warn!(claim_id = %claim.id, target_id = %claim.target_id,
            amount_sats = claim.amount_sats, "a share link for one viewer was paid twice");
        return Err(sold);
    }
    let access_token = settle_paywall_claim(state, &claim).await?;
    Ok(PaywallProofResponse {
        claim_id: claim.id.to_string(),
        status: "succeeded".to_string(),
        access_token,
    })
}

/// Shared status core for both kinds. A claim that is not settled yet is
/// a question to the creator's wallet service, now and then, where that
/// can be asked. An answer that does not come is no answer: the caller
/// asks again in a moment. Expiry is reported as soon as it is true, and
/// ends nothing.
async fn paywall_claim_status(
    state: &SharedState,
    kind: &str,
    target_id: &str,
    body: &PaywallStatusRequest,
) -> Result<PaywallStatusResponse, ApiError> {
    let (claim, grant) =
        scoped_paywall_claim(state, kind, target_id, &body.grant_id, &body.claim_id).await?;

    let mut status = claim.status.clone();
    let mut access_token = None;
    if status != "succeeded" {
        // Somebody else was faster: whoever still has an invoice should not pay it.
        refuse_sold_link(state, &grant, Some(&claim)).await?;
        refuse_withdrawn(state, kind, target_id, &body.grant_id).await?;
        if wallet_says_paid(state, &claim).await? {
            access_token = settle_paywall_claim(state, &claim).await?;
            status = "succeeded".to_string();
        }
    }
    if status == "pending" && claim.expires_at <= chrono::Utc::now() {
        // The sweep persists this; report it as soon as it is true.
        status = "expired".to_string();
    }

    Ok(PaywallStatusResponse {
        claim_id: claim.id.to_string(),
        status,
        amount_sats: claim.amount_sats,
        expires_at: claim.expires_at.to_rfc3339(),
        access_token,
    })
}

/// Ask the creator's wallet service whether the invoice is paid, when it is time to ask.
async fn wallet_says_paid(
    state: &SharedState,
    claim: &mm_db::paywall_db::PaywallClaim,
) -> Result<bool, ApiError> {
    let Some(_place) = WalletQuestion::start(&claim.recipient_user_id) else {
        // The questions that are open say "no answer" themselves when it is the service's fault.
        tracing::debug!(claim_id = %claim.id, creator = %claim.recipient_user_id,
            "too many questions are open whether a share link is paid");
        return Ok(false);
    };
    let ask_at = mm_db::paywall_db::whom_to_ask(&state.db_pool, &claim.id.to_string())
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let Some(url) = ask_at else { return Ok(false) };
    match state.lnurl_client.is_paid(&url, &claim.payment_hash).await {
        Ok(paid) => Ok(paid),
        Err(e) => {
            tracing::warn!(claim_id = %claim.id, error = %e, "no answer whether a share link is paid");
            mm_db::paywall_db::ask_later(&state.db_pool, claim.id)
                .await
                .map_err(|e| MMError::Database(e.to_string()))?;
            Ok(false)
        }
    }
}

/// PUT /streams/{id}/paywall -- Set (or clear) a stream's anonymous
/// share-link Lightning price. Requires auth; host only. Setting a
/// price requires monetization; clearing one never does.
#[utoipa::path(
    put,
    path = "/streams/{id}/paywall",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = SetPaywallPriceRequest,
    responses(
        (status = 200, description = "The price as stored", body = StreamPaywallPriceResponse),
        (status = 400, description = "paywall_price_sats is not positive", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the stream host", body = ErrorResponse),
        (status = 404, description = "Stream not found, or the caller is neither its host nor in its room", body = ErrorResponse),
        (status = 501, description = "Monetization is not enabled", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn put_stream_paywall_price(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<SetPaywallPriceRequest>,
) -> Result<Json<StreamPaywallPriceResponse>, ApiError> {
    let stream = visible_stream_or_404(&state, &id, &auth.user_id).await?;
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can set its paywall price",
        )
        .into());
    }
    set_paywall_price(&state, "mm_streams", &stream.id, body.paywall_price_sats).await?;
    Ok(Json(StreamPaywallPriceResponse {
        stream_id: stream.id,
        paywall_price_sats: body.paywall_price_sats,
    }))
}

/// POST /streams/{id}/paywall/invoice -- A BOLT11 invoice for a priced
/// stream's share-link paywall. No auth: the grant id in the body is
/// the credential, checked exactly like `public-join`'s 404 half.
/// Subscription-gated streams refuse (402): never sell access the
/// buyer still could not use.
#[utoipa::path(
    post,
    path = "/streams/{id}/paywall/invoice",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PaywallInvoiceRequest,
    responses(
        (status = 200, description = "Paywall claim and BOLT11 invoice", body = PaywallInvoiceResponse),
        (status = 400, description = "Stream has no Lightning paywall price, or the access token is malformed", body = ErrorResponse),
        (status = 402, description = "Stream is subscription-gated, or the Lightning rail refused", body = ErrorResponse),
        (status = 403, description = "The link is for one viewer and already paid, or it ends in a few minutes", body = ErrorResponse),
        (status = 404, description = "Stream not found, not public, or the grant is unknown, revoked, expired, or for another stream", body = ErrorResponse),
        (status = 409, description = "No free place", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
        (status = 412, description = "The host has not added a Lightning Address", body = ErrorResponse),
        (status = 429, description = "Too many invoices over this link in the last minute, for this visitor or for all", body = ErrorResponse),
        (status = 501, description = "Monetization is not enabled", body = ErrorResponse),
    ),
)]
async fn create_stream_paywall_invoice(
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PaywallInvoiceRequest>,
) -> Result<Json<PaywallInvoiceResponse>, ApiError> {
    require_link_sale(&state, from)?;
    let cfg = state.config();
    let gate = ViewerGate::from_state(&state, &cfg);
    let (stream, grant) = public_stream_or_404(&gate, &id, &body.grant_id).await?;
    invoice_allowed(&grant.id.to_string(), &headers)?;
    if stream.status == "ended" {
        return Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into());
    }
    reject_public_stream_tier_gate(&gate, &stream).await?;
    // A *_FREE link charges nothing: its effective price is None, so
    // invoicing it 400s here instead of selling a needless claim.
    // Creating an invoice never consumes a single-use grant.
    let price = paywall_price(
        "stream",
        effective_paywall_price(&grant, stream.paywall_price_sats),
    )?;
    // Nobody pays for a place that is not there. It is not held: then unpaid invoices could
    // fill a broadcast. Who has paid keeps the access and gets in when a place is free.
    if !mm_db::seats_db::has_free_seat(&state.db_pool, &stream.id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    {
        return Err(MMError::api(ErrorCode::RoomFull, "room has reached maximum capacity").into());
    }
    let resp = create_paywall_invoice(
        &state,
        "stream",
        &stream.id,
        &grant,
        body.access_token.as_deref(),
        &stream.host_user_id,
        price,
    )
    .await?;
    Ok(Json(resp))
}

/// POST /streams/{id}/paywall/proof -- Prove a stream paywall invoice
/// settled by presenting its preimage. On the one true settlement the
/// response carries the bearer access token for `public-join`.
#[utoipa::path(
    post,
    path = "/streams/{id}/paywall/proof",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PaywallProofRequest,
    responses(
        (status = 200, description = "Claim settled (or already settled)", body = PaywallProofResponse),
        (status = 403, description = "The link is for one viewer, and somebody else has paid", body = ErrorResponse),
        (status = 400, description = "Preimage malformed or mismatched", body = ErrorResponse),
        (status = 404, description = "No such paywall claim for this grant and stream", body = ErrorResponse),
    ),
)]
async fn submit_stream_paywall_proof(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<PaywallProofRequest>,
) -> Result<Json<PaywallProofResponse>, ApiError> {
    Ok(Json(
        submit_paywall_proof(&state, "stream", &id, &body).await?,
    ))
}

/// POST /streams/{id}/paywall/status -- Read a stream paywall claim's
/// state (`pending`, `succeeded` or `expired`), after asking the creator's
/// wallet service where that can be asked.
#[utoipa::path(
    post,
    path = "/streams/{id}/paywall/status",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PaywallStatusRequest,
    responses(
        (status = 200, description = "Claim status", body = PaywallStatusResponse),
        (status = 402, description = "For subscribers of a tier since the invoice was made", body = ErrorResponse),
        (status = 403, description = "The link is for one viewer, and somebody else has paid", body = ErrorResponse),
        (status = 404, description = "No such paywall claim for this grant and stream", body = ErrorResponse),
    ),
)]
async fn get_stream_paywall_status(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<PaywallStatusRequest>,
) -> Result<Json<PaywallStatusResponse>, ApiError> {
    Ok(Json(
        paywall_claim_status(&state, "stream", &id, &body).await?,
    ))
}

/// PUT /recordings/{recording_id}/paywall -- Set (or clear) a
/// recording's anonymous share-link Lightning price. Requires auth;
/// host only. The recording counterpart of
/// [`put_stream_paywall_price`].
#[utoipa::path(
    put,
    path = "/recordings/{recording_id}/paywall",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = SetPaywallPriceRequest,
    responses(
        (status = 200, description = "The price as stored", body = RecordingPaywallPriceResponse),
        (status = 400, description = "paywall_price_sats is not positive", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the recording host", body = ErrorResponse),
        (status = 404, description = "Recording not found, or the caller is neither its host nor in its room", body = ErrorResponse),
        (status = 501, description = "Monetization is not enabled", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn put_recording_paywall_price(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    Json(body): Json<SetPaywallPriceRequest>,
) -> Result<Json<RecordingPaywallPriceResponse>, ApiError> {
    let recording = visible_recording_or_404(&state, &recording_id, &auth.user_id).await?;
    if recording.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the recording host can set its paywall price",
        )
        .into());
    }
    set_paywall_price(
        &state,
        "mm_recordings",
        &recording.id,
        body.paywall_price_sats,
    )
    .await?;
    Ok(Json(RecordingPaywallPriceResponse {
        recording_id: recording.id,
        paywall_price_sats: body.paywall_price_sats,
    }))
}

/// POST /recordings/{recording_id}/paywall/invoice -- A BOLT11 invoice
/// for a priced recording's share-link paywall. No auth: the grant id
/// in the body is the credential, checked exactly like the recording
/// `public-view` 404 half. The recording counterpart of
/// [`create_stream_paywall_invoice`].
#[utoipa::path(
    post,
    path = "/recordings/{recording_id}/paywall/invoice",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = PaywallInvoiceRequest,
    responses(
        (status = 200, description = "Paywall claim and BOLT11 invoice", body = PaywallInvoiceResponse),
        (status = 400, description = "Recording has no Lightning paywall price, or the access token is malformed", body = ErrorResponse),
        (status = 402, description = "Recording is subscription-gated, or the Lightning rail refused", body = ErrorResponse),
        (status = 403, description = "The link is for one viewer and already paid, or it ends in a few minutes", body = ErrorResponse),
        (status = 404, description = "Recording not found, not public, or the grant is unknown, revoked, expired, or for another recording", body = ErrorResponse),
        (status = 412, description = "The host has not added a Lightning Address", body = ErrorResponse),
        (status = 429, description = "Too many invoices over this link in the last minute, for this visitor or for all", body = ErrorResponse),
        (status = 501, description = "Monetization is not enabled", body = ErrorResponse),
    ),
)]
async fn create_recording_paywall_invoice(
    from: FromGooglePlay,
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PaywallInvoiceRequest>,
) -> Result<Json<PaywallInvoiceResponse>, ApiError> {
    require_link_sale(&state, from)?;
    let cfg = state.config();
    let gate = ViewerGate::from_state(&state, &cfg);
    let (recording, grant) = public_recording_or_404(&gate, &recording_id, &body.grant_id).await?;
    invoice_allowed(&grant.id.to_string(), &headers)?;
    reject_public_recording_tier_gate(&gate, &recording).await?;
    // Effective price, like the stream invoice: free links 400 here,
    // and invoicing never consumes a single-use grant.
    let price = paywall_price(
        "recording",
        effective_paywall_price(&grant, recording.paywall_price_sats),
    )?;
    let resp = create_paywall_invoice(
        &state,
        "recording",
        &recording.id,
        &grant,
        body.access_token.as_deref(),
        &recording.host_user_id,
        price,
    )
    .await?;
    Ok(Json(resp))
}

/// POST /recordings/{recording_id}/paywall/proof -- Prove a recording
/// paywall invoice settled by presenting its preimage. The recording
/// counterpart of [`submit_stream_paywall_proof`].
#[utoipa::path(
    post,
    path = "/recordings/{recording_id}/paywall/proof",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = PaywallProofRequest,
    responses(
        (status = 200, description = "Claim settled (or already settled)", body = PaywallProofResponse),
        (status = 403, description = "The link is for one viewer, and somebody else has paid", body = ErrorResponse),
        (status = 400, description = "Preimage malformed or mismatched", body = ErrorResponse),
        (status = 404, description = "No such paywall claim for this grant and recording", body = ErrorResponse),
    ),
)]
async fn submit_recording_paywall_proof(
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    Json(body): Json<PaywallProofRequest>,
) -> Result<Json<PaywallProofResponse>, ApiError> {
    Ok(Json(
        submit_paywall_proof(&state, "recording", &recording_id, &body).await?,
    ))
}

/// POST /recordings/{recording_id}/paywall/status -- Poll a recording
/// paywall claim. The recording counterpart of
/// [`get_stream_paywall_status`].
#[utoipa::path(
    post,
    path = "/recordings/{recording_id}/paywall/status",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    request_body = PaywallStatusRequest,
    responses(
        (status = 200, description = "Claim status", body = PaywallStatusResponse),
        (status = 402, description = "For subscribers of a tier since the invoice was made", body = ErrorResponse),
        (status = 403, description = "The link is for one viewer, and somebody else has paid", body = ErrorResponse),
        (status = 404, description = "No such paywall claim for this grant and recording", body = ErrorResponse),
    ),
)]
async fn get_recording_paywall_status(
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
    Json(body): Json<PaywallStatusRequest>,
) -> Result<Json<PaywallStatusResponse>, ApiError> {
    Ok(Json(
        paywall_claim_status(&state, "recording", &recording_id, &body).await?,
    ))
}

/// POST /streams/:id/leave -- Leave stream. Requires auth.
#[utoipa::path(
    post,
    path = "/streams/{id}/leave",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Left the stream", body = OkResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 404, description = "Stream or participant not found", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn leave_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<OkResponse>, ApiError> {
    let stream_id = StreamId(id);

    // Their TV sits on the same seat. Once it is stopped, the seat is freed like that of everybody
    // who is gone.
    if crate::tv::plays_for(&state, &auth.user_id.0, &stream_id.0).await {
        return Ok(Json(OkResponse { ok: true }));
    }

    // Find the participant by user_id in this stream.
    let participants = state.db.list_participants(&stream_id).await?;
    if let Some(p) = participants.iter().find(|p| p.user_id == auth.user_id.0) {
        let pid = ParticipantId(p.id.clone());
        state.db.remove_participant(&stream_id, &pid).await?;

        // Record participant leave metrics.
        state.metrics.participant_leaves_total.inc();
        state.metrics.participant_count.dec();
    }

    Ok(Json(OkResponse { ok: true }))
}

/// The LiveKit egress ids to stop when a stream ends: the egress ids of its still-open
/// (`recording` / `paused`) recording rows, leaving out rows without an egress id and the
/// mm-switch rows (`mm-switch:{source}`), which the end path finalises on the switch instead.
fn livekit_egresses_to_stop(rows: &[Recording]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.status == "recording" || r.status == "paused")
        .filter_map(|r| r.egress_id.as_deref())
        .filter(|egress_id| !egress_id.starts_with("mm-switch:"))
        .map(str::to_owned)
        .collect()
}

/// What `end_stream` does about LiveKit egresses, decided from the stream's recording rows.
#[derive(Debug, PartialEq, Eq)]
enum EgressCleanup {
    /// No open LiveKit fallback recording (the normal switch-only broadcast): make no
    /// LiveKit egress call at all.
    None,
    /// The broadcast has an open LiveKit fallback recording: list the room's egresses and
    /// stop the ones still running (this also catches the screen-share egress
    /// `start_local_recording` starts, which has no row of its own). `fallback_ids` are the
    /// egress ids from the rows, stopped instead if listing fails.
    ListAndStopAll { fallback_ids: Vec<String> },
}

/// Decide the egress cleanup for an ending stream: [`EgressCleanup::None`] unless some open
/// recording row names a LiveKit egress ([`livekit_egresses_to_stop`]).
fn egress_cleanup_plan(rows: &[Recording]) -> EgressCleanup {
    let fallback_ids = livekit_egresses_to_stop(rows);
    if fallback_ids.is_empty() {
        EgressCleanup::None
    } else {
        EgressCleanup::ListAndStopAll { fallback_ids }
    }
}

/// The ids of the listed egresses worth a `stop_egress` call: everything except egresses
/// LiveKit already finished (complete, failed, aborted, limit reached) or is already ending.
/// `list_egresses` returns those too, and stopping one fails with a precondition error that
/// the SFU circuit breaker counts as an outage. An egress in a status this build does not
/// know is stopped.
pub(crate) fn egresses_to_stop(egresses: &[EgressInfo]) -> Vec<String> {
    egresses
        .iter()
        .filter(|e| {
            !matches!(
                e.status,
                EgressStatus::Ending | EgressStatus::Complete | EgressStatus::Failed(_)
            )
        })
        .map(|e| e.egress_id.clone())
        .collect()
}

/// Best-effort LiveKit egress cleanup for an ending stream, decided by
/// [`egress_cleanup_plan`] from the stream's recording `rows`: nothing at all (no LiveKit
/// call) for a switch-only broadcast; otherwise list the room's egresses and stop the ones
/// still running ([`egresses_to_stop`]), or the rows' own egress ids if listing fails. A
/// successful listing is trusted as is: the row ids are not added to it. Failures are
/// logged, never returned. Called from the shared end path
/// ([`crate::stream_lifecycle::end_and_finalise_stream`]).
pub(crate) async fn cleanup_livekit_egresses(
    sfu: &dyn SfuAdapter,
    stream_id: &StreamId,
    sfu_room_id: &str,
    rows: &[Recording],
) {
    let EgressCleanup::ListAndStopAll { fallback_ids } = egress_cleanup_plan(rows) else {
        return;
    };
    let egress_ids = match sfu.list_egresses(sfu_room_id).await {
        Ok(egresses) => egresses_to_stop(&egresses),
        Err(e) => {
            tracing::warn!(
                stream_id = %stream_id,
                error = %e,
                "Failed to list egresses for cleanup; stopping the recorded ones"
            );
            fallback_ids
        }
    };
    for egress_id in egress_ids {
        if let Err(e) = sfu.stop_egress(&egress_id).await {
            tracing::warn!(
                stream_id = %stream_id,
                egress_id = %egress_id,
                error = %e,
                "Failed to stop egress"
            );
        }
    }
}

/// POST /streams/:id/end -- End stream (host only). Requires auth.
///
/// 1. Validates the stream exists.
/// 2. Verifies the user is the host.
/// 3. Finalises the broadcast's open recordings (they become available as VODs) and
///    releases its media resources.
/// 4. Updates stream status to "ended".
/// 5. Writes the terminal stream state event in Matrix and the newsfeed events.
///
/// Ending a stream that is already ended succeeds; steps 4-5 are not repeated.
#[utoipa::path(
    post,
    path = "/streams/{id}/end",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Stream ended", body = OkResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn end_stream(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<OkResponse>, ApiError> {
    crate::stream_lifecycle::run_to_its_end(end_stream_as_host(auth, state, id)).await
}

async fn end_stream_as_host(
    auth: AuthUser,
    state: SharedState,
    id: String,
) -> Result<Json<OkResponse>, ApiError> {
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Verify user is the host.
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(ErrorCode::Forbidden, "only the host can end the stream").into());
    }

    // The shared end path (`stream_lifecycle::end_and_finalise_stream`) — the liveness
    // sweep runs the same one, so a crashed host's broadcast is finalised exactly like
    // this (egresses, the mm-switch recording, the recording rows, the switch source, the
    // SFU room, then the DB + Matrix side). The doc of `end_stream` is the public API
    // description (utoipa → contracts/api/generated/): keep internals out of it.
    let cfg = state.config();
    crate::stream_lifecycle::end_and_finalise_stream(
        &crate::stream_lifecycle::EndContext::from_state(&state, &cfg),
        &stream,
        crate::stream_lifecycle::RecordingRelease::Publish,
    )
    .await?;

    // Directory announce (F1): peers drop the live entry on this, or
    // via catalogue TTL if we never send it.
    let duration_ms = chrono::Utc::now()
        .signed_duration_since(stream.started_at)
        .num_milliseconds()
        .max(0);
    crate::directory_announce::announce_ended(&state, &stream, duration_ms);

    Ok(Json(OkResponse { ok: true }))
}

/// POST /streams/:id/rotate-key -- Rotate the E2EE key (host only).
///
/// 1. Verifies the stream exists, is E2EE-enabled, and the caller is the host.
/// 2. Generates a new key with `generation = prev_generation + 1`.
/// 3. Persists the new key (DB + history).
/// 4. Publishes the updated stream E2EE key state event (legacy
///    `com.matrixmedia.stream.e2ee_key` and `dev.matrixmedia.stream.e2ee_key`, ADR-0011).
/// 5. Returns the new key so the caller can immediately re-key.
#[utoipa::path(
    post,
    path = "/streams/{id}/rotate-key",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "New E2EE key generated and published", body = RotateKeyResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 501, description = "Stream does not have E2EE enabled (MM_FEATURE_DISABLED)", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn rotate_stream_key(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<RotateKeyResponse>, ApiError> {
    let stream_id = StreamId(id.clone());
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Only the host may rotate.
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the host can rotate the E2EE key",
        )
        .into());
    }

    if !stream.e2ee_enabled {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "stream does not have E2EE enabled",
        )
        .into());
    }

    let cfg = state.config();
    let prev_generation = stream.e2ee_key_generation.unwrap_or(0);
    let new_generation = prev_generation + 1;
    let algorithm = stream
        .e2ee_algorithm
        .clone()
        .unwrap_or_else(|| cfg.e2ee.algorithm.clone());

    let key = E2eeKey::generate(new_generation);
    let key_b64 = key.to_base64();

    state
        .db
        .rotate_stream_e2ee_key(
            &stream.id,
            &key.key_id,
            new_generation,
            &key_b64,
            &algorithm,
        )
        .await?;

    state.metrics.e2ee_key_rotations_total.inc();
    state.metrics.e2ee_key_distributions_total.inc();

    // Publish the rotated key to Matrix (best-effort).
    if let Some(room) = state.db.get_room(stream.room_id).await? {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let rotates_next_ms = if cfg.e2ee.key_rotation_interval_secs > 0 {
            Some(now_ms + (cfg.e2ee.key_rotation_interval_secs as i64) * 1000)
        } else {
            None
        };
        let key_event = E2eeKeyEvent {
            stream_id: stream.id.clone(),
            algorithm: algorithm.clone(),
            key_id: key.key_id.clone(),
            key_generation: new_generation,
            key_b64: key_b64.clone(),
            rotated_at_ms: now_ms,
            rotates_next_ms,
        };
        let marker_ctx = crate::stream_lifecycle::MarkerContext::from_state(&state, &cfg);
        if let Err(e) = crate::matrix_writes::publish_stream_e2ee_key(
            &marker_ctx,
            &room.matrix_room_id,
            &key_event,
        )
        .await
        {
            tracing::warn!(
                stream_id = %stream.id,
                room_id = %room.matrix_room_id,
                key_id = %key.key_id,
                key_generation = new_generation,
                error = %e,
                "Failed to publish rotated E2EE key event"
            );
        }
    }

    Ok(Json(RotateKeyResponse {
        stream_id: stream.id,
        e2ee: E2eeStreamInfo {
            enabled: true,
            algorithm,
            key_id: key.key_id,
            key_generation: new_generation,
            key_b64,
        },
    }))
}

/// GET /streams/:id/participants -- List participants.
///
/// The viewer list names who is watching, so it is gated like the stream
/// itself: only the host and members of the stream's room see it, and anyone
/// else gets the same 404 as for a stream that does not exist.
#[utoipa::path(
    get,
    path = "/streams/{id}/participants",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Current participants", body = ParticipantsResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 404, description = "Stream not found, or the caller is neither its host nor in its room", body = ErrorResponse),
        (status = 503, description = "MM_HOMESERVER_UNREACHABLE: the homeserver does not say whether the caller is in the stream's room. Try again", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn list_participants(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<ParticipantsResponse>, ApiError> {
    let stream = visible_stream_or_404(&state, &id, &auth.user_id).await?;
    let participants = state.db.list_participants(&StreamId(stream.id)).await?;

    let entries = participants
        .into_iter()
        .map(|p| ParticipantEntry {
            id: p.id,
            user_id: match guest_alias(&p.user_id) {
                Some(alias) => alias[..GUEST_LABEL_LEN].to_string(),
                None => p.user_id,
            },
            role: p.role,
            joined_at: p.joined_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(ParticipantsResponse {
        participants: entries,
    }))
}

// ---------------------------------------------------------------------------
// GET/PUT /streams/:id/transcode -- the broadcaster's transcode opt-in for one
// broadcast (FR-314a/c). Host only.
// ---------------------------------------------------------------------------

/// A broadcast's transcode (GPU ladder) setting and what it resolves to.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StreamTranscodeResponse {
    /// This broadcast's setting. `inherit` follows `default_opt_in`.
    pub opt_in: TranscodeOverride,
    /// The host's default for their broadcasts (`PUT /creator/me/transcode`).
    pub default_opt_in: bool,
    /// An operator released this broadcast's transcoder. It stays released until
    /// the host sets `opt_in` to `on` again; changing the default does not clear it.
    pub released: bool,
    /// Whether the host wants a transcoder for this broadcast. Necessary, not
    /// sufficient: one is only provisioned for a paying broadcaster whose live
    /// programme is on air and whose balance covers it.
    pub wants_transcoder: bool,
}

impl From<TranscodeOptIn> for StreamTranscodeResponse {
    fn from(c: TranscodeOptIn) -> Self {
        Self {
            opt_in: c.broadcast_override,
            default_opt_in: c.broadcaster_default,
            released: c.released,
            wants_transcoder: c.wants_transcoder(),
        }
    }
}

/// Body for `PUT /streams/{id}/transcode`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SetStreamTranscodeRequest {
    /// `on` also clears an operator release; `inherit` and `off` do not.
    pub opt_in: TranscodeOverride,
}

/// The opt-in lives in Postgres alongside the fleet that acts on it.
fn transcode_pool(state: &SharedState) -> Result<&sqlx::PgPool, MMError> {
    state.payments_pool().ok_or_else(|| {
        MMError::api(
            ErrorCode::FeatureDisabled,
            "transcode opt-in requires the PostgreSQL backend",
        )
    })
}

fn override_refused(why: OverrideRefused) -> MMError {
    match why {
        OverrideRefused::NotFound => MMError::api(ErrorCode::NotFound, "stream not found"),
        OverrideRefused::NotHost => MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can change its transcode setting",
        ),
        OverrideRefused::Ended => MMError::api(ErrorCode::StreamEnded, "stream has ended"),
    }
}

/// GET /streams/:id/transcode -- The host's transcode setting for this broadcast.
#[utoipa::path(
    get,
    path = "/streams/{id}/transcode",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "The broadcast's transcode setting", body = StreamTranscodeResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 501, description = "No PostgreSQL backend", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_stream_transcode(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<StreamTranscodeResponse>, ApiError> {
    let pool = transcode_pool(&state)?;
    let b = mm_db::transcode_db::for_broadcast(pool, &id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(|| override_refused(OverrideRefused::NotFound))?;
    if b.host_user_id != auth.user_id.0 {
        return Err(override_refused(OverrideRefused::NotHost).into());
    }
    Ok(Json(b.opt_in.into()))
}

/// PUT /streams/:id/transcode -- Set the host's transcode setting for this
/// broadcast.
///
/// Transcoding spends the host's balance, so only the host may set it, and only
/// while the broadcast is live. `on` is also how a host opts back in after an
/// operator released the broadcast's transcoder.
#[utoipa::path(
    put,
    path = "/streams/{id}/transcode",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = SetStreamTranscodeRequest,
    responses(
        (status = 200, description = "The setting as stored", body = StreamTranscodeResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
        (status = 501, description = "No PostgreSQL backend", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn put_stream_transcode(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<SetStreamTranscodeRequest>,
) -> Result<Json<StreamTranscodeResponse>, ApiError> {
    let pool = transcode_pool(&state)?;
    let stored =
        mm_db::transcode_db::set_broadcast_override(pool, &id, &auth.user_id.0, body.opt_in)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?
            .map_err(override_refused)?;
    tracing::info!(
        stream_id = %id,
        opt_in = %body.opt_in,
        wants_transcoder = stored.wants_transcoder(),
        "broadcast transcode setting changed"
    );
    Ok(Json(stored.into()))
}

// ---------------------------------------------------------------------------
// GET/PUT /streams/:id/captions -- the broadcaster's captions opt-in for one
// broadcast (VOD captions E2E). Host only. Mirrors the transcode opt-in
// above, minus the operator release: captions rent no GPU, so there is no
// veto to clear.
// ---------------------------------------------------------------------------

/// A broadcast's captions setting and what it resolves to. English source
/// tracks only; there is no translation-target / MT surface here.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StreamCaptionsResponse {
    /// This broadcast's setting. `inherit` follows `default_opt_in`.
    pub opt_in: CaptionOverride,
    /// The host's default for their broadcasts (`PUT /creator/me/captions`).
    pub default_opt_in: bool,
    /// Whether the host wants captions for this broadcast. Necessary, not
    /// sufficient: the end path only enqueues the caption job for local
    /// recordings of an opted-in broadcast.
    pub wants_captions: bool,
}

impl From<CaptionsOptIn> for StreamCaptionsResponse {
    fn from(c: CaptionsOptIn) -> Self {
        Self {
            opt_in: c.broadcast_override,
            default_opt_in: c.broadcaster_default,
            wants_captions: c.opted_in(),
        }
    }
}

/// Body for `PUT /streams/{id}/captions`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SetStreamCaptionsRequest {
    pub opt_in: CaptionOverride,
}

fn caption_override_refused(why: CaptionOverrideRefused) -> MMError {
    match why {
        CaptionOverrideRefused::NotFound => MMError::api(ErrorCode::NotFound, "stream not found"),
        CaptionOverrideRefused::NotHost => MMError::api(
            ErrorCode::Forbidden,
            "only the stream host can change its captions setting",
        ),
        CaptionOverrideRefused::Ended => MMError::api(ErrorCode::StreamEnded, "stream has ended"),
    }
}

/// GET /streams/:id/captions -- The host's captions setting for this broadcast.
#[utoipa::path(
    get,
    path = "/streams/{id}/captions",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "The broadcast's captions setting", body = StreamCaptionsResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 501, description = "MM_FEATURE_DISABLED: only an older server, with payments off", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_stream_captions(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<StreamCaptionsResponse>, ApiError> {
    let b = mm_db::captions_db::for_broadcast(&state.db_pool, &id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
        .ok_or_else(|| caption_override_refused(CaptionOverrideRefused::NotFound))?;
    if b.host_user_id != auth.user_id.0 {
        return Err(caption_override_refused(CaptionOverrideRefused::NotHost).into());
    }
    Ok(Json(b.opt_in.into()))
}

/// PUT /streams/:id/captions -- Set the host's captions setting for this
/// broadcast.
///
/// Captions are a consent feature, not a wallet feature, so only the host
/// may set it, and only while the broadcast is live.
#[utoipa::path(
    put,
    path = "/streams/{id}/captions",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = SetStreamCaptionsRequest,
    responses(
        (status = 200, description = "The setting as stored", body = StreamCaptionsResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
        (status = 410, description = "Stream already ended", body = ErrorResponse),
        (status = 501, description = "MM_FEATURE_DISABLED: only an older server, with payments off", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn put_stream_captions(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<SetStreamCaptionsRequest>,
) -> Result<Json<StreamCaptionsResponse>, ApiError> {
    let stored = mm_db::captions_db::set_broadcast_override(
        &state.db_pool,
        &id,
        &auth.user_id.0,
        body.opt_in,
    )
    .await
    .map_err(|e| MMError::Database(e.to_string()))?
    .map_err(caption_override_refused)?;
    tracing::info!(
        stream_id = %id,
        opt_in = %body.opt_in,
        wants_captions = stored.opted_in(),
        "broadcast captions setting changed"
    );
    // Push the effective flag to a live switch source so an in-progress
    // broadcast starts/stops its tap without waiting for record-resume.
    // Best-effort: the stored consent rides the next record-start anyway,
    // so a failed push logs and the PUT still reports the stored state.
    if let Some(switch) = state.origin_switch() {
        let source_id = mm_core::switch_client::switch_source_id(&id);
        let on = stored.opted_in();
        if let Err(e) = switch.set_source_captions(&source_id, on).await {
            tracing::warn!(stream_id = %id, error = %e,
                "live captions push to switch failed; consent stored, tap syncs on record-resume");
        }
    }
    Ok(Json(stored.into()))
}

// ---------------------------------------------------------------------------
// POST /recordings/:id/captions/rerun -- Re-run the caption job. Admin only.
// ---------------------------------------------------------------------------

/// The re-run acknowledgement. The job itself stays asynchronous:
/// mm-caption-worker picks the reset row up on its next poll.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RerunCaptionsResponse {
    pub ok: bool,
}

/// POST /recordings/:id/captions/rerun -- Reset the recording's English
/// source caption row to `pending` so mm-caption-worker transcribes it
/// again.
///
/// Admin (operator) only: the demo role is refused, like every other
/// acting admin endpoint. An unknown or deleted recording id gets 404. A
/// recording that is not finished gets 409, and one that captions cannot be
/// made of (failed, stored elsewhere, or of an encrypted stream) 400.
#[utoipa::path(
    post,
    path = "/recordings/{id}/captions/rerun",
    tag = "recordings",
    params(("id" = String, Path, description = "Recording id")),
    responses(
        (status = 200, description = "The source caption row is pending again", body = RerunCaptionsResponse),
        (status = 400, description = "MM_INVALID_REQUEST: captions cannot be made of this recording; the message says why", body = ErrorResponse),
        (status = 401, description = "Missing/invalid admin credential or demo role", body = ErrorResponse),
        (status = 404, description = "Recording not found", body = ErrorResponse),
        (status = 409, description = "MM_STREAM_ACTIVE: the recording is not finished", body = ErrorResponse),
        (status = 501, description = "MM_FEATURE_DISABLED: only an older server, with payments off", body = ErrorResponse),
    ),
    security(("admin_token" = [])),
)]
pub(crate) async fn rerun_recording_captions(
    admin: AdminAuth,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<RerunCaptionsResponse>, ApiError> {
    admin.require_admin()?;
    match crate::caption_tracker::rerun_source_captions(&state.db_pool, &id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?
    {
        crate::caption_tracker::RerunOutcome::ResetToPending => {
            tracing::info!(
                recording_id = %id,
                actor = %admin.actor(),
                "recording captions re-run enqueued"
            );
            Ok(Json(RerunCaptionsResponse { ok: true }))
        }
        crate::caption_tracker::RerunOutcome::NoRecording => {
            Err(MMError::api(ErrorCode::NotFound, "recording not found").into())
        }
        crate::caption_tracker::RerunOutcome::NotFinished => Err(MMError::api(
            ErrorCode::StreamActive,
            "This recording is not finished yet. Its captions can be made when it is.",
        )
        .into()),
        crate::caption_tracker::RerunOutcome::NotPossible(why) => {
            Err(MMError::api(ErrorCode::InvalidRequest, why).into())
        }
    }
}

// ---------------------------------------------------------------------------
// POST /streams/:id/record -- Start server-side recording. Host only.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct StartRecordingResponse {
    recording_id: String,
    egress_id: String,
    status: String,
    segment: i64,
}

#[utoipa::path(
    post,
    path = "/streams/{id}/record",
    tag = "recordings",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Server-side recording started", body = StartRecordingResponse),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 402, description = "MM_BALANCE_TOO_LOW: the broadcast's balance does not cover it and recording is paused (demotion ladder)", body = ErrorResponse),
        (status = 404, description = "Stream not found", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn start_recording(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<StartRecordingResponse>, ApiError> {
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    // Only the host can start recording
    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(ErrorCode::Forbidden, "only the host can record").into());
    }

    if stream.status != "active" {
        return Err(MMError::api(ErrorCode::InvalidRequest, "stream is not active").into());
    }

    // The demotion ladder's gate (§17.4), for a start and a resume. The other way a
    // recording goes on, `recording_restart`, has the same check. Without it, a recording the
    // ladder stopped on a low balance came back the moment the host pressed record.
    if let Some(refusal) =
        crate::ladder_actuator::recording_refusal(state.payments_pool(), &stream.id).await
    {
        return Err(MMError::api(ErrorCode::BalanceTooLow, refusal).into());
    }

    let sfu_room_name = stream.sfu_room_id.as_deref().unwrap_or(&stream.id);
    let is_audio = stream.media_type == "audio";

    // Determine segment number: count existing recordings for this stream.
    let segment: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM mm_recordings WHERE stream_id = $1",
    )
    .bind(&stream.id)
    .fetch_one(&state.db_pool)
    .await
    .unwrap_or(0)
        + 1;

    // mm-switch direct-publish path: the path mobile + web + FluffyChat web all take.
    //
    // If the host published via LiveKit instead (legacy), the source
    // doesn't exist in mm-switch and we fall through to LiveKit
    // egress below (the `_seg{N}.mp4` path).
    if let Some(switch) = state.origin_switch() {
        let start = RecordingStart { pool: state.db_pool.clone(), switch, stream: stream.clone() };
        match start.press().await {
            Ok(recording_id) => {
                return Ok(Json(StartRecordingResponse {
                    segment: recording_part(&stream.id, &recording_id).unwrap_or(1),
                    recording_id,
                    egress_id: format!("mm-switch:{}", mm_core::switch_client::switch_source_id(&stream.id)),
                    status: "recording".to_string(),
                }));
            }
            Err(StartFailure::Error(e)) => return Err(e.into()),
            Err(StartFailure::NotRecordable(why)) => return Err(why.error().into()),
            Err(StartFailure::Overtaken) => {
                return Err(MMError::api(ErrorCode::InvalidRequest, "stream is not active").into());
            }
            Err(StartFailure::NoSource) => {
                tracing::info!(stream_id = %stream.id, "Source not in mm-switch, falling back to LiveKit egress");
            }
        }
    }

    // Read before anything starts: a recording whose tier is unknown must not be made.
    let min_tier_level = recording_min_tier(&state.db_pool, &stream).await?;

    // Use stream_id + segment for deterministic, grouped filenames.
    let recording_id = format!("{}_seg{}", stream.id, segment);
    let output_path = format!("/data/recordings/{recording_id}.mp4");

    // Start egress via LiveKit (participant egress: captures host's tracks).
    // Always start dual egress: camera + screen share (separate files).
    let egress_info = state
        .sfu
        .start_local_recording(LocalRecordingRequest {
            room_name: sfu_room_name.to_string(),
            output_path: output_path.clone(),
            audio_only: is_audio,
            screen_share: true, // also start screen share egress
        })
        .await
        .map_err(|e| MMError::Internal(format!("egress start failed: {e}")))?;

    let room_id = stream.room_id;
    let stream_title = stream.title.as_deref().unwrap_or("Untitled");
    let title = if segment == 1 {
        format!("Recording: {stream_title}")
    } else {
        format!("Recording: {stream_title} (part {segment})")
    };

    let db = |e: sqlx::Error| MMError::Database(e.to_string());
    let mut tx = begin_row(&state.db_pool).await.map_err(db)?;
    sqlx::query(&format!(
        "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key, storage_backend, mime_type, title, egress_id, created_at, min_tier_level)
         SELECT $1, s.id, $3, $4, 'recording', $5, $6, 'local', $7, $8, $9, now(), NULLIF(GREATEST($10, {TIER_NOW}), 0)
           FROM mm_streams s WHERE s.id = $2",
    ))
    .bind(&recording_id)
    .bind(&stream.id)
    .bind(room_id)
    .bind(&stream.host_user_id)
    .bind(if is_audio { "audio" } else { "video" })
    .bind(&output_path)
    .bind(if is_audio { "audio/ogg" } else { "video/mp4" })
    .bind(&title)
    .bind(&egress_info.egress_id)
    .bind(min_tier_level)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;

    tracing::info!(
        recording_id = %recording_id,
        egress_id = %egress_info.egress_id,
        stream_id = %stream.id,
        "Server-side recording started"
    );

    // Spawn inactivity watchdog: auto-stop recording if stream ends or has
    // no participants for 2 minutes.
    {
        let state = state.clone();
        let sid = stream.id.clone();
        let eid = egress_info.egress_id.clone();
        let sfu_room = sfu_room_name.to_string();
        tokio::spawn(async move {
            recording_watchdog(state, sid, eid, sfu_room).await;
        });
    }

    Ok(Json(StartRecordingResponse {
        recording_id,
        egress_id: egress_info.egress_id,
        status: "recording".to_string(),
        segment,
    }))
}

// ---------------------------------------------------------------------------
// DELETE /streams/:id/record -- Stop server-side recording. Host only.
// ---------------------------------------------------------------------------

#[utoipa::path(
    delete,
    path = "/streams/{id}/record",
    tag = "recordings",
    params(("id" = String, Path, description = "Stream id")),
    responses(
        (status = 200, description = "Recording stopped", body = serde_json::Value),
        (status = 401, description = "Missing/invalid MM JWT or caller is not the host", body = ErrorResponse),
        (status = 404, description = "Stream or active recording not found", body = ErrorResponse),
        (status = 503, description = "MM_SFU_UNAVAILABLE: the media server did not confirm it, and the recording may still be running", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn stop_recording(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let stream_id = StreamId(id);
    let stream = state
        .db
        .get_stream(&stream_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "stream not found"))?;

    if stream.host_user_id != auth.user_id.0 {
        return Err(MMError::api(ErrorCode::Forbidden, "only the host can stop recording").into());
    }

    // To its end also when the host's connection breaks: half-way there the recorder is paused
    // and the row does not say so.
    let stop = async move {
        let _turn = crate::recording_start::turn(&stream.id).await;
        stop_active_recording(&state, &stream).await
    };
    let egress_id = tokio::spawn(stop).await.map_err(|e| MMError::Internal(e.to_string()))??;

    Ok(Json(serde_json::json!({
        "ok": true,
        "egress_id": egress_id,
        "status": "ready",
    })))
}

/// Pause the recording of `stream` that is running, or stop it when LiveKit makes it. Returns
/// its egress id.
async fn stop_active_recording(
    state: &SharedState,
    stream: &mm_db::models::Stream,
) -> Result<Option<String>, MMError> {
    // Twice at most: a recording can go on in its next part between the look at the rows and
    // the change, and then that part is the one to pause.
    let mut active = None;
    for _ in 0..2 {
        // Find the active recording for this stream
        active = active_recording(state, &stream.id).await?;
        let Some((recording_id, Some(eid))) = &active else {
            break;
        };
        // mm-switch path: pause (NOT finalise — file stays open for
        // resume). The egress_id starts with "mm-switch:" sentinel.
        if let Some(switch_source) = eid.strip_prefix("mm-switch:") {
            // It answers also when there is nothing to pause. Without an answer the recording may
            // go on, so the row stays as it is and the host learns about it.
            if let Some(switch) = state.origin_switch()
                && let Err(e) = crate::stream_lifecycle::switch_call_value(
                    crate::stream_lifecycle::END_SWITCH_CALL_TIMEOUT,
                    switch.record_pause(switch_source),
                )
                .await
            {
                tracing::warn!(source = %switch_source, error = %e, "mm-switch record pause failed");
                return Err(MMError::api(
                    ErrorCode::SfuUnavailable,
                    "The media server did not confirm the pause, so the recording may still be running. Try again.",
                ));
            }
            // By id: all parts of a stream share one egress_id, and the
            // finished ones must stay finished.
            let paused = sqlx::query(
                "UPDATE mm_recordings SET status = 'paused' WHERE id = $1 AND status = 'recording'",
            )
            .bind(recording_id)
            .execute(&state.db_pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            if paused.rows_affected() == 0 {
                continue;
            }
            tracing::info!(source = %switch_source, stream_id = %stream.id, "mm-switch recording paused");
        } else {
            // LiveKit egress path: actually stop (no pause concept).
            if let Err(e) = state.sfu.stop_egress(eid).await {
                tracing::warn!(egress_id = %eid, error = %e, "Failed to stop egress (may have already ended)");
            }
            sqlx::query(
                "UPDATE mm_recordings SET status = 'ready', completed_at = now() WHERE egress_id = $1 AND status = 'recording'",
            )
            .bind(eid)
            .execute(&state.db_pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
            tracing::info!(egress_id = %eid, stream_id = %stream.id, "Recording stopped");
        }
        break;
    }
    Ok(active.and_then(|(_, egress_id)| egress_id))
}

/// The recording of this stream that is running, newest first: its id and egress id.
async fn active_recording(
    state: &SharedState,
    stream_id: &str,
) -> Result<Option<(String, Option<String>)>, MMError> {
    sqlx::query_as(
        "SELECT id, egress_id FROM mm_recordings WHERE stream_id = $1 AND status = 'recording' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stream_id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))
}

// ---------------------------------------------------------------------------
// Recording inactivity watchdog.
//
// Runs in the background after a recording starts. Checks every 30 seconds
// whether the stream is still active and has participants. If the stream
// has ended OR no participants remain for 2 consecutive minutes, the
// recording is auto-stopped.
// ---------------------------------------------------------------------------

async fn recording_watchdog(
    state: SharedState,
    stream_id: String,
    egress_id: String,
    sfu_room: String,
) {
    const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
    const INACTIVITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    let mut empty_since: Option<tokio::time::Instant> = None;

    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;

        // Check if recording is still marked as active in DB.
        let still_recording = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM mm_recordings WHERE egress_id = $1 AND status = 'recording'",
        )
        .bind(&egress_id)
        .fetch_one(&state.db_pool)
        .await
        .unwrap_or(0)
            > 0;

        if !still_recording {
            tracing::debug!(egress_id = %egress_id, "Watchdog: recording already finalized, exiting");
            return;
        }

        // Check if the stream is still active.
        let stream_active = state
            .db
            .get_stream(&StreamId(stream_id.clone()))
            .await
            .ok()
            .flatten()
            .is_some_and(|s| s.status == "active");

        if !stream_active {
            tracing::info!(
                stream_id = %stream_id,
                egress_id = %egress_id,
                "Watchdog: stream ended, auto-stopping recording"
            );
            watchdog_stop_recording(&state, &egress_id).await;
            return;
        }

        // Check participant count via SFU.
        let has_participants = match state.sfu.list_participants(&sfu_room).await {
            Ok(participants) => !participants.is_empty(),
            Err(_) => true, // Assume participants if we can't check
        };

        if has_participants {
            empty_since = None;
        } else {
            let since = *empty_since.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() >= INACTIVITY_TIMEOUT {
                tracing::info!(
                    stream_id = %stream_id,
                    egress_id = %egress_id,
                    "Watchdog: no participants for 2 min, auto-stopping recording"
                );
                watchdog_stop_recording(&state, &egress_id).await;
                return;
            }
        }
    }
}

async fn watchdog_stop_recording(state: &SharedState, egress_id: &str) {
    // Stop the LiveKit egress (best-effort).
    if let Err(e) = state.sfu.stop_egress(egress_id).await {
        tracing::warn!(egress_id = %egress_id, error = %e, "Watchdog: failed to stop egress");
    }

    // Mark recording as ready.
    if let Err(e) = sqlx::query(
        "UPDATE mm_recordings SET status = 'ready', completed_at = now() WHERE egress_id = $1 AND status = 'recording'",
    )
    .bind(egress_id)
    .execute(&state.db_pool)
    .await
    {
        tracing::warn!(egress_id = %egress_id, error = %e, "Watchdog: failed to update recording status");
    }
}

/// Most streams `GET /rooms/{room_id}/streams` returns (the newest first).
const ROOM_STREAMS_LIMIT: u32 = 50;

/// The streams in `matrix_room_id` that `caller` may see: the newest
/// [`ROOM_STREAMS_LIMIT`] when the caller has joined the room, otherwise only
/// the ones among them the caller hosts.
///
/// Membership comes from [`crate::membership::joined_rooms`]. When Synapse does
/// not answer there is no list but an error (503): the apps take a live stream
/// that is not on the list for one that has ended. Synapse is only asked when
/// the answer matters: a room MM has never seen, or one whose streams are all
/// the caller's, needs no lookup.
///
/// Public, and taking its dependencies as arguments, so tests can drive it
/// against a real database and a stub Synapse (`AppState` is impractical to
/// build in tests).
pub async fn room_streams_visible_to(
    db: &dyn mm_db::Database,
    http: &reqwest::Client,
    homeserver_url: &str,
    synapse_admin_token: &str,
    matrix_room_id: &RoomId,
    caller: &mm_core::types::UserId,
) -> Result<Vec<mm_db::models::Stream>, MMError> {
    let Some(room) = db.get_room_by_matrix_id(matrix_room_id).await? else {
        return Ok(Vec::new());
    };
    let mut streams = db.list_streams(room.id, ROOM_STREAMS_LIMIT).await?;
    if streams.iter().all(|s| s.host_user_id == caller.0) {
        return Ok(streams);
    }

    let joined = crate::membership::joined_rooms(
        http,
        homeserver_url,
        synapse_admin_token,
        &caller.0,
    )
    .await?;
    if !joined.contains(&matrix_room_id.0) {
        streams.retain(|s| s.host_user_id == caller.0);
    }
    Ok(streams)
}

/// GET /rooms/:room_id/streams -- List streams in a room.
///
/// Returns the room's streams (all statuses, newest first, at most 50) when
/// the caller has joined the room. Anyone else gets only the streams they
/// host there, usually none. When the homeserver does not say who has joined,
/// the answer is 503 and says nothing about any stream: keep what you know. A
/// room MM has never seen answers with an empty list, not 404.
#[utoipa::path(
    get,
    path = "/rooms/{room_id}/streams",
    tag = "streams",
    params(("room_id" = String, Path, description = "Matrix room ID (URL-encoded)")),
    responses(
        (status = 200, description = "Streams in the room when the caller has joined it; otherwise only the caller's own (empty when MM has never seen the room)", body = RoomStreamsResponse),
        (status = 400, description = "MM_INVALID_REQUEST: room_id is not a Matrix room ID", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 503, description = "MM_HOMESERVER_UNREACHABLE: the homeserver does not say whether the caller has joined the room. Says nothing about the streams; keep what you know and ask again", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn list_room_streams(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
) -> Result<Json<RoomStreamsResponse>, ApiError> {
    crate::access::require_room_id(&room_id)?;
    // An unknown room answers "no streams", not 404: FluffyChat polls this on
    // every chat open, and a 404 floods the console.
    let cfg = state.config();
    let streams = room_streams_visible_to(
        state.db.as_ref(),
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &RoomId(room_id),
        &auth.user_id,
    )
    .await?;

    let mut entries = Vec::with_capacity(streams.len());
    for stream in streams {
        entries.push(stream_response_for_members(&state, stream).await);
    }

    Ok(Json(RoomStreamsResponse { streams: entries }))
}

/// Response body for `GET /turn-credentials`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct TurnCredentialsResponse {
    /// TURN/STUN ICE-server URIs the credential is valid for. Empty when the
    /// server has no `MM_TURN_URLS` configured — there is then no TURN to use,
    /// and the client connects with STUN only.
    ///
    /// HMAC-REST mode: the credential below is a short-lived HMAC. Dynamic-userdb
    /// mode: it is a per-call row password (stored only as `hmackey` server-side).
    urls: Vec<String>,
    /// coturn REST username: `"<unix_expiry>[:<mxid>]"`.
    username: String,
    /// `base64(HMAC-SHA1(shared_secret, username))`.
    credential: String,
    /// Seconds until the credential expires (also embedded in `username`).
    ttl_secs: u64,
    /// Unix second the credential stops working. Dynamic-userdb mode only
    /// (`None` on the legacy path): enforcement is row presence, swept by the
    /// 60s reaper, so clients should refetch by `expires_at - 60`.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

/// Query for `GET /turn-credentials`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct TurnCredentialsQuery {
    /// Stream (or call) id the credential is for. Dynamic-userdb mode keys
    /// the row by it so end-of-call revokes exactly this credential; omitted
    /// means a per-user row reaped by expiry only.
    #[serde(default)]
    stream_id: Option<String>,
}

/// GET /turn-credentials -- mint short-lived coturn REST credentials.
///
/// Hands the client a credential for THIS deployment's own TURN servers, so no
/// TURN host or credential is ever built into a client. The client fetches this
/// just before creating its `RTCPeerConnection`; on any non-2xx (signed out, a
/// server that predates this endpoint, or one with no TURN configured) it
/// connects with STUN only.
///
/// Requires `MM_TURN_SHARED_SECRET` (the same value coturn is given via
/// `use-auth-secret` / `--static-auth-secret`) or `MM_TURN_DYNAMIC_USERDB`;
/// returns 404 when neither is configured.
#[utoipa::path(
    get,
    path = "/turn-credentials",
    tag = "streams",
    params(TurnCredentialsQuery),
    responses(
        (status = 200, description = "Ephemeral coturn REST credentials", body = TurnCredentialsResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 404, description = "TURN credentials not configured on this server", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_turn_credentials(
    auth: AuthUser,
    State(state): State<SharedState>,
    Query(q): Query<TurnCredentialsQuery>,
) -> Result<Json<TurnCredentialsResponse>, ApiError> {
    let cfg = state.config();
    if cfg.turn.dynamic_userdb {
        return provision_dynamic_credential(&state, &cfg, &auth, q.stream_id).await;
    }
    let secret = cfg
        .turn
        .shared_secret_opt()
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "TURN credentials not configured"))?;
    let ttl = cfg.turn.ttl_secs;
    // Opaque per-user label (not the MXID): the coturn username travels in
    // cleartext STUN and is logged, so we must not leak who is relaying.
    let uid = mm_core::turn_auth::opaque_id(&auth.user_id.0);
    let creds = mm_core::turn_auth::generate_turn_credentials(secret, ttl, &uid);
    Ok(Json(TurnCredentialsResponse {
        urls: cfg.turn.urls.clone(),
        username: creds.username,
        credential: creds.credential,
        ttl_secs: ttl,
        expires_at: None,
    }))
}

/// Dynamic-userdb branch of `GET /turn-credentials`: provision a per-call row
/// instead of an HMAC. Enforcement is row presence (coturn looks the username
/// up on every allocation), so the TTL is a row lifetime, bounded to one hour:
/// the 60s reaper is the backstop, end-of-call revoke is the fast path.
async fn provision_dynamic_credential(
    state: &SharedState,
    cfg: &mm_core::config::Config,
    auth: &AuthUser,
    stream_id: Option<String>,
) -> Result<Json<TurnCredentialsResponse>, ApiError> {
    let realm = cfg.turn.realm.trim();
    if realm.is_empty() {
        // Fail closed: a wrong-or-empty realm rejects every allocation.
        return Err(MMError::api(ErrorCode::NotFound, "TURN realm not configured").into());
    }
    let uid = mm_core::turn_auth::opaque_id(&auth.user_id.0);
    let call_id = stream_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("user:{uid}"));
    let ttl = cfg.turn.ttl_secs.clamp(60, 3600);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires_at = now + ttl;
    let username = format!("mm-{uid}-{:08x}", rand_suffix());
    let password = mm_core::turn_auth::random_turn_password();
    let hmackey = mm_core::turn_auth::turn_hmackey(&username, realm, &password);
    let expires = chrono::DateTime::from_timestamp(expires_at as i64, 0)
        .ok_or_else(|| MMError::api(ErrorCode::Internal, "credential expiry out of range"))?;
    mm_db::turn_db::insert_turn_user(
        &state.db_pool,
        &call_id,
        &username,
        &auth.user_id.0,
        &hmackey,
        expires,
    )
    .await
    .map_err(|e| MMError::Database(format!("TURN provisioning failed: {e}")))?;
    Ok(Json(TurnCredentialsResponse {
        urls: cfg.turn.urls.clone(),
        username,
        credential: password,
        ttl_secs: ttl,
        expires_at: Some(expires_at),
    }))
}

/// 32 bits of randomness for the per-call username suffix (uniqueness, not secrecy).
fn rand_suffix() -> u32 {
    use rand::RngCore;
    rand::rng().next_u32()
}

/// Response body for `GET /streams/active-mine`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct ActiveStreamsResponse {
    active_streams: Vec<ActiveStreamEntry>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct ActiveStreamEntry {
    stream_id: String,
    room_id: String,
    title: Option<String>,
    host_user_id: String,
    participant_count: u32,
    started_at: String,
    /// As in the details of the stream: whether a TV can show it. Absent when not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    tv_way: Option<&'static str>,
    paused: bool,
    paused_since: Option<String>,
    pause_reason: Option<String>,
}

/// Most entries `GET /streams/active-mine` returns. The cap applies after the
/// membership filter, and the caller's own streams sort first, so it only ever
/// trims other hosts' streams in rooms the caller has joined.
const ACTIVE_MINE_LIMIT: u32 = 500;

/// GET /streams/active-mine -- live streams the caller can see.
///
/// Returns the active streams in rooms the caller has joined, plus every
/// active stream the caller hosts. Membership comes from Synapse's admin API
/// (`GET /_synapse/admin/v1/users/{user_id}/joined_rooms`) and the filter runs
/// in the database query, so no other room's id, title or host leaves the
/// server.
///
/// If membership cannot be resolved (no `MM_SYNAPSE_ADMIN_TOKEN`, or Synapse
/// is failing) the response fails closed to the caller's own streams.
#[utoipa::path(
    get,
    path = "/streams/active-mine",
    tag = "streams",
    responses(
        (status = 200, description = "Active streams in rooms the caller has joined, plus the streams the caller hosts", body = ActiveStreamsResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn list_active_mine(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<ActiveStreamsResponse>, ApiError> {
    let cfg = state.config();
    let joined = crate::membership::joined_rooms_or_none(
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &auth.user_id.0,
    )
    .await;
    let visible = state
        .db
        .list_active_streams_visible_to(&auth.user_id, &joined, ACTIVE_MINE_LIMIT)
        .await?;

    let mut entries = Vec::with_capacity(visible.len());
    for (s, matrix_room_id) in visible {
        let tv_way = crate::tv::way::for_the_apps(&state, &s).await;
        entries.push(ActiveStreamEntry {
            tv_way,
            stream_id: s.id,
            room_id: matrix_room_id,
            title: s.title,
            host_user_id: s.host_user_id,
            participant_count: s.participant_count.max(0) as u32,
            started_at: s.started_at.to_rfc3339(),
            paused: s.paused_since.is_some(),
            paused_since: s.paused_since.map(|t| t.to_rfc3339()),
            pause_reason: s.pause_reason,
        });
    }
    Ok(Json(ActiveStreamsResponse { active_streams: entries }))
}

/// Response body for `GET /credits`: the caller's own account, for an in-app banner.
///
/// While the credit rules are not in force for the caller (billing off, the ladder
/// only observing, no account, or an account that cannot be read) only
/// `enforced: false` is sent; every other field is absent, never null.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CreditsResponse {
    /// Whether the credit rules are in force for the caller.
    pub enforced: bool,
    /// The account's position in minor currency units: the ledger balance, less usage
    /// not yet charged, less the account's share of relay billing periods still open.
    /// Below zero is credit extended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_minor: Option<i64>,
    /// The account's currency, lower-case (for example `eur`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Whether the caller may start a new stream now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_go_live: Option<bool>,
    /// `served`, `in_allowance` or `allowance_ended`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<String>,
    /// Whole minutes until zero for a positive balance, until the end of the allowance
    /// at or below zero. Absent when nothing is burning, when there is no limit, or
    /// when the allowance has already ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes_left: Option<u32>,
    /// The newest notice delivered to the caller that is still open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<CreditNotice>,
}

/// A credit notice the bot delivered to the caller.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CreditNotice {
    /// The notice's kind, for example `below_zero` or `at_balance:500`.
    pub kind: String,
    /// The text the bot sent.
    pub message: String,
    /// RFC 3339 time the notice was delivered.
    pub sent_at: String,
}

/// GET /credits -- the caller's own credit standing, for an in-app banner.
///
/// Read-only, and only about the authenticated caller: no parameter names another
/// user. Always 200. Only `{"enforced": false}` while the credit rules are not in
/// force for the caller: billing off, the server only observing, no account, or an
/// account that cannot be read. The logic is `credit_gate::credits_for`.
#[utoipa::path(
    get,
    path = "/credits",
    tag = "streams",
    responses(
        (status = 200, description = "The caller's own credit standing; only `enforced: false` while the credit rules are not in force", body = CreditsResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_credits(auth: AuthUser, State(state): State<SharedState>) -> Json<CreditsResponse> {
    let cfg = state.config();
    Json(
        crate::credit_gate::credits_for(
            state.payments_pool(),
            &cfg,
            &auth.user_id.0,
            chrono::Utc::now(),
        )
        .await,
    )
}

// ---------------------------------------------------------------------------
// Recording handlers
// ---------------------------------------------------------------------------

const DEFAULT_PAGE_LIMIT: i64 = 20;
const MAX_PAGE_LIMIT: i64 = 100;

fn clamp_limit(limit: Option<i64>) -> u32 {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT) as u32
}

/// Extract the server name from a Matrix user ID (`@user:server`).
///
/// Returns an empty string if the input is not a well-formed Matrix user ID.
/// This is intentionally lenient so that callers can safely use the result
/// in a string comparison without panicking on bad inputs.
fn extract_server_from_user_id(user_id: &str) -> &str {
    user_id.split_once(':').map(|(_, s)| s).unwrap_or("")
}

/// A recording is tier-gated (premium) only when its `min_tier_level` is
/// `Some(n)` with `n > 0`. `None` or `Some(0)` means "for all" — free content
/// that any room member may watch, mirroring a free ("for all") live broadcast.
/// Both recording-access gates funnel through this so live and VOD agree on
/// what "free" means.
fn recording_is_tier_gated(min_tier_level: Option<i32>) -> bool {
    min_tier_level.is_some_and(|m| m > 0)
}

/// Whether the viewer's rights in the room allow gated recordings at all.
fn permits_gated_recording(
    viewer_user_id: &str,
    perms: Result<mm_core::permissions::TierPermissions, ApiError>,
) -> bool {
    match perms {
        Ok(p) => p.can_watch_recordings,
        // The recording is known to be gated: without the rights there is no link.
        Err(e) => {
            tracing::warn!(viewer_user_id, error = %e.0,
                "gated recording withheld: the viewer's rights are unavailable");
            false
        }
    }
}

/// Whether `viewer` may receive the playable URL for `recording` in
/// `matrix_room_id`. Combines the `can_watch_recordings` capability gate
/// (V027) with the numeric `min_tier_level` per-content gate (V026), matching
/// the single-recording GET. `true` when monetization is disabled, so
/// unmonetized rooms keep working. The content host always sees their own
/// recording.
async fn is_entitled_to_recording(
    state: &SharedState,
    viewer_user_id: &str,
    matrix_room_id: &str,
    recording: &Recording,
) -> bool {
    // Host always sees their own content — they have no subscription to
    // themselves and would otherwise fall to Spectator perms.
    if viewer_user_id == recording.host_user_id {
        return true;
    }
    let Some(entitlement_service) = state.entitlement_service.as_ref() else {
        // Monetization disabled: open, but for what is only for people let in.
        return refuse_if_closed(&state.db_pool, recording).await.is_ok();
    };
    // FREE recordings (min_tier_level NULL or 0) are watchable by anyone in the
    // room — a "for all" broadcast yields a "for all" recording, mirroring the
    // free live path. Only *tier-gated* (min_tier > 0) recordings require the
    // premium `can_watch_recordings` capability and a sufficient subscription.
    if !recording_is_tier_gated(recording.min_tier_level) {
        return true;
    }
    let min = recording.min_tier_level.unwrap(); // gated => Some(>0)
    let perms = crate::middleware::tier_gate::effective_permissions(
        state,
        viewer_user_id,
        &recording.host_user_id,
        matrix_room_id,
    )
    .await;
    if !permits_gated_recording(viewer_user_id, perms) {
        return false;
    }
    let sub_level = entitlement_service
        .check(viewer_user_id, &recording.host_user_id)
        .await
        .map(|e| e.tier_level)
        .unwrap_or(0);
    sub_level >= min
}

/// One page (`limit` rows, newest first, before `before_id`) of the ready
/// recordings in `matrix_room_id` that `caller` may see: every one when the
/// caller has joined the room, otherwise only the ones they host. `None` when
/// MM has never seen the room.
///
/// Membership comes from [`crate::membership::joined_rooms_or_none`] and fails
/// closed. Synapse is only asked when the page holds someone else's
/// recording. A non-member's page is queried on their own rows, so
/// `before_id` paging stays exact for them.
///
/// Public, and taking its dependencies as arguments, so tests can drive it
/// against a real database and a stub Synapse.
#[allow(clippy::too_many_arguments)]
pub async fn room_recordings_visible_to(
    db: &dyn mm_db::Database,
    http: &reqwest::Client,
    homeserver_url: &str,
    synapse_admin_token: &str,
    matrix_room_id: &RoomId,
    caller: &mm_core::types::UserId,
    limit: u32,
    before_id: Option<&str>,
) -> Result<Option<Vec<Recording>>, MMError> {
    let Some(room) = db.get_room_by_matrix_id(matrix_room_id).await? else {
        return Ok(None);
    };
    let page = db.list_room_recordings(room.id, limit, before_id, None).await?;
    if page.iter().all(|r| r.host_user_id == caller.0) {
        return Ok(Some(page));
    }

    let joined = crate::membership::joined_rooms_or_none(
        http,
        homeserver_url,
        synapse_admin_token,
        &caller.0,
    )
    .await;
    if joined.contains(&matrix_room_id.0) {
        return Ok(Some(page));
    }
    db.list_room_recordings(room.id, limit, before_id, Some(&caller.0))
        .await
        .map(Some)
}

/// Whether `caller` may see `recording` at all: they host it, or they have
/// joined its room. Fails closed like [`room_recordings_visible_to`]. The tier
/// gate runs separately, after this.
pub async fn recording_visible_to(
    db: &dyn mm_db::Database,
    http: &reqwest::Client,
    homeserver_url: &str,
    synapse_admin_token: &str,
    recording: &Recording,
    caller: &mm_core::types::UserId,
) -> Result<bool, MMError> {
    if recording.host_user_id == caller.0 {
        return Ok(true);
    }
    let Some(room) = db.get_room(recording.room_id).await? else {
        return Ok(false);
    };
    let joined = crate::membership::joined_rooms_or_none(
        http,
        homeserver_url,
        synapse_admin_token,
        &caller.0,
    )
    .await;
    Ok(joined.contains(&room.matrix_room_id))
}

/// GET /rooms/:room_id/recordings -- List ready recordings in a room.
///
/// Lists every ready recording when the caller has joined the room. Anyone
/// else gets only the recordings they host there, usually none. A failed
/// membership lookup counts as "not joined". Rows the caller's tier does not
/// cover keep their metadata but lose the playback URL.
#[utoipa::path(
    get,
    path = "/rooms/{room_id}/recordings",
    tag = "recordings",
    params(
        ("room_id" = String, Path, description = "Matrix room ID (URL-encoded)"),
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Recordings in the room when the caller has joined it, otherwise only the caller's own (gated rows have playback URLs withheld)", body = RecordingsResponse),
        (status = 400, description = "MM_INVALID_REQUEST: room_id is not a Matrix room ID", body = ErrorResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 404, description = "Room unknown to MM", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn list_room_recordings(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    Query(params): Query<PaginationParams>,
) -> Result<Json<RecordingsResponse>, ApiError> {
    crate::access::require_room_id(&room_id)?;
    let matrix_room_id = RoomId(room_id);
    let limit = clamp_limit(params.limit);
    let cfg = state.config();
    // Request one extra row to know whether more pages exist.
    let rows = room_recordings_visible_to(
        state.db.as_ref(),
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &matrix_room_id,
        &auth.user_id,
        limit + 1,
        params.before_id.as_deref(),
    )
    .await?
    .ok_or_else(|| MMError::api(ErrorCode::NotFound, "room not found"))?;

    let has_more = rows.len() > limit as usize;
    let links = RecordingLinks::from_config(&cfg);
    // Per-content tier gate: withhold the playable URL for rows the viewer is
    // not entitled to (V026 min_tier_level + V027 can_watch_recordings). The
    // row itself stays so clients can render a paywall tile. The single-row GET
    // 403s; the list silently strips URLs instead so one gated row doesn't fail
    // the whole page. Permission resolution is 60s-cached per (viewer, room).
    let page: Vec<Recording> = rows.into_iter().take(limit as usize).collect();
    // Ready caption tracks for the page in one query (V057). A captions
    // failure must never fail the recordings list — degrade to no tracks.
    let caption_tracks = match state
        .db
        .get_ready_caption_tracks(&page.iter().map(|r| r.id.clone()).collect::<Vec<_>>())
        .await
    {
        Ok(tracks) => tracks,
        Err(e) => {
            tracing::warn!(room_id = %matrix_room_id.0, error = %e,
                "recordings list: caption tracks unavailable, serving without them");
            Vec::new()
        }
    };
    let mut recordings = Vec::with_capacity(limit as usize);
    for r in page {
        let entitled =
            is_entitled_to_recording(&state, &auth.user_id.0, &matrix_room_id.0, &r).await;
        let resp = RecordingResponse::from_recording(r.clone(), &links)
            .with_captions(&r, &links, &caption_tracks);
        recordings.push(if entitled { resp } else { resp.withhold_url() });
    }

    Ok(Json(RecordingsResponse {
        recordings,
        has_more,
    }))
}

/// GET /recordings/:recording_id -- Get recording details.
/// When advertising is enabled, includes `ad_policy` with pre-roll decision, unless the caller
/// is being shown an ad already or was given several in the last minute.
///
/// Only the recording's host and members of its room see it. Anyone else gets
/// the same 404 as for a recording that does not exist, as does a caller whose
/// membership cannot be resolved.
#[utoipa::path(
    get,
    path = "/recordings/{recording_id}",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    responses(
        (status = 200, description = "Recording details (with ad_policy when advertising is enabled)", body = RecordingResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 402, description = "Recording is tier-gated and the caller is not entitled", body = ErrorResponse),
        (status = 404, description = "Recording not found, or the caller is neither its host nor in its room", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn get_recording(
    auth: AuthUser,
    State(state): State<SharedState>,
    Extension(limits): Extension<Arc<ClientState>>,
    Path(recording_id): Path<String>,
) -> Result<Json<RecordingResponse>, ApiError> {
    let recording = state
        .db
        .get_recording(&recording_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "recording not found"))?;

    if recording.status == RecordingStatus::Deleted.as_str() {
        return Err(MMError::api(ErrorCode::NotFound, "recording not found").into());
    }

    let cfg = state.config();
    if !recording_visible_to(
        state.db.as_ref(),
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &recording,
        &auth.user_id,
    )
    .await?
    {
        return Err(MMError::api(ErrorCode::NotFound, "recording not found").into());
    }

    // Per-tier permission gate (V027) + numeric min_tier_level gate (V026,
    // inherited from the parent stream). Recordings expose a playable cdn/mxc
    // URL in the response, so the gate must run before we build it.
    //
    // FREE recordings (min_tier_level NULL or 0) are watchable by ANYONE who
    // can be in the room — a "for all" broadcast yields a "for all" recording,
    // mirroring the free live-join path. The premium `can_watch_recordings`
    // capability only gates *tier-gated* (min_tier > 0) recordings; applying it
    // to free content wrongly blocked plain channel members whose Spectator
    // tier grants can_join_live but not can_watch_recordings.
    // Unmonetized rooms fail open to spectator perms.
    if state.entitlement_service.is_none() && auth.user_id.0 != recording.host_user_id {
        refuse_if_closed(&state.db_pool, &recording).await?;
    }
    if recording_is_tier_gated(recording.min_tier_level)
        && let Some(min) = recording.min_tier_level
        && state.entitlement_service.is_some()
        && auth.user_id.0 != recording.host_user_id
        && let Some(room) = state.db.get_room(recording.room_id).await?
    {
        crate::middleware::tier_gate::require_permission(
            &state,
            &auth.user_id.0,
            &recording.host_user_id,
            &room.matrix_room_id,
            |p| p.can_watch_recordings,
        )
        .await?;

        let sub_level = state
            .entitlement_service
            .as_ref()
            .unwrap()
            .check(&auth.user_id.0, &recording.host_user_id)
            .await
            .map(|e| e.tier_level)
            .unwrap_or(0);
        if sub_level < min {
            return Err(MMError::api(
                ErrorCode::TierTooLow,
                format!("Requires tier level {min} or higher to watch this recording"),
            )
            .into());
        }
    }

    // Ready caption tracks (V057). Degrades to no tracks on failure — the
    // recording itself must stay servable when captions are unavailable.
    let caption_tracks = match state.db.get_ready_caption_tracks(&[recording.id.clone()]).await {
        Ok(tracks) => tracks,
        Err(e) => {
            tracing::warn!(recording_id = %recording.id, error = %e,
                "recording details: caption tracks unavailable, serving without them");
            Vec::new()
        }
    };
    let links = RecordingLinks::from_config(&cfg);
    let mut resp = RecordingResponse::from_recording(recording.clone(), &links)
        .with_captions(&recording, &links, &caption_tracks);

    // VoD ad policy: run ad decision for pre-roll.
    // Skip entirely if the recording's host has opted out of advertising.
    let creator_ads_enabled = if let Some(pool) = state.payments_pool() {
        sqlx::query_scalar::<_, bool>(
            "SELECT ads_enabled FROM mm_creator_defaults WHERE creator_user_id = $1",
        )
        .bind(recording.host_user_id.as_str())
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
    } else {
        true
    };
    // Deciding records an ad, and an app reads a recording more often than it plays it. The same
    // two limits as `ads::ad_decision`; past them the recording comes without an ad.
    if creator_ads_enabled
        && let Some(ref engine) = state.ad_engine
        && !ad_is_running(engine, &recording.stream_id, &auth.user_id.0).await
        && limits.recording_ads.allow(&auth.user_id.0).is_ok()
    {
        let context = mm_ads::StreamAdContext {
            viewer_count: 0,
            stream_duration_secs: 0,
            categories: vec![],
            last_ad_at: None,
            host_user_id: recording.host_user_id.clone(),
        };
        let decision = engine
            .decide(
                &recording.stream_id,
                &auth.user_id.0,
                mm_ads::AdSlot::PreRoll,
                &context,
                false, // VoD, not live
            )
            .await;

        if let mm_ads::AdDecision::ServeAd { ref ad, ref impression_token, ref challenge, ref viewer_secret, ref slot, ref skip_after_secs, .. } = decision {
            resp.ad_policy = Some(serde_json::json!({
                "pre_roll": {
                    "ad_id": ad.ad_id,
                    "title": ad.title,
                    "media_url": ad.media_url,
                    "duration_secs": ad.duration_secs,
                    "click_through_url": ad.click_through_url,
                    "impression_token": impression_token,
                    "challenge": challenge,
                    "viewer_secret": viewer_secret,
                    "slot": slot,
                    "skip_after_secs": skip_after_secs,
                },
                "mid_rolls": [],
                "post_roll": null
            }));
        }
    }

    Ok(Json(resp))
}

/// Is `viewer` being shown an ad on this stream or one of its recordings? Yes when that
/// cannot be read: no ad, and the recording is served.
async fn ad_is_running(engine: &mm_ads::AdDecisionEngine, stream_id: &str, viewer: &str) -> bool {
    engine.impression_service().has_active_ad_break(stream_id, viewer).await.unwrap_or_else(|e| {
        tracing::warn!(stream_id, error = %e, "recording details: no ad, the running one is unknown");
        true
    })
}

/// DELETE /recordings/:recording_id -- Delete a recording (host only).
#[utoipa::path(
    delete,
    path = "/recordings/{recording_id}",
    tag = "recordings",
    params(("recording_id" = String, Path, description = "Recording id")),
    responses(
        (status = 200, description = "Recording deleted", body = OkResponse),
        (status = 401, description = "Missing/invalid MM JWT", body = ErrorResponse),
        (status = 403, description = "Caller is not the recording host", body = ErrorResponse),
        (status = 404, description = "Recording not found", body = ErrorResponse),
        (status = 409, description = "MM_STREAM_ACTIVE: the recording is still running; end the stream first", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn delete_recording(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(recording_id): Path<String>,
) -> Result<Json<OkResponse>, ApiError> {
    let recording = state
        .db
        .get_recording(&recording_id)
        .await?
        .ok_or_else(|| MMError::api(ErrorCode::NotFound, "recording not found"))?;

    if recording.status == RecordingStatus::Deleted.as_str() {
        return Err(MMError::api(ErrorCode::NotFound, "recording not found").into());
    }

    // Only the host of the original stream may delete.
    if recording.host_user_id != auth.user_id.0 {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only the host can delete this recording",
        )
        .into());
    }

    crate::recording_files::delete_recording(
        &state,
        &recording,
        crate::recording_files::Deletion::Finished,
    )
    .await?;

    Ok(Json(OkResponse { ok: true }))
}

// ---------------------------------------------------------------------------
// Egress helpers
// ---------------------------------------------------------------------------

/// Build an `EgressS3Config` from the application's `S3Config`, if S3 storage
/// is configured (bucket must be non-empty). Returns `None` when S3 is not set
/// up, allowing callers to skip egress gracefully.
fn build_egress_s3_config(s3: &mm_core::config::S3Config) -> Option<EgressS3Config> {
    if s3.bucket.is_empty() {
        return None;
    }
    Some(EgressS3Config {
        endpoint: s3.endpoint.clone().unwrap_or_default(),
        bucket: s3.bucket.clone(),
        region: s3.region.clone(),
        access_key: s3.access_key.clone(),
        secret_key: s3.secret_key.clone(),
        path_prefix: String::new(), // Caller must set per-stream prefix
        force_path_style: s3.path_style,
    })
}

#[cfg(test)]
mod transcode_opt_in_tests {
    use super::{
        OverrideRefused, SetStreamTranscodeRequest, StreamTranscodeResponse, TranscodeOptIn,
        TranscodeOverride, override_refused,
    };
    use mm_core::error::{ErrorCode, MMError};
    use serde_json::json;

    fn code(e: MMError) -> ErrorCode {
        match e {
            MMError::Api { code, .. } => code,
            other => panic!("expected an API error, got {other:?}"),
        }
    }

    /// Same codes the other host-only stream endpoints answer with, so clients
    /// that already handle `end`/`resume` handle this too.
    #[test]
    fn refusals_map_to_the_host_only_stream_codes() {
        assert_eq!(code(override_refused(OverrideRefused::NotFound)), ErrorCode::NotFound);
        assert_eq!(code(override_refused(OverrideRefused::NotHost)), ErrorCode::Forbidden);
        assert_eq!(code(override_refused(OverrideRefused::Ended)), ErrorCode::StreamEnded);
    }

    #[test]
    fn the_response_reports_the_veto_not_just_the_setting() {
        let released = TranscodeOptIn {
            broadcaster_default: true,
            broadcast_override: TranscodeOverride::Inherit,
            released: true,
        };
        assert_eq!(
            serde_json::to_value(StreamTranscodeResponse::from(released)).unwrap(),
            json!({
                "opt_in": "inherit",
                "default_opt_in": true,
                "released": true,
                "wants_transcoder": false,
            })
        );
    }

    #[test]
    fn the_request_accepts_only_the_stored_forms() {
        for ok in ["inherit", "on", "off"] {
            let r: SetStreamTranscodeRequest =
                serde_json::from_value(json!({ "opt_in": ok })).expect(ok);
            assert_eq!(r.opt_in.as_str(), ok);
        }
        for bad in [json!("ON"), json!("maybe"), json!(true), json!(null)] {
            assert!(
                serde_json::from_value::<SetStreamTranscodeRequest>(json!({ "opt_in": bad.clone() }))
                    .is_err(),
                "{bad} must be refused, not coerced"
            );
        }
        assert!(serde_json::from_value::<SetStreamTranscodeRequest>(json!({})).is_err());
    }
}

#[cfg(test)]
mod recording_gate_tests {
    use super::{permits_gated_recording, recording_is_tier_gated};
    use mm_core::error::MMError;
    use mm_core::permissions::TierPermissions;

    #[test]
    fn a_gated_recording_needs_known_rights_that_allow_it() {
        let viewer = "@viewer:example.org";
        assert!(permits_gated_recording(viewer, Ok(TierPermissions::full_size_user_default())));
        assert!(!permits_gated_recording(viewer, Ok(TierPermissions::spectator_default())));
        assert!(!permits_gated_recording(
            viewer,
            Err(MMError::Database("database away".into()).into())
        ));
    }

    // The "for all" rule: a recording is free (watchable by any room member,
    // no can_watch_recordings capability required) exactly when its parent
    // stream was free. Regression guard for the bug where a free broadcast's
    // recording was wrongly blocked for plain channel members.
    #[test]
    fn free_recordings_are_not_tier_gated() {
        assert!(!recording_is_tier_gated(None), "NULL min_tier => free");
        assert!(!recording_is_tier_gated(Some(0)), "tier 0 => free");
    }

    #[test]
    fn premium_recordings_are_tier_gated() {
        assert!(recording_is_tier_gated(Some(1)), "tier 1 => gated");
        assert!(recording_is_tier_gated(Some(5)), "tier 5 => gated");
    }

    // Defensive: a negative/garbage tier is treated as free, never as a gate
    // that could lock out everyone including the host's audience.
    #[test]
    fn negative_tier_is_treated_as_free() {
        assert!(!recording_is_tier_gated(Some(-1)));
    }
}

#[cfg(test)]
mod recording_caption_tests {
    use super::{RecordingLinks, RecordingResponse};
    use mm_db::models::CaptionTrack;

    fn links() -> RecordingLinks {
        let mut config = mm_core::config::Config::default();
        config.jwt_signing_key = "k".repeat(32);
        config.server.public_url = Some("https://mm.example".into());
        RecordingLinks::from_config(&config)
    }

    fn row(status: &str) -> mm_db::models::Recording {
        mm_db::models::Recording {
            id: "rec_cap".into(),
            stream_id: "s1".into(),
            room_id: 1,
            host_user_id: "@host:example.com".into(),
            status: status.into(),
            media_type: "video".into(),
            storage_key: "/data/recordings/rec_cap.webm".into(),
            storage_backend: "local".into(),
            mxc_url: None,
            cdn_url: None,
            duration_ms: Some(2000),
            size_bytes: Some(4096),
            mime_type: "video/webm".into(),
            sha256: None,
            title: Some("VOD".into()),
            egress_id: None,
            created_at: chrono::Utc::now(),
            completed_at: None,
            min_tier_level: None,
            mp4_status: "none".into(),
            mp4_key: None,
            link_access: "members".into(),
            paywall_price_sats: None,
        }
    }

    fn tracks() -> Vec<CaptionTrack> {
        vec![CaptionTrack {
            recording_id: "rec_cap".into(),
            lang: "en".into(),
            kind: "source".into(),
            status: "ready".into(),
            storage_key: Some("/data/recordings/rec_cap.en.vtt".into()),
            summary_text: Some("A summary.".into()),
        }]
    }

    /// A viewer who is not entitled to a recording gets no captions or
    /// summary — the same withholding as the playable URLs. The row itself
    /// stays so clients can render a paywall tile.
    #[test]
    fn withhold_strips_captions_and_summaries() {
        let rec = row("ready");
        let resp = RecordingResponse::from_recording(rec.clone(), &links())
            .with_captions(&rec, &links(), &tracks());
        assert_eq!(resp.caption_urls.len(), 1);
        assert_eq!(resp.summaries.len(), 1);

        let withheld = resp.withhold_url();
        assert!(withheld.playback_url.is_none());
        assert!(withheld.caption_urls.is_empty());
        assert!(withheld.summaries.is_empty());
        assert!(withheld.summary.is_none());
        let v = serde_json::to_value(&withheld).unwrap();
        assert!(v.get("caption_urls").is_none());
        assert!(v.get("summaries").is_none());
        assert!(v.get("summary").is_none());
    }

    /// Caption URLs are gated on track readiness like mp4_url: only `local`
    /// + `ready` recordings list URLs, and only for served languages.
    /// Summaries attach whenever present.
    #[test]
    fn caption_urls_gated_on_local_ready() {
        for (status, backend, expect) in [
            ("ready", "local", true),
            ("processing", "local", false),
            ("ready", "s3", false),
        ] {
            let mut rec = row(status);
            rec.storage_backend = backend.into();
            let resp = RecordingResponse::from_recording(rec.clone(), &links())
                .with_captions(&rec, &links(), &tracks());
            assert_eq!(
                resp.caption_urls.get("en").and_then(|u| u.split_once("?exp=")).map(|u| u.0),
                expect.then_some("https://mm.example/_mm/recordings/rec_cap.en.vtt"),
                "status={status} backend={backend}"
            );
            // The summary rides the row, not the gate.
            assert_eq!(
                resp.summaries.get("en").map(String::as_str),
                Some("A summary.")
            );
            // The singular convenience mirrors the source language.
            assert_eq!(resp.summary.as_deref(), Some("A summary."));
        }
    }
}

#[cfg(test)]
mod end_stream_egress_tests {
    use super::{
        EgressCleanup, Recording, cleanup_livekit_egresses, egress_cleanup_plan, egresses_to_stop,
        livekit_egresses_to_stop,
    };
    use mm_core::types::StreamId;
    use mm_sfu::{
        CreateRoomRequest, EgressInfo, EgressStatus, ParticipantInfo, ParticipantPermissions,
        RoomStats, SfuAdapter, SfuError, SfuRoom, SfuToken,
    };
    use std::sync::Mutex;

    fn row(status: &str, egress_id: Option<&str>) -> Recording {
        Recording {
            id: "rec_1".into(),
            stream_id: "stream_1".into(),
            room_id: 1,
            host_user_id: "@host:example.org".into(),
            status: status.into(),
            media_type: "video".into(),
            storage_key: "/data/recordings/stream_1_seg1.mp4".into(),
            storage_backend: "local".into(),
            mxc_url: None,
            cdn_url: None,
            duration_ms: None,
            size_bytes: None,
            mime_type: "video/mp4".into(),
            sha256: None,
            title: None,
            egress_id: egress_id.map(str::to_owned),
            created_at: chrono::Utc::now(),
            completed_at: None,
            min_tier_level: None,
            mp4_status: "none".into(),
            mp4_key: None,
            link_access: "members".into(),
            paywall_price_sats: None,
        }
    }

    #[test]
    fn stops_open_livekit_egresses() {
        let rows = [
            row("recording", Some("EG_one")),
            row("paused", Some("EG_two")),
        ];
        assert_eq!(livekit_egresses_to_stop(&rows), ["EG_one", "EG_two"]);
    }

    #[test]
    fn leaves_out_mm_switch_rows() {
        let rows = [
            row("recording", Some("mm-switch:stream_1")),
            row("paused", Some("mm-switch:stream_2")),
            row("recording", Some("EG_one")),
        ];
        assert_eq!(livekit_egresses_to_stop(&rows), ["EG_one"]);
    }

    #[test]
    fn leaves_out_rows_without_an_egress_id() {
        let rows = [row("recording", None), row("paused", None)];
        assert!(livekit_egresses_to_stop(&rows).is_empty());
    }

    #[test]
    fn leaves_out_closed_rows() {
        let rows = [
            row("ready", Some("EG_done")),
            row("failed", Some("EG_failed")),
            row("processing", Some("EG_processing")),
            row("deleted", Some("EG_deleted")),
        ];
        assert!(livekit_egresses_to_stop(&rows).is_empty());
    }

    #[test]
    fn no_rows_means_nothing_to_stop() {
        assert!(livekit_egresses_to_stop(&[]).is_empty());
    }

    #[test]
    fn cleanup_plan_is_none_without_open_livekit_rows() {
        // No rows at all: the normal switch-only broadcast.
        assert_eq!(egress_cleanup_plan(&[]), EgressCleanup::None);
        // mm-switch-only rows, closed LiveKit rows and a row without an egress id.
        let rows = [
            row("recording", Some("mm-switch:stream_1")),
            row("paused", Some("mm-switch:stream_2")),
            row("ready", Some("EG_done")),
            row("recording", None),
        ];
        assert_eq!(egress_cleanup_plan(&rows), EgressCleanup::None);
    }

    #[test]
    fn cleanup_plan_lists_and_stops_all_when_there_is_an_open_livekit_row() {
        let rows = [
            row("recording", Some("mm-switch:stream_1")),
            row("recording", Some("EG_one")),
        ];
        assert_eq!(
            egress_cleanup_plan(&rows),
            EgressCleanup::ListAndStopAll {
                fallback_ids: vec!["EG_one".to_owned()]
            }
        );
    }

    #[test]
    fn cleanup_plan_fallback_ids_are_all_the_open_livekit_rows() {
        let rows = [
            row("recording", Some("EG_one")),
            row("paused", Some("EG_two")),
            row("ready", Some("EG_done")),
        ];
        assert_eq!(
            egress_cleanup_plan(&rows),
            EgressCleanup::ListAndStopAll {
                fallback_ids: vec!["EG_one".to_owned(), "EG_two".to_owned()]
            }
        );
    }

    fn egress(id: &str, status: EgressStatus) -> EgressInfo {
        EgressInfo {
            egress_id: id.into(),
            status,
            room_name: "room".into(),
            started_at: None,
            output_url: None,
        }
    }

    #[test]
    fn stop_all_skips_egresses_that_are_finished_or_ending() {
        // (status, is it stopped?) — LiveKit's list_egresses(active = false) also returns the
        // room's finished egresses; stopping one of those is a failed call that the SFU circuit
        // breaker counts as an outage.
        let table = [
            (EgressStatus::Starting, true),
            (EgressStatus::Active, true),
            // A status newer than this build knows: not assumed finished.
            (EgressStatus::Unknown(42), true),
            (EgressStatus::Ending, false),
            (EgressStatus::Complete, false),
            // Failed also carries LiveKit's Aborted and LimitReached.
            (EgressStatus::Failed("boom".into()), false),
            (EgressStatus::Failed("aborted: boom".into()), false),
            (EgressStatus::Failed("egress limit reached".into()), false),
        ];
        for (status, stopped) in table {
            let listed = [egress("EG_x", status.clone())];
            let expected: &[&str] = if stopped { &["EG_x"] } else { &[] };
            assert_eq!(egresses_to_stop(&listed), expected, "{status}");
        }
    }

    #[test]
    fn stop_all_keeps_the_listed_order_and_drops_only_the_finished() {
        let listed = [
            egress("EG_done", EgressStatus::Complete),
            egress("EG_cam", EgressStatus::Active),
            egress("EG_ending", EgressStatus::Ending),
            egress("EG_screen", EgressStatus::Starting),
            egress("EG_failed", EgressStatus::Failed("x".into())),
        ];
        assert_eq!(egresses_to_stop(&listed), ["EG_cam", "EG_screen"]);
        assert!(egresses_to_stop(&[]).is_empty());
    }

    /// How the stub's `list_egresses` answers.
    enum Listing {
        Ok(Vec<EgressInfo>),
        Err,
    }

    /// A stub SFU that records every egress call the end-path cleanup makes.
    struct RecordingSfu {
        listing: Listing,
        /// Room names `list_egresses` was called with.
        listed: Mutex<Vec<String>>,
        /// Egress ids `stop_egress` was called with.
        stopped: Mutex<Vec<String>>,
        /// Egress ids whose `stop_egress` answers with an error.
        failing_stops: Vec<String>,
    }

    impl RecordingSfu {
        fn new(listing: Listing) -> Self {
            Self {
                listing,
                listed: Mutex::new(Vec::new()),
                stopped: Mutex::new(Vec::new()),
                failing_stops: Vec::new(),
            }
        }
        fn listed(&self) -> Vec<String> {
            self.listed.lock().unwrap().clone()
        }
        fn stopped(&self) -> Vec<String> {
            self.stopped.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl SfuAdapter for RecordingSfu {
        fn name(&self) -> &str {
            "recording"
        }
        async fn health_check(&self) -> Result<(), SfuError> {
            Ok(())
        }
        async fn create_room(&self, _req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
            unimplemented!()
        }
        async fn delete_room(&self, _id: &str) -> Result<(), SfuError> {
            unimplemented!()
        }
        async fn generate_token(
            &self,
            _room: &SfuRoom,
            _p: &ParticipantInfo,
            _perm: ParticipantPermissions,
        ) -> Result<SfuToken, SfuError> {
            unimplemented!()
        }
        async fn remove_participant(&self, _r: &str, _p: &str) -> Result<(), SfuError> {
            unimplemented!()
        }
        async fn list_participants(&self, _r: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
            unimplemented!()
        }
        async fn room_stats(&self, _r: &str) -> Result<RoomStats, SfuError> {
            unimplemented!()
        }
        fn supports_egress(&self) -> bool {
            true
        }
        async fn list_egresses(&self, room_name: &str) -> Result<Vec<EgressInfo>, SfuError> {
            self.listed.lock().unwrap().push(room_name.to_owned());
            match &self.listing {
                Listing::Ok(egresses) => Ok(egresses.clone()),
                Listing::Err => Err(SfuError::ConnectionFailed(
                    "egress not connected (redis required)".into(),
                )),
            }
        }
        async fn stop_egress(&self, egress_id: &str) -> Result<(), SfuError> {
            self.stopped.lock().unwrap().push(egress_id.to_owned());
            if self.failing_stops.iter().any(|id| id == egress_id) {
                Err(SfuError::ConnectionFailed("failed_precondition".into()))
            } else {
                Ok(())
            }
        }
    }

    fn stream_id() -> StreamId {
        StreamId("stream_1".into())
    }

    #[tokio::test]
    async fn cleanup_makes_no_egress_call_without_an_open_livekit_row() {
        // The normal switch-only broadcast, plus closed and row-less rows.
        let rows = [
            row("recording", Some("mm-switch:stream_1")),
            row("ready", Some("EG_done")),
            row("recording", None),
        ];
        let sfu = RecordingSfu::new(Listing::Ok(vec![egress("EG_a", EgressStatus::Active)]));

        cleanup_livekit_egresses(&sfu, &stream_id(), "room", &rows).await;
        cleanup_livekit_egresses(&sfu, &stream_id(), "room", &[]).await;

        assert!(sfu.listed().is_empty(), "no list_egresses call");
        assert!(sfu.stopped().is_empty(), "no stop_egress call");
    }

    #[tokio::test]
    async fn cleanup_stops_only_the_listed_egresses_that_are_not_finished() {
        let rows = [row("recording", Some("EG_cam"))];
        let sfu = RecordingSfu::new(Listing::Ok(vec![
            egress("EG_old", EgressStatus::Complete),
            egress("EG_cam", EgressStatus::Active),
            egress("EG_screen", EgressStatus::Starting),
            egress("EG_failed", EgressStatus::Failed("x".into())),
            egress("EG_ending", EgressStatus::Ending),
        ]));

        cleanup_livekit_egresses(&sfu, &stream_id(), "sfu-room-1", &rows).await;

        assert_eq!(sfu.listed(), ["sfu-room-1"]);
        assert_eq!(sfu.stopped(), ["EG_cam", "EG_screen"]);
    }

    #[tokio::test]
    async fn cleanup_does_not_add_the_row_ids_to_a_successful_listing() {
        // The row's egress is not in the listing (already gone): not stopped blindly.
        let rows = [row("recording", Some("EG_row"))];
        let sfu = RecordingSfu::new(Listing::Ok(vec![egress("EG_screen", EgressStatus::Active)]));

        cleanup_livekit_egresses(&sfu, &stream_id(), "room", &rows).await;

        assert_eq!(sfu.stopped(), ["EG_screen"]);
    }

    #[tokio::test]
    async fn cleanup_stops_the_row_ids_when_listing_fails() {
        let rows = [
            row("recording", Some("EG_one")),
            row("paused", Some("EG_two")),
            row("recording", Some("mm-switch:stream_1")),
            row("ready", Some("EG_done")),
        ];
        let sfu = RecordingSfu::new(Listing::Err);

        cleanup_livekit_egresses(&sfu, &stream_id(), "room", &rows).await;

        assert_eq!(sfu.listed(), ["room"]);
        assert_eq!(sfu.stopped(), ["EG_one", "EG_two"]);
    }

    #[tokio::test]
    async fn cleanup_keeps_stopping_after_a_failed_stop() {
        let rows = [row("recording", Some("EG_cam"))];
        let mut sfu = RecordingSfu::new(Listing::Ok(vec![
            egress("EG_cam", EgressStatus::Active),
            egress("EG_screen", EgressStatus::Active),
        ]));
        sfu.failing_stops = vec!["EG_cam".to_owned()];

        cleanup_livekit_egresses(&sfu, &stream_id(), "room", &rows).await;

        assert_eq!(
            sfu.stopped(),
            ["EG_cam", "EG_screen"],
            "best-effort: both tried"
        );
    }

    #[test]
    fn member_switch_viewer_id_keeps_the_pinned_format() {
        // Store apps receive ids derived from the bare user id; changing
        // that shape breaks ad switching for apps already shipped.
        // Per-join guest identity replaced the old suffixing helper: the
        // derivation is verbatim for members and guests alike, and the
        // per-browser uniqueness of share-link joins is covered at the real
        // seam — two public joins on one grant mint distinct user ids and
        // distinct switch viewer ids (share-link integration tests).
        assert_eq!(
            mm_core::switch_client::switch_viewer_id("s-1", "@alice:hs"),
            "viewer-s-1--alice-hs",
        );
    }
}

#[cfg(test)]
mod guest_seat_tests {
    use super::{guest_seat_user_id, is_grant_seat};

    #[test]
    fn each_minted_seat_is_unique_but_stays_on_its_grant() {
        // Two browsers joining on one link must land on different seats, or
        // their switch viewers collapse into one session again.
        let a = guest_seat_user_id("g-1");
        let b = guest_seat_user_id("g-1");
        assert_ne!(a.0, b.0);
        assert!(is_grant_seat(&a.0, "g-1"));
        assert!(is_grant_seat(&b.0, "g-1"));
        // Same-shaped seats on another link are not this link's.
        assert!(!is_grant_seat(&a.0, "g-2"));
        // A longer grant id sharing the prefix does not match either way:
        // the trailing colon is the boundary.
        assert!(!is_grant_seat("guest:g-1:x", "g-1-x"));
        assert!(!is_grant_seat("guest:g-1-x:y", "g-1"));
        // A member is never a guest seat.
        assert!(!is_grant_seat("@alice:hs", "g-1"));
    }

    // The grant id of a join comes from the request body, and the lookup that admits
    // it (`Uuid::parse_str`) reads more spellings than the one a share link carries.
    // Made-up ids.
    const CANONICAL: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const OTHER_SPELLINGS: [&str; 4] = [
        "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE",
        "{aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee}",
        "urn:uuid:aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "aaaaaaaabbbb4ccc8dddeeeeeeeeeeee",
    ];

    #[test]
    fn a_seat_is_named_by_the_canonical_grant_id_whatever_the_request_spelled() {
        // Every id derived from the name (switch viewer id, ad source id) and the
        // log's share grant redaction count on this one spelling.
        for spelling in OTHER_SPELLINGS {
            let seat = guest_seat_user_id(spelling);
            assert!(
                seat.0.starts_with(&format!("guest:{CANONICAL}:")),
                "{spelling} gave {}",
                seat.0
            );
        }
    }

    #[test]
    fn a_seat_is_found_under_any_spelling_of_its_grant_id() {
        // The offer re-check gets the grant id from the request too.
        let seat = guest_seat_user_id(CANONICAL);
        for spelling in OTHER_SPELLINGS {
            assert!(is_grant_seat(&seat.0, spelling), "{spelling}");
        }
        assert!(!is_grant_seat(
            &seat.0,
            "{0f0f0f0f-1111-4222-8333-444444444444}"
        ));
    }

    #[test]
    fn legacy_bare_guest_rows_still_count_as_seats() {
        // Seats taken before per-join identity existed keep working through
        // the offer re-check.
        assert!(is_grant_seat("guest:g-1", "g-1"));
        assert!(!is_grant_seat("guest:g-1", "g-2"));
    }

    #[test]
    fn distinct_seats_derive_distinct_switch_viewer_ids() {
        // The census-side derivation both the join response and the proxy
        // offer re-check compute: different seats, different viewers, same
        // grant prefix.
        let a = guest_seat_user_id("g-1");
        let b = guest_seat_user_id("g-1");
        let vid_a = mm_core::switch_client::switch_viewer_id("s-1", &a.0);
        let vid_b = mm_core::switch_client::switch_viewer_id("s-1", &b.0);
        assert_ne!(vid_a, vid_b);
        assert!(vid_a.starts_with("viewer-s-1-guest-g-1-"));
        assert!(vid_b.starts_with("viewer-s-1-guest-g-1-"));
    }
}
