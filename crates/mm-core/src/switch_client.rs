//! HTTP client for the mm-switch media switching service.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::Sha256;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use crate::http::SendTimed;

type HmacSha256 = Hmac<Sha256>;

/// Mint a cascade capability token (R2): the credential a relay node presents to the
/// *origin* when it cascades a broadcast as a viewer (see `CascadeSource.postOffer`,
/// `services/mm-switch/source_cascade.go`). This is deliberately NOT
/// `switch_auth::generate_switch_token` reused with role `viewer`: that token's subject is
/// an opaque string the origin trusts verbatim, whereas a cascade token's claim is
/// SELF-DESCRIBING — the broadcast id is signed into the token itself, so
/// `validateCascadeToken` on the Go side can refuse a token minted for one broadcast being
/// replayed against another, with no separate lookup.
///
/// Wire format: `{claim}.{hmac_hex}` where
/// `claim = "cascade:{broadcast_id}:{relay_node_id}:{exp_unix}"`, HMAC-SHA256 over the
/// claim bytes using the SAME secret mm-switch's HMAC auth already shares with mm-core
/// (`switch_auth::generate_switch_token`'s key). Two dot-separated parts, not three — this
/// is what lets mm-switch's `validateToken` immediately recognise a cascade token as "not
/// an ordinary token" (3 parts expected) and route it to `validateCascadeToken` instead,
/// without look-alike collisions with `cascade`-prefixed ordinary subjects.
///
/// The claim format is a cross-language contract: `mint_cascade_token_roundtrip` below and
/// Go's `TestCascadeTokenValid` assert the IDENTICAL token string for the same inputs, so a
/// format drift between the two languages fails a test instead of failing in production.
pub fn mint_cascade_token(
    secret: &str,
    broadcast_id: &str,
    relay_node_id: &str,
    ttl: Duration,
    now: SystemTime,
) -> String {
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .expect("now must not be before the Unix epoch")
        .as_secs();
    let exp = now_secs + ttl.as_secs();
    let claim = format!("cascade:{broadcast_id}:{relay_node_id}:{exp}");

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(claim.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());

    format!("{claim}.{sig}")
}

/// Result of [`SwitchClient::add_cascade_source`]. Not a plain `Result<(), String>`
/// because the pool-sync loop treats three outcomes differently: `Created` and
/// `AlreadyExists` both mean "the relay has the source, move on"; `Unauthorized`
/// means the relay rejected our token and the caller should mint a fresh one and
/// retry — the renewal path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CascadeSeedOutcome {
    Created,
    AlreadyExists,
    Unauthorized,
}

/// Client for mm-switch API.
pub struct SwitchClient {
    base_url: String,
    http: reqwest::Client,
    /// Optional HMAC secret for signing auth tokens.
    /// When set, all requests include `Authorization: Bearer {token}`.
    auth_secret: Option<String>,
}

/// Redacted: `auth_secret` is an HMAC key, and a `Debug` derive would print it
/// into any log line or test failure that formats an error containing a client.
impl std::fmt::Debug for SwitchClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchClient")
            .field("base_url", &self.base_url)
            .field("auth", &if self.auth_secret.is_some() { "hmac" } else { "none" })
            .finish()
    }
}

/// Result of polling a recording's MP4 transcode state, with the finalised
/// file size + playback duration when mm-switch has measured them.
#[derive(Debug, Clone)]
pub struct RecordMp4Status {
    pub status: String,
    pub size_bytes: Option<i64>,
    pub duration_ms: Option<i64>,
}

/// The answer to [`SwitchClient::convert_to_mp4`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionAnswer {
    /// The MP4 is there, being made or waiting for its turn.
    Accepted,
    /// mm-switch has no file of this recording, so there will never be an MP4.
    NoRecording,
    /// Not now: the files are in use, or something went wrong. Ask again later.
    NotNow { status: u16 },
    /// A build that cannot be asked.
    Unsupported,
}

/// Why [`SwitchClient::switch_viewer`] failed. Both variants carry the message to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchViewerError {
    /// The node does not hold this viewer: their connection ended and mm-switch removed
    /// them, keeping no record of when, or they were never on this node.
    ViewerNotFound(String),
    /// Anything else. An unknown *source* is one of these: mm-switch looks the viewer up
    /// first (`SwitchViewer`, services/mm-switch/switch.go), so that 404 means the viewer
    /// is still connected.
    Other(String),
}

impl std::fmt::Display for SwitchViewerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ViewerNotFound(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// The file that mm-switch writes a recording to. It is settled when the recording starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingFile {
    /// WebM with VP8, which players can open.
    WebM,
    /// Matroska with H.264, which hardly any player opens: it is for making the MP4 from.
    H264,
}

/// Why [`SwitchClient::record_start_or_resume`] is not recording under the id it was given.
/// The strings are messages to log, unless said otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordStartError {
    /// The node does not have this source: not published yet, or published elsewhere.
    SourceNotFound(String),
    /// There are files under this recording id already, for example because mm-switch
    /// restarted during the recording. Nothing was touched; a new id works.
    IdTaken(String),
    /// Another recording of this source, the one named here, is running or paused. It goes on.
    OtherRunning { recording_id: String },
    /// The source's recorder, of the recording named here, is over: it gave up (`failed`), or
    /// was closed with a complete file. Nothing is recorded. An older mm-switch keeps such a
    /// recorder, and starts no other, until it is finalised (`kept`).
    RecorderOver { recording_id: String, failed: bool, kept: bool },
    /// The files of this recording are being deleted.
    InUse(String),
    /// The recorder cannot write this stream's video codec. Trying again does not help.
    UnsupportedCodec(String),
    /// The encoder sends pictures out of order (B-frames), which cannot be recorded. Trying again
    /// does not help.
    BFrames(String),
    /// No answer that can be read: whether it is being recorded now is not known.
    NoAnswer(String),
    /// Refused for any other reason. Nothing was started.
    Other(String),
}

impl std::fmt::Display for RecordStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceNotFound(msg)
            | Self::IdTaken(msg)
            | Self::InUse(msg)
            | Self::UnsupportedCodec(msg)
            | Self::BFrames(msg)
            | Self::NoAnswer(msg)
            | Self::Other(msg) => f.write_str(msg),
            Self::OtherRunning { recording_id } => {
                write!(f, "another recording is running: {recording_id}")
            }
            Self::RecorderOver { recording_id, failed, .. } => {
                let how = if *failed { "failed" } else { "was closed" };
                write!(f, "the recorder of {recording_id} {how}")
            }
        }
    }
}

/// The recording that mm-switch writes to `path`.
fn recording_of_path(path: &str) -> Option<&str> {
    path.rsplit('/').next()?.strip_suffix(".webm").filter(|id| !id.is_empty())
}

/// What mm-switch answers to a record request, a refusal included. A build before the id was
/// checked sends only `state` and `path`.
#[derive(Default, Deserialize)]
struct RecordAnswer {
    error: Option<String>,
    recording_id: Option<String>,
    state: Option<String>,
    path: Option<String>,
    /// That of the file. A build that does not say records VP8 only.
    video_codec: Option<String>,
}

impl RecordAnswer {
    /// Is `asked` being recorded, now that mm-switch has answered 200?
    fn started(self, asked: &str) -> Result<RecordingFile, RecordStartError> {
        let written = self
            .recording_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| recording_of_path(self.path.as_deref()?))
            .unwrap_or(asked);
        match self.state.as_deref() {
            Some(over @ ("failed" | "finished")) => Err(RecordStartError::RecorderOver {
                recording_id: written.to_owned(),
                failed: over == "failed",
                kept: true,
            }),
            _ if written != asked => {
                Err(RecordStartError::OtherRunning { recording_id: written.to_owned() })
            }
            _ if self.video_codec.as_deref() == Some("H264") => Ok(RecordingFile::H264),
            _ => Ok(RecordingFile::WebM),
        }
    }

    /// Why mm-switch answered 409 to a request to record `asked`.
    fn conflict(self, asked: &str, msg: String) -> RecordStartError {
        match (self.error.as_deref(), self.recording_id) {
            (Some("recording_id_mismatch"), Some(recording_id)) => {
                RecordStartError::OtherRunning { recording_id }
            }
            (Some("recording_id_mismatch"), None) => RecordStartError::Other(msg),
            (Some("recording_failed"), id) => RecordStartError::RecorderOver {
                recording_id: id.unwrap_or_else(|| asked.to_owned()),
                failed: true,
                kept: false,
            },
            (Some("recording_in_use"), _) => RecordStartError::InUse(msg),
            // `recording_exists`, and whatever a build says that knows no other reason.
            _ => RecordStartError::IdTaken(msg),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchSource {
    pub id: String,
    #[serde(rename = "type")]
    pub source_type: String,
    pub active: bool,
    /// The programme is held: media from the source is not forwarded (its publisher is
    /// gone or the host asked). Absent from an older mm-switch, hence the default.
    #[serde(default)]
    pub paused: bool,
    /// Why it is paused (`host`, `publisher_gone`); mm-switch omits it when not paused.
    #[serde(default)]
    pub pause_reason: Option<String>,
    /// The state of its recorder: `none`, `recording`, `paused`, `failed` or `finished`.
    /// `None` from a build that does not say.
    #[serde(default)]
    pub recorder: Option<String>,
    /// The recording of that recorder. An older mm-switch does not say.
    #[serde(default)]
    pub recording_id: Option<String>,
    /// The codec of its video, `VP8` or `H264`. `None` while no video has arrived, and from an
    /// older mm-switch.
    #[serde(default)]
    pub video_codec: Option<String>,
    /// Its publisher is an encoder with a stream key, not an app. An older mm-switch does not
    /// say, so `false` can also mean that.
    #[serde(default)]
    pub whip: bool,
}

/// One source's cumulative egress within one epoch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchEgressReading {
    pub source: String,
    pub bytes: i64,
}

/// A node's egress counters. Field names match `services/mm-switch/egress.go`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchEgress {
    /// Identifies this node process's counters. **Readings with different epochs
    /// must not be subtracted.**
    pub epoch: String,
    /// When this epoch's counters began.
    pub since: chrono::DateTime<chrono::Utc>,
    /// Transport overhead included per packet, so a reader can recompute after the
    /// figure is recalibrated against the provider's own egress counter.
    pub overhead_bytes_per_packet: i64,
    #[serde(default)]
    pub sources: Vec<SwitchEgressReading>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchViewer {
    pub id: String,
    pub current_source: String,
    pub connected: bool,
}

/// mm-switch `GET /health` body (`status` is implied by a 2xx and not kept).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SwitchHealth {
    pub sources: u64,
    pub viewers: u64,
    /// Recorder count per state (`recording`, `paused`, ...). Go encodes an empty map as `null`.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub recorders: std::collections::BTreeMap<String, u64>,
}

fn null_as_empty<'de, D>(d: D) -> Result<std::collections::BTreeMap<String, u64>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<std::collections::BTreeMap<String, u64>>::deserialize(d)?.unwrap_or_default())
}

/// A live-captions VTT the switch rendered from its tap finals, if the
/// stream opted into live captions and produced any final lines. mm-core
/// marks the matching caption row ready (skipping worker STT); absent
/// means the VOD worker path owns this recording.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LiveVtt {
    pub recording_id: String,
    pub storage_key: String,
}

/// What mm-switch says about a recording it has just closed. All empty: there was none to close.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct FinalisedRecording {
    #[serde(default)]
    state: String,
    /// Missing in an older mm-switch, whose `path` says it.
    #[serde(default)]
    recording_id: Option<String>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    pub live_vtt: Option<LiveVtt>,
}

impl FinalisedRecording {
    /// Was there anything to close?
    pub fn closed(&self) -> bool {
        !self.state.is_empty()
    }

    /// The recorder gave up on it.
    pub fn failed(&self) -> bool {
        self.state == "failed"
    }

    /// The id of the recording, when the recorder gave up on it.
    pub fn failed_id(&self) -> Option<&str> {
        if !self.failed() {
            return None;
        }
        self.recording_id.as_deref().or_else(|| recording_of_path(&self.path))
    }
}

/// The answer to [`SwitchClient::delete_recording`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingDeletion {
    Deleted { files: u64 },
    /// Nothing or not everything was deleted. 409: the files are still being written.
    Refused { status: u16 },
}

/// The SHA-256 and size in bytes of a file a node is told to play (`POST /api/sources/file`), so
/// the node can check what it downloads and cache it by hash. Only a well-formed value exists: 64
/// lower-case hex characters and a positive size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIntegrity {
    sha256: String,
    bytes: u64,
}

impl FileIntegrity {
    /// `None` unless `sha256` is 64 lower-case hex characters and `bytes` is positive.
    pub fn new(sha256: &str, bytes: i64) -> Option<Self> {
        let well_formed = sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let bytes = u64::try_from(bytes).ok().filter(|&n| n > 0)?;
        well_formed.then(|| Self {
            sha256: sha256.to_string(),
            bytes,
        })
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// The body of `POST /api/sources/file`: `id`, `path` and `loop`, plus `sha256` and `bytes` when
/// the file's integrity is known. Both keys are left out entirely when it is not.
fn file_source_body(
    id: &str,
    path: &str,
    loop_playback: bool,
    integrity: Option<&FileIntegrity>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "id": id,
        "path": path,
        "loop": loop_playback,
    });
    if let Some(i) = integrity {
        body["sha256"] = serde_json::Value::from(i.sha256.as_str());
        body["bytes"] = serde_json::Value::from(i.bytes);
    }
    body
}

impl SwitchClient {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            http: crate::http::shared().clone(),
            auth_secret: None,
        }
    }

    /// Create a client with HMAC token authentication enabled.
    pub fn with_auth(base_url: &str, secret: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            http: crate::http::shared().clone(),
            auth_secret: Some(secret),
        }
    }

    /// The node this client talks to. Used by `SwitchPool` for diagnostics and
    /// by tests to tell two clients apart without relying on pointer identity.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Generate a server-role Bearer token (TTL 60s) and attach it to a
    /// request builder. No-op if auth is not configured.
    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref secret) = self.auth_secret {
            let token = crate::switch_auth::generate_switch_token(secret, "server", "mm-core", 60);
            req.bearer_auth(token)
        } else {
            req
        }
    }

    /// Forward a viewer's WebRTC offer to this node and return its answer (FR-350).
    ///
    /// **This method takes an explicit token and does NOT use `apply_auth`.**
    /// `apply_auth` mints a `server`-role token with `sub = "mm-core"`, and the
    /// switch exempts the server role from binding a body id to the token subject
    /// (FR-347a) — precisely because mm-core's control-plane token names mm-core,
    /// not a resource. Reusing it here would take that exemption and reopen the
    /// hole the binding closes: any viewer could be given any other viewer's id.
    ///
    /// So the caller mints a **`viewer`**-role token whose `sub` is the viewer id
    /// it derived server-side from the authenticated Matrix user, and the node
    /// then enforces `body.id == sub` for us (FR-347b).
    ///
    /// ## Capacity
    ///
    /// Size this path by **concurrent held connections × non-trickle ICE gather
    /// time**, not by requests per second. The node does not answer until ICE
    /// gathering completes, so every in-flight offer holds a connection here for
    /// the whole gather — design §6.2's "~170 rps" is the wrong unit (FR-350).
    pub async fn viewer_offer(
        &self,
        viewer_id: &str,
        viewer_token: &str,
        offer: &serde_json::Value,
        source_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let mut body = serde_json::json!({ "id": viewer_id, "offer": offer });
        if let Some(src) = source_id {
            body["source_id"] = serde_json::Value::String(src.to_string());
        }

        let resp = self
            .http
            .post(format!("{}/api/viewers/offer", self.base_url))
            .bearer_auth(viewer_token)
            .json(&body)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("viewer offer failed: {e}"))?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            // The status is carried in the message because 403 here means the
            // binding rejected us — a bug in the caller's token minting, not a
            // client error — and it must be distinguishable from a 5xx.
            return Err(format!("viewer offer rejected: {status}: {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("viewer offer parse error: {e}"))
    }

    /// Disconnect a viewer from this node. Server-role: mm-core is acting on its
    /// own behalf to clean up, not on a viewer's. The id is made from a Matrix name, which
    /// may contain a `/`.
    pub async fn remove_viewer(&self, viewer_id: &str) -> Result<(), String> {
        let mut url = reqwest::Url::parse(&format!("{}/api/viewers/", self.base_url))
            .map_err(|e| format!("viewer remove failed: {e}"))?;
        url.path_segments_mut()
            .map_err(|()| "viewer remove failed: the switch URL has no path".to_string())?
            .pop_if_empty()
            .push(viewer_id);
        let req = self.http.delete(url);
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("viewer remove failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("viewer remove rejected: {status}: {text}"));
        }
        Ok(())
    }

    /// Register a file/URL as a media source. `integrity`, when known, is the file's SHA-256 and
    /// size: the node downloads the file when the source is added, checks it against them and
    /// caches it by hash, and answers with an error (registering nothing) when it cannot. Without
    /// it the body carries only `id`, `path` and `loop`, as before.
    pub async fn add_file_source(
        &self,
        id: &str,
        path: &str,
        loop_playback: bool,
        integrity: Option<&FileIntegrity>,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!("{}/api/sources/file", self.base_url))
            .json(&file_source_body(id, path, loop_playback, integrity));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch request failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch error {status}: {text}"));
        }
        Ok(())
    }

    /// Register a LiveKit room as a source (mm-switch subscribes to streamer's tracks).
    pub async fn add_livekit_source(
        &self,
        id: &str,
        lk_url: &str,
        api_key: &str,
        api_secret: &str,
        room_name: &str,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!("{}/api/sources/livekit", self.base_url))
            .json(&serde_json::json!({
                "id": id,
                "url": lk_url,
                "api_key": api_key,
                "api_secret": api_secret,
                "room_name": room_name,
                "identity": format!("mm-switch-{}", id),
            }));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch request failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch error {status}: {text}"));
        }
        Ok(())
    }

    /// Register a cascade viewer source on a relay node (R2): the relay cascades a
    /// broadcast by posting its own viewer offer to the origin, authenticated with
    /// `token` (a [`mint_cascade_token`] capability). Mirrors `add_livekit_source`'s
    /// shape, but posts to `node_base_url` rather than `self.base_url` — this is
    /// called from the pool-sync loop, which holds one `SwitchClient` per relay and
    /// wants to reuse its connection pool rather than mint a throwaway client per call.
    ///
    /// `services/mm-switch/source_cascade.go`'s `POST /api/sources/cascade` is
    /// idempotent by design: a duplicate id answers 409, which this maps to
    /// [`CascadeSeedOutcome::AlreadyExists`] rather than an error, so a caller that
    /// re-seeds every tick does not have to special-case "already there".
    ///
    /// B2: this route is `wrapAuth(authSecret, serverOnly, …)` on the relay — it demands
    /// mm-core's own server-role bearer, a COMPLETELY DIFFERENT credential from `token`
    /// (which the relay will present to the ORIGIN, not to us). `apply_auth` attaches that
    /// bearer, following `add_file_source`/`add_livekit_source`'s precedent. Without it
    /// every seed 401s before `handleAddCascadeSource` ever runs — see the `self.auth_secret`
    /// requirement on `self` (the caller must build this client via [`Self::with_auth`]).
    ///
    /// `relay_node_id` (M1) is forwarded in its own body field so the relay's
    /// `CascadeSource` can fold it into the per-relay viewer id it presents to the origin
    /// without ever having to parse it back out of an opaque string.
    pub async fn add_cascade_source(
        &self,
        node_base_url: &str,
        id: &str,
        origin_url: &str,
        token: &str,
        relay_node_id: &str,
    ) -> Result<CascadeSeedOutcome, String> {
        let req = self
            .http
            .post(format!(
                "{}/api/sources/cascade",
                node_base_url.trim_end_matches('/')
            ))
            .json(&serde_json::json!({
                "id": id,
                "origin_url": origin_url,
                "token": token,
                "relay_node_id": relay_node_id,
            }));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("cascade source request failed: {e}"))?;

        match resp.status() {
            s if s.is_success() => Ok(CascadeSeedOutcome::Created),
            reqwest::StatusCode::CONFLICT => Ok(CascadeSeedOutcome::AlreadyExists),
            reqwest::StatusCode::UNAUTHORIZED => Ok(CascadeSeedOutcome::Unauthorized),
            status => {
                let text = resp.text().await.unwrap_or_default();
                Err(format!("cascade source rejected: {status}: {text}"))
            }
        }
    }

    /// M3: push a freshly minted cascade token into an already-registered `CascadeSource`
    /// on a relay (`POST /api/sources/{id}/cascade-token`), for the pool-sync loop's
    /// `AlreadyExists` branch — the source is already there, but its ORIGINAL token
    /// (pinned at seed time, `CASCADE_TOKEN_TTL` = 120 s) may be stale by the time the
    /// relay next needs to reconnect to the origin. Server-role auth, same as
    /// [`Self::add_cascade_source`].
    pub async fn update_cascade_token(
        &self,
        node_base_url: &str,
        id: &str,
        token: &str,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!(
                "{}/api/sources/{}/cascade-token",
                node_base_url.trim_end_matches('/'),
                id
            ))
            .json(&serde_json::json!({ "token": token }));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("cascade token update request failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("cascade token update rejected: {status}: {text}"));
        }
        Ok(())
    }

    /// Remove a source. 404 (nothing to remove) is success; any other non-2xx — e.g. a 401
    /// from a mismatched auth secret — is an error.
    pub async fn remove_source(&self, id: &str) -> Result<(), String> {
        let req = self.http
            .delete(format!("{}/api/sources/{}", self.base_url, id));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() && status.as_u16() != 404 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch remove_source error {status}: {text}"));
        }
        Ok(())
    }

    /// Remove a programme source that is only leaving this node while the broadcast goes
    /// on, telling its viewers there to move instead of "ended" (mm-switch
    /// `RemoveSourceMovingViewers`): an app that understands it rejoins at once and is
    /// placed again. Same result contract as [`Self::remove_source`]. A switch build
    /// without it ignores the query and removes the source the plain way.
    pub async fn remove_source_moving_viewers(&self, id: &str, reason: &str) -> Result<(), String> {
        let req = self
            .http
            .delete(format!("{}/api/sources/{}", self.base_url, id))
            .query(&[("viewers", "move"), ("reason", reason)]);
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() && status.as_u16() != 404 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch remove_source error {status}: {text}"));
        }
        Ok(())
    }

    /// Pause a programme source. `Ok(false)` when the switch has no such source (404);
    /// any other non-2xx — including 400 for a non-programme source — is an error.
    pub async fn pause_source(&self, id: &str) -> Result<bool, String> {
        let req = self
            .http
            .post(format!("{}/api/sources/{}/pause", self.base_url, id));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch pause request failed: {e}"))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(false);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch pause_source error {status}: {text}"));
        }
        Ok(true)
    }

    /// Move every viewer of a programme off this switch (relay drain or
    /// node failure, TWITCH-68). Returns how many viewers were moved;
    /// `Ok(0)` also when the switch has no such source (404) — a node being
    /// drained may legitimately not carry the programme.
    pub async fn move_source(&self, id: &str, reason: &str) -> Result<usize, String> {
        let req = self
            .http
            .post(format!("{}/api/sources/{}/move", self.base_url, id))
            .json(&serde_json::json!({ "reason": reason }));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch move request failed: {e}"))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(0);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch move_source error {status}: {text}"));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("switch move reply not JSON: {e}"))?;
        Ok(body.get("moved").and_then(|v| v.as_u64()).unwrap_or(0) as usize)
    }

    /// Switch a viewer to a different source.
    pub async fn switch_viewer(
        &self,
        viewer_id: &str,
        source_id: &str,
    ) -> Result<(), SwitchViewerError> {
        let req = self
            .http
            .post(format!("{}/api/switch", self.base_url))
            .json(&serde_json::json!({
                "viewer_id": viewer_id,
                "source_id": source_id,
            }));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| SwitchViewerError::Other(format!("switch request failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let msg = format!("switch error {status}: {text}");
            // mm-switch answers 404 to an unknown viewer and an unknown source alike;
            // only `handleSwitch`'s body tells them apart.
            let viewer_gone =
                status == reqwest::StatusCode::NOT_FOUND && text.starts_with("viewer ");
            return Err(if viewer_gone {
                SwitchViewerError::ViewerNotFound(msg)
            } else {
                SwitchViewerError::Other(msg)
            });
        }
        Ok(())
    }

    /// Start (or resume) a recording for a webrtc-source. mm-switch
    /// taps the source's RTP fan-out and writes a single .webm file.
    /// Pause/resume: re-call this method while the source has an
    /// existing paused recording — the file handle stays open and the
    /// timeline collapses out the gap. `recording_id` is the file name.
    ///
    /// `Ok` means that `recording_id`, and no other recording, is being written now.
    ///
    /// `captions` carries the streamer's effective opt-in (override wins,
    /// else the creator default), computed by mm-core which owns both.
    /// mm-switch attaches its live-captions tap only on an explicit true.
    pub async fn record_start_or_resume(
        &self,
        source_id: &str,
        recording_id: &str,
        captions: bool,
    ) -> Result<RecordingFile, RecordStartError> {
        let req = self.http.post(format!(
            "{}/api/sources/{}/record",
            self.base_url, source_id
        )).json(&serde_json::json!({"recording_id": recording_id, "captions": captions}));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| RecordStartError::NoAnswer(format!("switch record request failed: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| RecordStartError::NoAnswer(format!("switch record answer unread: {e}")))?;
        let answer: RecordAnswer = serde_json::from_str(&text).unwrap_or_default();
        if status.is_success() {
            return answer.started(recording_id);
        }
        let msg = format!("switch record_start error {status}: {text}");
        Err(match status.as_u16() {
            404 => RecordStartError::SourceNotFound(msg),
            409 => answer.conflict(recording_id, msg),
            422 if answer.error.as_deref() == Some("b_frames") => RecordStartError::BFrames(msg),
            422 => RecordStartError::UnsupportedCodec(msg),
            _ => RecordStartError::Other(msg),
        })
    }

    /// Pause an active recording — the file stays open, packets are
    /// dropped until record_start_or_resume is called again. Use
    /// `record_finalise` for the final close-and-flush.
    pub async fn record_pause(&self, source_id: &str) -> Result<(), String> {
        let req = self
            .http
            .delete(format!("{}/api/sources/{}/record", self.base_url, source_id));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch record pause request failed: {e}"))?;
        let status = resp.status();
        // 404 means no active recording — idempotent.
        if !status.is_success() && status.as_u16() != 404 {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch record_pause error {status}: {text}"));
        }
        Ok(())
    }

    /// Finalise an active recording — closes the trailer, flushes the
    /// file, drops the recorder. Says whether the recording failed, and
    /// which live VTT the switch rendered, if any.
    ///
    /// With a `recording_id` only that recording is closed, and another one goes on. An older
    /// mm-switch closes whatever runs, so name one only when it is the one that should be
    /// running. `None`, at the end of a stream: whatever runs.
    pub async fn record_finalise(
        &self,
        source_id: &str,
        recording_id: Option<&str>,
    ) -> Result<FinalisedRecording, String> {
        let mut req = self
            .http
            .post(format!(
                "{}/api/sources/{}/record/finalise",
                self.base_url, source_id
            ));
        if let Some(id) = recording_id {
            req = req.json(&serde_json::json!({ "recording_id": id }));
        }
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch record finalise request failed: {e}"))?;
        let status = resp.status();
        // 404, or 409 because another recording runs = nothing to finalise; idempotent.
        if status.as_u16() == 404 || (status.as_u16() == 409 && recording_id.is_some()) {
            return Ok(FinalisedRecording::default());
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch record_finalise error {status}: {text}"));
        }
        resp.json()
            .await
            .map_err(|e| format!("switch record_finalise decode failed: {e}"))
    }

    /// Push a mid-stream captions consent change to a live source.
    /// Best-effort: the stored consent rides the next record-start anyway,
    /// so callers log and continue on error.
    pub async fn set_source_captions(
        &self,
        source_id: &str,
        on: bool,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!(
                "{}/api/sources/{}/captions",
                self.base_url, source_id
            ))
            .json(&serde_json::json!({"on": on}));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch captions push failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("switch set_source_captions error {status}: {text}"));
        }
        Ok(())
    }

    /// Poll the MP4 transcode state for a finalised recording, plus the
    /// finalised file size + playback duration when mm-switch knows them
    /// (so mm-core can persist size_bytes / duration_ms).
    pub async fn record_mp4_status(
        &self,
        recording_id: &str,
    ) -> Result<RecordMp4Status, String> {
        let req = self.http.get(format!(
            "{}/api/recordings/{}/mp4",
            self.base_url, recording_id
        ));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch mp4 status request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("switch mp4_status error {}", resp.status()));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("switch mp4_status decode failed: {e}"))?;
        Ok(RecordMp4Status {
            status: v
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("unknown")
                .to_string(),
            size_bytes: v.get("size_bytes").and_then(|n| n.as_i64()),
            duration_ms: v.get("duration_ms").and_then(|n| n.as_i64()),
        })
    }

    /// Ask for the MP4 of a finished recording, and for its picture, size and duration: what a
    /// restart of mm-switch cut off. Follow it with [`Self::record_mp4_status`].
    pub async fn convert_to_mp4(&self, recording_id: &str) -> Result<ConversionAnswer, String> {
        let req = self.http.post(format!("{}/api/recordings/{recording_id}/mp4", self.base_url));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch mp4 request failed: {e}"))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(ConversionAnswer::Accepted);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            // A build without the route answers 404 or 405 with a text of its own.
            let text = resp.text().await.map_err(|e| format!("switch mp4 answer unread: {e}"))?;
            let answer: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            return Ok(match answer["error"].as_str() {
                Some("no_recording") => ConversionAnswer::NoRecording,
                _ => ConversionAnswer::Unsupported,
            });
        }
        Ok(match status {
            reqwest::StatusCode::METHOD_NOT_ALLOWED => ConversionAnswer::Unsupported,
            _ => ConversionAnswer::NotNow { status: status.as_u16() },
        })
    }

    /// Delete every file of a recording. Only [`RecordingDeletion::Deleted`] means they are
    /// gone: a build without this route answers 404.
    pub async fn delete_recording(&self, recording_id: &str) -> Result<RecordingDeletion, String> {
        let req = self.http.delete(format!("{}/api/recordings/{recording_id}", self.base_url));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch delete recording request failed: {e}"))?;
        if resp.status() != reqwest::StatusCode::OK {
            return Ok(RecordingDeletion::Refused { status: resp.status().as_u16() });
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("switch delete recording decode failed: {e}"))?;
        Ok(RecordingDeletion::Deleted { files: v["deleted"].as_u64().unwrap_or(0) })
    }

    /// List all sources. An error unless the switch answers 2xx with a `sources` list.
    pub async fn list_sources(&self) -> Result<Vec<SwitchSource>, String> {
        self.get_list("/api/sources", "sources").await
    }

    /// Cumulative per-stream egress, for the billing meter (FR-302a/b).
    ///
    /// Server-role, because this is billing data: per-stream byte totals reveal a
    /// broadcaster's audience size to anyone who can read them.
    ///
    /// **Two readings may only be subtracted when their `epoch` matches.** A
    /// different epoch means the node's process restarted and its in-memory counters
    /// went to zero — subtracting across that yields either a negative number or a
    /// spurious total. `mm_fleet::metering` enforces the rule; this method only
    /// carries the field.
    pub async fn egress(&self) -> Result<SwitchEgress, String> {
        let req = self.http.get(format!("{}/api/egress", self.base_url));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("egress request failed: {e}"))?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("egress rejected: {status}: {text}"));
        }
        // NOT `unwrap_or_default()`. An unparseable body here would become an empty
        // source list, which reads as "this node delivered nothing" — silently
        // unbilled revenue, which is the exact failure §17.2 names.
        serde_json::from_str(&text).map_err(|e| format!("egress parse error: {e}"))
    }

    /// List all viewers. An error unless the switch answers 2xx with a `viewers` list.
    pub async fn list_viewers(&self) -> Result<Vec<SwitchViewer>, String> {
        self.get_list("/api/viewers", "viewers").await
    }

    /// GET a `{key: [...]}` list. A non-2xx or a body without `key` is an error, never an
    /// empty list (a 401 is not "nobody is watching"); JSON `null` is an empty list.
    async fn get_list<T: serde::de::DeserializeOwned>(&self, path: &str, key: &str) -> Result<Vec<T>, String> {
        let req = self.http.get(format!("{}{path}", self.base_url));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("switch {path} answered {status}"));
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| format!("switch {path} body: {e}"))?;
        match body.get(key) {
            None => Err(format!("switch {path}: no `{key}` in the response")),
            Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(list) => serde_json::from_value(list.clone()).map_err(|e| format!("switch {path}: {e}")),
        }
    }

    /// `GET /health` with its body: an error unless the switch answers 2xx with JSON.
    pub async fn health_detail(&self) -> Result<SwitchHealth, String> {
        let req = self.http.get(format!("{}/health", self.base_url));
        let resp = self
            .apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch health failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("switch /health answered {status}"));
        }
        resp.json::<SwitchHealth>()
            .await
            .map_err(|e| format!("switch /health body: {e}"))
    }

    /// Create a relay: subscribes to a source and publishes into a LiveKit room.
    /// Viewers connect to the relay room via standard LiveKit SDK.
    pub async fn create_relay(
        &self,
        id: &str,
        source_id: &str,
        lk_url: &str,
        api_key: &str,
        api_secret: &str,
        room_name: &str,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!("{}/api/relay/create", self.base_url))
            .json(&serde_json::json!({
                "id": id,
                "source_id": source_id,
                "url": lk_url,
                "api_key": api_key,
                "api_secret": api_secret,
                "room_name": room_name,
                "identity": "mm-relay",
            }));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("relay create failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("relay error {status}: {text}"));
        }
        Ok(())
    }

    /// Switch what a relay is forwarding.
    pub async fn switch_relay(
        &self,
        relay_id: &str,
        source_id: &str,
    ) -> Result<(), String> {
        let req = self
            .http
            .post(format!("{}/api/relay/switch", self.base_url))
            .json(&serde_json::json!({
                "relay_id": relay_id,
                "source_id": source_id,
            }));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("relay switch failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("relay switch error {status}: {text}"));
        }
        Ok(())
    }

    /// Delete a relay.
    pub async fn delete_relay(&self, id: &str) -> Result<(), String> {
        let req = self.http
            .delete(format!("{}/api/relay/{}", self.base_url, id));
        self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("relay delete failed: {e}"))?;
        Ok(())
    }

    /// Health check.
    pub async fn health(&self) -> Result<bool, String> {
        let req = self
            .http
            .get(format!("{}/health", self.base_url));
        let resp = self.apply_auth(req)
            .send_timed(crate::http::DEP_SWITCH)
            .await
            .map_err(|e| format!("switch health failed: {e}"))?;
        Ok(resp.status().is_success())
    }
}

/// mm-switch source id of a broadcast's programme. A string contract: mm-core registers
/// it, clients receive it as `switch_source_id`, and recording rows embed it
/// (`mm-switch:{source}`).
pub fn switch_source_id(stream_id: &str) -> String {
    format!("stream-{stream_id}")
}

/// Every viewer id of one broadcast starts with this (see [`switch_viewer_id`]). Stream
/// ids are UUIDv4, so one broadcast's prefix is never a prefix of another's ids.
pub fn switch_viewer_prefix(stream_id: &str) -> String {
    format!("viewer-{stream_id}-")
}

/// The viewer id mm-core assigns in `/join` and targets for ad switches. The SDKs use it
/// verbatim, so changing it breaks ad switching for every app already in the stores.
pub fn switch_viewer_id(stream_id: &str, user_id: &str) -> String {
    format!(
        "{}{}",
        switch_viewer_prefix(stream_id),
        user_id.replace([':', '@', '!'], "-")
    )
}

/// Every viewer id of a TV somebody has approved for a broadcast starts with this. No person's id
/// does: what follows the broadcast's prefix is made from a name, and begins with a dash (`@`) or
/// with `guest-`.
pub fn tv_viewer_prefix(stream_id: &str) -> String {
    format!("{}tv-", switch_viewer_prefix(stream_id))
}

/// Whether a session a switch lists among its viewers is a relay node pulling a stream
/// from it rather than a person. mm-switch's cascade source registers on the switch it
/// feeds from as `cascade-{source id}-{relay node id}` (see `services/mm-switch/auth.go`),
/// through the same viewer path a person uses, so `GET /api/viewers` lists both. Every
/// viewer count leaves these out: a relay is a connection between switches, not
/// audience.
pub fn is_cascade_session(viewer_id: &str) -> bool {
    viewer_id.starts_with("cascade-")
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn viewer_id_keeps_the_format_the_shipped_apps_receive() {
        // Pinned: /join has handed this exact shape to the store apps since launch.
        assert_eq!(
            switch_viewer_id("3f2a1c9e-0000-4000-8000-00000000000a", "@alice:example.org"),
            "viewer-3f2a1c9e-0000-4000-8000-00000000000a--alice-example.org"
        );
        assert_eq!(switch_viewer_id("s", "@a!b:c"), "viewer-s--a-b-c");
    }

    #[test]
    fn no_person_has_the_viewer_id_of_a_tv() {
        assert_eq!(tv_viewer_prefix("s"), "viewer-s-tv-");
        for person in ["@tv-fan:hs", "@tv:tv", "@-tv-:hs", "guest:tv-1:2"] {
            let id = switch_viewer_id("s", person);
            assert!(!id.starts_with(&tv_viewer_prefix("s")), "{id}");
        }
    }

    #[test]
    fn a_relay_cascade_session_is_told_apart_from_a_viewer() {
        assert!(is_cascade_session("cascade-stream-b1-lease-1-0"));
        assert!(!is_cascade_session(&switch_viewer_id(
            "b1",
            "@alice:example.org"
        )));
        // A user id that merely contains the word is still a person.
        assert!(!is_cascade_session(&switch_viewer_id(
            "b1",
            "@cascade-:example.org"
        )));
    }

    #[test]
    fn a_viewer_id_starts_with_its_own_broadcast_prefix_only() {
        let a = "3f2a1c9e-0000-4000-8000-00000000000a";
        let b = "3f2a1c9e-0000-4000-8000-00000000000b";
        let v = switch_viewer_id(a, "@bob:hs.example");
        assert!(v.starts_with(&switch_viewer_prefix(a)));
        assert!(!v.starts_with(&switch_viewer_prefix(b)));
    }

    #[test]
    fn source_id_is_stream_dash_id() {
        assert_eq!(switch_source_id("abc"), "stream-abc");
    }
}

#[cfg(test)]
mod file_source_tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn keys(body: &serde_json::Value) -> Vec<&str> {
        let mut k: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        k.sort_unstable();
        k
    }

    #[test]
    fn a_known_file_is_sent_with_its_hash_and_size() {
        let integrity = FileIntegrity::new(SHA, 6_000_000).unwrap();
        let body = file_source_body(
            "ad-1",
            "http://mm-web/_mm/ads/x.webm",
            false,
            Some(&integrity),
        );
        assert_eq!(keys(&body), ["bytes", "id", "loop", "path", "sha256"]);
        assert_eq!(
            body,
            serde_json::json!({
                "id": "ad-1",
                "path": "http://mm-web/_mm/ads/x.webm",
                "loop": false,
                "sha256": SHA,
                "bytes": 6_000_000,
            })
        );
        assert!(body["bytes"].is_u64(), "the size is a JSON integer: {body}");
    }

    #[test]
    fn an_unknown_file_is_sent_with_the_three_old_keys_only() {
        let body = file_source_body("ad-1", "http://mm-web/_mm/ads/x.webm", true, None);
        assert_eq!(keys(&body), ["id", "loop", "path"]);
        assert_eq!(
            body,
            serde_json::json!({ "id": "ad-1", "path": "http://mm-web/_mm/ads/x.webm", "loop": true })
        );
    }

    #[test]
    fn only_a_well_formed_hash_and_a_positive_size_make_an_integrity() {
        assert!(FileIntegrity::new(SHA, 1).is_some());
        let got = FileIntegrity::new(SHA, 42).unwrap();
        assert_eq!((got.sha256(), got.bytes()), (SHA, 42));
        for bad in [
            "",
            &SHA[1..],                  // 63
            &format!("{SHA}0"),         // 65
            &SHA.to_uppercase(),        // upper case
            &format!("{}g", &SHA[1..]), // not hex
            &format!(" {}", &SHA[1..]),
        ] {
            assert!(FileIntegrity::new(bad, 42).is_none(), "{bad:?}");
        }
        assert!(
            FileIntegrity::new(SHA, 0).is_none(),
            "an empty file is not an ad"
        );
        assert!(FileIntegrity::new(SHA, -1).is_none());
    }
}

#[cfg(test)]
mod cascade_token_tests {
    use super::*;

    /// Fixed secret/broadcast/relay/timestamp shared byte-for-byte with Go's
    /// `TestCascadeTokenValid` (services/mm-switch/auth_cascade_test.go). If either side's
    /// claim format or HMAC construction drifts, this exact string stops matching and the
    /// test fails — cross-language compatibility proven by a shared fixture, not hope.
    const FIXTURE_SECRET: &str = "test-secret";
    const FIXTURE_BROADCAST_ID: &str = "broadcast-abc";
    const FIXTURE_RELAY_NODE_ID: &str = "relay-1";
    const FIXTURE_NOW_UNIX: u64 = 1_700_000_000;
    const FIXTURE_TTL_SECS: u64 = 300;
    const FIXTURE_EXPECTED_TOKEN: &str = "cascade:broadcast-abc:relay-1:1700000300.3949d0a0c51268ae143e46f8d4d4c88233736f72abf6a191c9bf73053350c475";

    fn fixture_now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(FIXTURE_NOW_UNIX)
    }

    #[test]
    fn mint_cascade_token_roundtrip() {
        let token = mint_cascade_token(
            FIXTURE_SECRET,
            FIXTURE_BROADCAST_ID,
            FIXTURE_RELAY_NODE_ID,
            Duration::from_secs(FIXTURE_TTL_SECS),
            fixture_now(),
        );

        // Byte-for-byte: this is the exact string Go's TestCascadeTokenValid feeds into
        // validateCascadeToken and expects to accept.
        assert_eq!(token, FIXTURE_EXPECTED_TOKEN);

        // Shape sanity: claim then signature, dot-separated into exactly two parts (not
        // three, unlike an ordinary switch_auth token).
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].starts_with("cascade:"));
        assert_eq!(parts[0], format!(
            "cascade:{FIXTURE_BROADCAST_ID}:{FIXTURE_RELAY_NODE_ID}:{}",
            FIXTURE_NOW_UNIX + FIXTURE_TTL_SECS
        ));
    }

    #[test]
    fn different_broadcasts_or_relays_mint_different_tokens() {
        let a = mint_cascade_token(FIXTURE_SECRET, "broadcast-a", FIXTURE_RELAY_NODE_ID, Duration::from_secs(FIXTURE_TTL_SECS), fixture_now());
        let b = mint_cascade_token(FIXTURE_SECRET, "broadcast-b", FIXTURE_RELAY_NODE_ID, Duration::from_secs(FIXTURE_TTL_SECS), fixture_now());
        let c = mint_cascade_token(FIXTURE_SECRET, "broadcast-a", "relay-2", Duration::from_secs(FIXTURE_TTL_SECS), fixture_now());
        assert_ne!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn expired_token_has_past_exp() {
        // ttl = 0 means exp == now; a consumer checking `now > exp` must treat this instant
        // as still valid and the next second as expired. Assert the claim actually encodes
        // `now`, not `now - 1` or some other off-by-one, so that boundary holds on both
        // sides of the HMAC.
        let now = fixture_now();
        let token = mint_cascade_token(FIXTURE_SECRET, FIXTURE_BROADCAST_ID, FIXTURE_RELAY_NODE_ID, Duration::from_secs(0), now);
        let claim = token.split('.').next().unwrap();
        let exp_str = claim.rsplit(':').next().unwrap();
        let exp: u64 = exp_str.parse().expect("exp must be numeric");
        assert_eq!(exp, FIXTURE_NOW_UNIX);

        // A token minted with a timestamp already in the past is, by construction, already
        // expired — no separate "is it expired" helper needed on the mint side; validation
        // owns that decision (Go's validateCascadeToken, mirrored by a future Rust check if
        // mm-core ever needs to pre-validate its own mint).
        let past = UNIX_EPOCH + Duration::from_secs(FIXTURE_NOW_UNIX - 1000);
        let past_token = mint_cascade_token(FIXTURE_SECRET, FIXTURE_BROADCAST_ID, FIXTURE_RELAY_NODE_ID, Duration::from_secs(10), past);
        let past_claim = past_token.split('.').next().unwrap();
        let past_exp: u64 = past_claim.rsplit(':').next().unwrap().parse().unwrap();
        assert!(past_exp < FIXTURE_NOW_UNIX);
    }
}
