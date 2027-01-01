use mm_core::http::SendTimed;
use mm_core::ssrf::{error_chain, read_capped};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

use crate::federation::{FederationResolver, MAX_BODY_BYTES};

/// A Matrix homeserver HTTP client.
///
/// Handles authenticated requests to the homeserver using the appservice
/// `as_token` for bot actions and OpenID validation for user auth.
#[derive(Clone)]
pub struct HomeserverClient {
    http: reqwest::Client,
    homeserver_url: String,
    as_token: String,
    bot_user_id: String,
    /// Server discovery for federated OpenID validation.
    federation: Arc<FederationResolver>,
}

/// One page of this homeserver's public room directory.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PublicRoomsPage {
    /// Required by the Matrix spec: a body without it is an error, not an empty directory.
    pub chunk: Vec<PublicRoom>,
    #[serde(default)]
    pub next_batch: Option<String>,
}

/// A directory entry; unknown fields are ignored.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PublicRoom {
    pub room_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub join_rule: Option<String>,
}

/// Response from `/_matrix/client/v3/account/whoami`.
#[derive(Debug, Deserialize)]
pub struct WhoamiResponse {
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
}

/// Response from `/_matrix/federation/v1/openid/userinfo`.
#[derive(Debug, Deserialize)]
pub struct OpenIdUserInfo {
    pub sub: String,
}

/// Response containing an event_id.
#[derive(Debug, Deserialize)]
struct EventIdResponse {
    event_id: String,
}

/// A Matrix room message to send.
#[derive(Debug, Serialize)]
pub struct MessageRequest {
    pub msgtype: String,
    pub body: String,
}

/// Power levels state event content (partial -- only the fields we need).
#[derive(Debug, Clone, Deserialize)]
pub struct PowerLevelsContent {
    #[serde(default, deserialize_with = "level_map")]
    pub users: std::collections::HashMap<String, i64>,
    #[serde(default, deserialize_with = "level_map")]
    pub events: std::collections::HashMap<String, i64>,
    #[serde(
        default = "default_state_default",
        deserialize_with = "level_state_default"
    )]
    pub state_default: i64,
    #[serde(
        default = "default_events_default",
        deserialize_with = "level_events_default"
    )]
    pub events_default: i64,
    #[serde(default, deserialize_with = "level_users_default")]
    pub users_default: i64,
    /// To delete what somebody else has sent.
    #[serde(default = "default_redact", deserialize_with = "level_redact")]
    pub redact: i64,
}

/// A level as Synapse reads it: an integer, a number whose fraction is cut off
/// (rooms before v6) or an integer string (rooms before v10).
fn read_level(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        // `as` cuts towards zero, and gives the nearest end for a number out of range.
        .or_else(|| value.as_f64().map(|f| f as i64))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Whether power levels `content` hold a level that cannot be read among those that decide
/// what `user_id` may do with the room's settings: the user's own, else `users_default`,
/// and `state_default`. [`PowerLevelsContent`] has a default in its place, so a caller that
/// must not guess asks here first. `null` is no level.
pub fn has_unreadable_level(content: &serde_json::Value, user_id: &str) -> bool {
    let users = &content["users"];
    let own = match &users[user_id] {
        serde_json::Value::Null => &content["users_default"],
        listed => listed,
    };
    !(users.is_null() || users.is_object())
        || [own, &content["state_default"]]
            .into_iter()
            .any(|level| !level.is_null() && read_level(level).is_none())
}

/// One numeric level; anything [`read_level`] does not know gives `default`.
fn lenient_level<'de, D: serde::Deserializer<'de>>(d: D, default: i64) -> Result<i64, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(value.as_ref().and_then(read_level).unwrap_or(default))
}

fn level_state_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    lenient_level(d, default_state_default())
}

fn level_events_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    lenient_level(d, default_events_default())
}

fn level_users_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    lenient_level(d, 0)
}

fn level_redact<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    lenient_level(d, default_redact())
}

/// A `users`/`events` map of levels; entries [`read_level`] does not know are
/// dropped.
fn level_map<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<std::collections::HashMap<String, i64>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    let Some(serde_json::Value::Object(map)) = value else {
        return Ok(Default::default());
    };
    Ok(map
        .into_iter()
        .filter_map(|(k, v)| Some((k, read_level(&v)?)))
        .collect())
}

fn default_state_default() -> i64 {
    50
}

fn default_events_default() -> i64 {
    0
}

fn default_redact() -> i64 {
    50
}

/// What everybody may know of somebody ([`HomeserverClient::get_profile`]).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PublicProfile {
    #[serde(default)]
    pub displayname: Option<String>,
    /// `mxc://…`
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// A room's power levels together with its privileged creators.
///
/// From room version 12 (MSC4289) the room's creators -- the sender of
/// `m.room.create` plus its `additional_creators` -- outrank every power
/// level and are never listed in `m.room.power_levels`. Anything asking
/// "what level does this user have here?" must go through
/// [`RoomPower::level_of`], not `levels.users`.
#[derive(Debug, Clone)]
pub struct RoomPower {
    pub levels: PowerLevelsContent,
    /// Empty before room version 12.
    pub privileged_creators: Vec<String>,
}

impl RoomPower {
    /// Build from the raw `m.room.power_levels` content and the whole
    /// `m.room.create` event.
    pub fn from_raw(
        power_levels: &serde_json::Value,
        create: &serde_json::Value,
    ) -> Result<RoomPower, serde_json::Error> {
        Ok(RoomPower {
            levels: serde_json::from_value(power_levels.clone())?,
            privileged_creators: privileged_creators(create),
        })
    }

    /// Whether `user_id` may send state of `event_type`: its own level in
    /// `events`, else `state_default`; a room-v12 creator always may.
    pub fn can_send_state(&self, user_id: &str, event_type: &str) -> bool {
        self.level_of(user_id)
            >= self
                .levels
                .events
                .get(event_type)
                .copied()
                .unwrap_or(self.levels.state_default)
    }

    /// Whether `user_id` may delete what others have sent: it takes the level `redact`, and the
    /// one for sending `m.room.redaction`.
    pub fn can_redact(&self, user_id: &str) -> bool {
        let sending = self.levels.events.get("m.room.redaction").unwrap_or(&self.levels.events_default);
        self.level_of(user_id) >= self.levels.redact.max(*sending)
    }

    /// The user's effective power level: `i64::MAX` for a privileged
    /// creator, else their listed level, else `users_default`.
    pub fn level_of(&self, user_id: &str) -> i64 {
        if self.privileged_creators.iter().any(|c| c == user_id) {
            return i64::MAX;
        }
        self.levels
            .users
            .get(user_id)
            .copied()
            .unwrap_or(self.levels.users_default)
    }

    /// Users at power level 100 or above: the privileged creators plus the
    /// users listed at 100+. Sorted, no duplicates. `users_default` never
    /// counts, so a room cannot make every member a creator.
    pub fn creators(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .levels
            .users
            .iter()
            .filter(|(_, lvl)| **lvl >= 100)
            .map(|(u, _)| u.clone())
            .chain(self.privileged_creators.iter().cloned())
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Whether a room version gives its creators unlimited power (MSC4289):
/// numeric versions 12 and later, and the `org.matrix.hydra.11` preview.
/// Unknown custom versions are assumed not to.
fn room_version_privileges_creators(version: &str) -> bool {
    version == "org.matrix.hydra.11" || version.parse::<u32>().is_ok_and(|v| v >= 12)
}

/// The privileged creators named by a room's `m.room.create` event: its
/// sender plus `content.additional_creators`, sorted and without
/// duplicates; empty before room version 12. Accepts the whole event or,
/// from a homeserver that ignores `format=event`, the bare content (whose
/// sender is then unknown).
pub fn privileged_creators(create: &serde_json::Value) -> Vec<String> {
    let content = create.get("content").unwrap_or(create);
    // A create event without `room_version` is version 1.
    let version = content
        .get("room_version")
        .and_then(|v| v.as_str())
        .unwrap_or("1");
    if !room_version_privileges_creators(version) {
        return Vec::new();
    }
    let mut out: Vec<String> = create
        .get("sender")
        .and_then(|s| s.as_str())
        .into_iter()
        .chain(
            content
                .get("additional_creators")
                .and_then(|a| a.as_array())
                .into_iter()
                .flatten()
                .filter_map(|u| u.as_str()),
        )
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Check whether an IP address is private, reserved, or otherwise not
/// suitable for outbound federation requests (SSRF prevention).
///
/// The policy lives in [`mm_core::ssrf::ip_is_forbidden`], shared with
/// mm-fleet: loopback, private (RFC 1918), link-local (169.254.x -- includes
/// the AWS metadata endpoint), 0.x, multicast, reserved (240.x and up), CGN
/// (100.64-127.x), IPv6 loopback/unspecified/unique-local/link-local/
/// site-local/multicast, and IPv6 forms that carry one of those IPv4 addresses
/// (mapped, compatible, translated, NAT64, 6to4, ISATAP).
pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    mm_core::ssrf::ip_is_forbidden(ip)
}

/// Whether `user_id` is exactly `@localpart:{server_name}`.
///
/// Stricter than "ends with `:{server_name}`": a localpart cannot contain
/// `:`, so `@admin:victim.org:evil.org` -- which does end with `:evil.org` --
/// is refused rather than accepted as a user of `evil.org`.
fn is_user_on_server(user_id: &str, server_name: &str) -> bool {
    user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(localpart, server)| !localpart.is_empty() && server == server_name)
}

impl HomeserverClient {
    /// Create a new homeserver client.
    ///
    /// `bot_user_id` is the fully-qualified MXID of the appservice bot
    /// (e.g. `@mmbot:localhost`). It is used as the `user_id` query parameter
    /// for appservice impersonation on mutating requests.
    pub fn new(homeserver_url: String, as_token: String, bot_user_id: String) -> Self {
        Self {
            http: mm_core::http::shared().clone(),
            homeserver_url: homeserver_url.trim_end_matches('/').to_string(),
            as_token,
            bot_user_id,
            federation: FederationResolver::shared(),
        }
    }

    /// Return the bot's fully-qualified Matrix user ID.
    pub fn bot_user_id(&self) -> &str {
        &self.bot_user_id
    }

    /// Return the configured homeserver URL.
    pub fn homeserver_url(&self) -> &str {
        &self.homeserver_url
    }

    /// `{homeserver}/_matrix/client/v3/{part}/{part}...`. Room ids, event types and state keys
    /// may hold any character, so every part is percent-encoded here, and nowhere else: the
    /// homeserver decodes once. An empty last part (an empty state key) keeps its slash.
    fn client_url(&self, parts: &[&str]) -> Result<String, mm_core::error::MMError> {
        self.url_below("v3", parts)
    }

    /// [`Self::client_url`] for another version of the API.
    fn url_below(&self, version: &str, parts: &[&str]) -> Result<String, mm_core::error::MMError> {
        let mut url = format!("{}/_matrix/client/{version}", self.homeserver_url);
        for part in parts {
            // The URL parser takes these two out of the path, encoded or not.
            if matches!(*part, "." | "..") {
                return Err(mm_core::error::MMError::api(
                    mm_core::error::ErrorCode::InvalidRequest,
                    format!("{part:?} cannot be a part of a Matrix address"),
                ));
            }
            url.push('/');
            url.push_str(&urlencoding::encode(part));
        }
        Ok(url)
    }

    // ---------------------------------------------------------------
    // whoami
    // ---------------------------------------------------------------

    /// Verify the appservice registration by calling whoami.
    ///
    /// `GET /_matrix/client/v3/account/whoami`
    pub async fn whoami(&self) -> Result<WhoamiResponse, mm_core::error::MMError> {
        let url = format!("{}/_matrix/client/v3/account/whoami", self.homeserver_url);
        debug!("GET {url}");

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("whoami failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "whoami returned {status}: {body}"
            )));
        }

        resp.json()
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("whoami parse failed: {e}")))
    }

    // ---------------------------------------------------------------
    // somebody's name and picture
    // ---------------------------------------------------------------

    /// The name and the picture somebody has chosen. `None` when there is no such person.
    ///
    /// `GET /_matrix/client/v3/profile/{user_id}`
    pub async fn get_profile(
        &self,
        user_id: &str,
    ) -> Result<Option<PublicProfile>, mm_core::error::MMError> {
        let url = self.client_url(&["profile", user_id])?;
        let failed = |e| mm_core::error::MMError::Homeserver(format!("get profile failed: {e}"));
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| failed(e.to_string()))?;
        match resp.status().as_u16() {
            404 => Ok(None),
            200 => resp.json().await.map(Some).map_err(|e| failed(e.to_string())),
            status => Err(failed(format!("status {status}"))),
        }
    }

    /// The picture `mxc` in small, as the homeserver has made it: never the file somebody has
    /// uploaded. `None` when there is none, or when it has more than `max_bytes`. What the bytes
    /// are is for the caller to look at.
    ///
    /// `GET /_matrix/client/v1/media/thumbnail/{server}/{media_id}`
    pub async fn small_picture(
        &self,
        mxc: &str,
        side: u32,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, mm_core::error::MMError> {
        let Some((server, media_id)) = mxc
            .strip_prefix("mxc://")
            .and_then(|rest| rest.split_once('/'))
            .filter(|(server, id)| !server.is_empty() && !id.is_empty() && !id.contains('/'))
        else {
            return Ok(None);
        };
        let url = self.url_below("v1", &["media", "thumbnail", server, media_id])?;
        let failed = |e: String| mm_core::error::MMError::Homeserver(format!("get picture failed: {e}"));
        let side = side.to_string();
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[
                ("user_id", self.bot_user_id.as_str()),
                ("width", &side),
                ("height", &side),
                ("method", "crop"),
            ])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| failed(e.to_string()))?;
        match resp.status().as_u16() {
            200 => {}
            // No such picture, or a file no small one can be made of.
            400 | 404 | 413 => return Ok(None),
            status => return Err(failed(format!("status {status}"))),
        }
        Ok(read_capped(resp, max_bytes).await.ok())
    }

    // ---------------------------------------------------------------
    // validate_openid
    // ---------------------------------------------------------------

    /// Validate a Matrix OpenID token against the homeserver.
    ///
    /// `GET /_matrix/federation/v1/openid/userinfo?access_token={token}`
    ///
    /// SECURITY: This always validates against our configured `homeserver_url`,
    /// NEVER against the `matrix_server_name` from the token payload. A
    /// malicious client could set `matrix_server_name` to their own server and
    /// forge arbitrary user IDs. By pinning to our homeserver we ensure the
    /// token was actually issued by the homeserver we trust.
    pub async fn validate_openid(
        &self,
        token: &str,
    ) -> Result<OpenIdUserInfo, mm_core::error::MMError> {
        let url = format!(
            "{}/_matrix/federation/v1/openid/userinfo",
            self.homeserver_url
        );
        debug!("GET {url} (openid validation)");

        let resp = self
            .http
            .get(&url)
            .query(&[("access_token", token)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("openid validation failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "openid returned {status}: {body}"
            )));
        }

        resp.json()
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("openid parse failed: {e}")))
    }

    // ---------------------------------------------------------------
    // validate_openid_federated
    // ---------------------------------------------------------------

    /// Validate an OpenID token against a foreign homeserver (federation).
    ///
    /// `GET /_matrix/federation/v1/openid/userinfo?access_token={token}` on
    /// the federation endpoint that Matrix server discovery finds for
    /// `server_name` (well-known delegation, SRV, or `:8448`; see
    /// [`crate::federation`]).
    ///
    /// Guard order:
    /// 1. SECURITY: the caller MUST check the federation allow/deny list on
    ///    `server_name` BEFORE calling this -- `server_name` is the token
    ///    payload's `matrix_server_name`, so this method makes requests
    ///    chosen by the client.
    /// 2. Every address discovery yields -- the `.well-known` host, a
    ///    delegated host, SRV targets -- is refused if private/reserved
    ///    (SSRF), and the userinfo request is pinned to the vetted addresses.
    /// 3. TLS must validate for the hostname discovery settled on (the
    ///    delegated host, never an SRV target).
    /// 4. The returned `sub` must be `@localpart:{server_name}` -- the name
    ///    the client claimed, not the host it delegated to -- so a foreign
    ///    homeserver cannot vouch for users of another server.
    ///
    /// The whole of it, discovery included, is bounded by `timeout_secs`.
    pub async fn validate_openid_federated(
        &self,
        access_token: &str,
        server_name: &str,
        timeout_secs: u64,
    ) -> Result<OpenIdUserInfo, mm_core::error::MMError> {
        let budget = Duration::from_secs(timeout_secs);
        tokio::time::timeout(
            budget,
            self.validate_openid_federated_within(access_token, server_name, budget),
        )
        .await
        .map_err(|_| {
            mm_core::error::MMError::Homeserver(format!(
                "federated openid validation for {server_name} timed out after {timeout_secs}s"
            ))
        })?
    }

    async fn validate_openid_federated_within(
        &self,
        access_token: &str,
        server_name: &str,
        budget: Duration,
    ) -> Result<OpenIdUserInfo, mm_core::error::MMError> {
        let target = self.federation.resolve(server_name, budget).await?;
        // Never log the URL: the token is in its query.
        debug!(%server_name, ?target, "federated openid validation");

        let resp = self
            .federation
            .get(&target, "/_matrix/federation/v1/openid/userinfo", budget)?
            .query(&[("access_token", access_token)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                // without_url: the URL carries the token, and this message
                // goes back to the client.
                mm_core::error::MMError::Homeserver(format!(
                    "federated openid validation: {}",
                    error_chain(&e.without_url())
                ))
            })?;

        let status = resp.status();
        let body = read_capped(resp, MAX_BODY_BYTES).await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("read openid response: {e}"))
        })?;
        if !status.is_success() {
            // The message reaches the client: keep a foreign body short.
            let body = String::from_utf8_lossy(&body);
            let body: String = body.chars().take(200).collect();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "foreign homeserver returned {status}: {body}"
            )));
        }

        let body: OpenIdUserInfo = serde_json::from_slice(&body).map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("parse openid response: {e}"))
        })?;

        if !is_user_on_server(&body.sub, server_name) {
            return Err(mm_core::error::MMError::api(
                mm_core::error::ErrorCode::Forbidden,
                format!("user_id {} does not match server {server_name}", body.sub),
            ));
        }

        Ok(body)
    }

    // ---------------------------------------------------------------
    // send_state_event
    // ---------------------------------------------------------------

    /// Send a state event to a room.
    ///
    /// `PUT /_matrix/client/v3/rooms/{room_id}/state/{event_type}/{state_key}`
    ///
    /// Uses appservice impersonation (`?user_id=`) so the event is sent as the
    /// bot user.
    pub async fn send_state_event<T: Serialize>(
        &self,
        room_id: &str,
        event_type: &str,
        state_key: &str,
        content: &T,
    ) -> Result<String, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", event_type, state_key])?;
        debug!("PUT {url}");

        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(content)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("send state event failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "send state event returned {status}: {body}"
            )));
        }

        let parsed: EventIdResponse = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("send state event parse failed: {e}"))
        })?;

        Ok(parsed.event_id)
    }

    // ---------------------------------------------------------------
    // send_message
    // ---------------------------------------------------------------

    /// Send a message to a room.
    ///
    /// `PUT /_matrix/client/v3/rooms/{room_id}/send/m.room.message/{txn_id}`
    ///
    /// A UUID v4 is used as the transaction ID for idempotent sends. Uses
    /// appservice impersonation so the message is sent as the bot user.
    pub async fn send_message(
        &self,
        room_id: &str,
        msgtype: &str,
        body: &str,
    ) -> Result<String, mm_core::error::MMError> {
        let txn_id = uuid::Uuid::new_v4().to_string();
        let url = self.client_url(&["rooms", room_id, "send", "m.room.message", &txn_id])?;
        debug!("PUT {url}");

        let msg = MessageRequest {
            msgtype: msgtype.to_string(),
            body: body.to_string(),
        };

        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(&msg)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("send message failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "send message returned {status}: {body_text}"
            )));
        }

        let parsed: EventIdResponse = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("send message parse failed: {e}"))
        })?;

        Ok(parsed.event_id)
    }

    /// Send a raw `m.room.message` with arbitrary content JSON.
    ///
    /// Used for events that need more than `msgtype` + `body` (e.g., `m.audio`
    /// recordings with `url`, `info`, and custom `com.matrixmedia.*` fields).
    pub async fn send_message_raw(
        &self,
        room_id: &str,
        content: &serde_json::Value,
    ) -> Result<String, mm_core::error::MMError> {
        let txn_id = uuid::Uuid::new_v4().to_string();
        let url = self.client_url(&["rooms", room_id, "send", "m.room.message", &txn_id])?;
        debug!("PUT {url}");

        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(content)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("send_message_raw failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "send_message_raw returned {status}: {body_text}"
            )));
        }

        let parsed: EventIdResponse = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("send_message_raw parse failed: {e}"))
        })?;

        Ok(parsed.event_id)
    }

    // ---------------------------------------------------------------
    // send_custom_event
    // ---------------------------------------------------------------

    /// Send a timeline event with an arbitrary event type.
    ///
    /// `PUT /_matrix/client/v3/rooms/{room_id}/send/{event_type}/{txn_id}`
    ///
    /// Used for custom MatrixMedia event types (e.g. `com.matrixmedia.donation`)
    /// that are not `m.room.message`. Uses appservice impersonation so the event
    /// is sent as the bot user.
    pub async fn send_custom_event(
        &self,
        room_id: &str,
        event_type: &str,
        content: &serde_json::Value,
    ) -> Result<String, mm_core::error::MMError> {
        let txn_id = uuid::Uuid::new_v4().to_string();
        let url = self.client_url(&["rooms", room_id, "send", event_type, &txn_id])?;
        debug!("PUT {url}");

        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(content)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("send_custom_event failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "send_custom_event returned {status}: {body_text}"
            )));
        }

        let parsed: EventIdResponse = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("send_custom_event parse failed: {e}"))
        })?;

        Ok(parsed.event_id)
    }

    /// Delete an event for everybody in the room, as the bot, which needs the right
    /// ([`RoomPower::can_redact`]). Everybody can read `reason`.
    ///
    /// `PUT /_matrix/client/v3/rooms/{room_id}/redact/{event_id}/{txn_id}`
    pub async fn redact_event(
        &self,
        room_id: &str,
        event_id: &str,
        reason: &str,
    ) -> Result<(), mm_core::error::MMError> {
        let txn_id = uuid::Uuid::new_v4().to_string();
        let url = self.client_url(&["rooms", room_id, "redact", event_id, &txn_id])?;
        let failed = |e: String| mm_core::error::MMError::Homeserver(format!("redact failed: {e}"));
        let resp = self
            .http
            .put(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(&serde_json::json!({ "reason": reason }))
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(failed(format!("{status}: {}", resp.text().await.unwrap_or_default())));
        }
        Ok(())
    }

    // ---------------------------------------------------------------
    // send_notice
    // ---------------------------------------------------------------

    /// Convenience wrapper around `send_message` with `msgtype: "m.notice"`.
    ///
    /// Used for bot responses and stream notifications. Notices are rendered
    /// differently from regular messages in most Matrix clients and are not
    /// expected to be replied to.
    pub async fn send_notice(
        &self,
        room_id: &str,
        text: &str,
    ) -> Result<String, mm_core::error::MMError> {
        self.send_message(room_id, "m.notice", text).await
    }

    // ---------------------------------------------------------------
    // join_room
    // ---------------------------------------------------------------

    /// Join a room as the bot user.
    ///
    /// `POST /_matrix/client/v3/join/{room_id}`
    ///
    /// Uses appservice impersonation so the join is performed as the bot user.
    pub async fn join_room(&self, room_id: &str) -> Result<(), mm_core::error::MMError> {
        let url = self.client_url(&["join", room_id])?;
        debug!("POST {url}");

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(&serde_json::json!({}))
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("join room failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "join room returned {status}: {body}"
            )));
        }

        Ok(())
    }

    // ---------------------------------------------------------------
    // Room lifecycle as the bot (follow rooms, V065)
    // ---------------------------------------------------------------

    /// Create a room as the bot user and return its room id.
    ///
    /// `POST /_matrix/client/v3/createRoom`
    ///
    /// `body` is the raw createRoom request (visibility, creation_content,
    /// initial_state, invite, power_level_content_override, ...), so the
    /// caller owns the room shape. Uses appservice impersonation so the
    /// bot is the room creator.
    pub async fn create_room(
        &self,
        body: &serde_json::Value,
    ) -> Result<String, mm_core::error::MMError> {
        let url = format!("{}/_matrix/client/v3/createRoom", self.homeserver_url);
        debug!("POST {url}");

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(body)
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("create room failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "create room returned {status}: {body}"
            )));
        }

        #[derive(serde::Deserialize)]
        struct CreateRoomResponse {
            room_id: String,
        }
        let parsed: CreateRoomResponse = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("create room parse failed: {e}"))
        })?;
        Ok(parsed.room_id)
    }

    /// Shared helper for the bot room-membership mutations below.
    async fn room_member_action(
        &self,
        room_id: &str,
        action: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, action])?;
        debug!("POST {url} ({action} {user_id})");

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(&serde_json::json!({ "user_id": user_id, "reason": reason }))
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("room {action} failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "room {action} returned {status}: {body}"
            )));
        }
        Ok(())
    }

    /// Invite a user to a room as the bot.
    /// `POST /_matrix/client/v3/rooms/{room_id}/invite`
    pub async fn invite_user(
        &self,
        room_id: &str,
        user_id: &str,
    ) -> Result<(), mm_core::error::MMError> {
        self.room_member_action(room_id, "invite", user_id, None).await
    }

    /// Kick a user from a room as the bot (bot needs sufficient power).
    /// `POST /_matrix/client/v3/rooms/{room_id}/kick`
    pub async fn kick_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), mm_core::error::MMError> {
        self.room_member_action(room_id, "kick", user_id, reason).await
    }

    /// Ban a user from a room as the bot (also drops any pending invite).
    /// `POST /_matrix/client/v3/rooms/{room_id}/ban`
    pub async fn ban_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), mm_core::error::MMError> {
        self.room_member_action(room_id, "ban", user_id, reason).await
    }

    /// Unban a user from a room as the bot.
    /// `POST /_matrix/client/v3/rooms/{room_id}/unban`
    pub async fn unban_user(
        &self,
        room_id: &str,
        user_id: &str,
    ) -> Result<(), mm_core::error::MMError> {
        self.room_member_action(room_id, "unban", user_id, None).await
    }

    // ---------------------------------------------------------------
    // get_power_levels
    // ---------------------------------------------------------------

    /// Fetch the `m.room.power_levels` state event for a room.
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/state/m.room.power_levels/`
    ///
    /// Returns the parsed power levels content which can be inspected to check
    /// whether the bot has sufficient power level (>= 50 for state events).
    pub async fn get_power_levels(
        &self,
        room_id: &str,
    ) -> Result<PowerLevelsContent, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", "m.room.power_levels", ""])?;
        debug!("GET {url}");

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("get power levels failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "get power levels returned {status}: {body}"
            )));
        }

        resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("get power levels parse failed: {e}"))
        })
    }

    /// A room's power levels plus its privileged creators (room version
    /// 12+, MSC4289), for deciding what level a user really has.
    ///
    /// Reads `m.room.power_levels` and the whole `m.room.create` event
    /// (`?format=event`, so its sender comes back too).
    pub async fn get_room_power(
        &self,
        room_id: &str,
    ) -> Result<RoomPower, mm_core::error::MMError> {
        let levels = self.get_power_levels(room_id).await?;
        let create = self.get_create_event(room_id).await?;
        Ok(RoomPower {
            levels,
            privileged_creators: privileged_creators(&create),
        })
    }

    /// Fetch the whole `m.room.create` event (`?format=event`, so its
    /// sender comes back too).
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/state/m.room.create/`
    pub async fn get_create_event(
        &self,
        room_id: &str,
    ) -> Result<serde_json::Value, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", "m.room.create", ""])?;
        debug!("GET {url}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", self.bot_user_id.as_str()), ("format", "event")])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("get create event failed: {e}"))
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "get create event returned {status}: {body}"
            )));
        }
        resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("get create event parse failed: {e}"))
        })
    }

    /// Fetch the current legacy `com.matrixmedia.stream` state event for a room.
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/state/com.matrixmedia.stream/`
    ///
    /// Returns `None` when the room has no such state event (404). Used by
    /// the internal ingest-end endpoint to verify a broadcast is
    /// WHIP-sourced (its marker carries `source: "whip"`) before ending it.
    pub async fn get_stream_state(
        &self,
        room_id: &str,
    ) -> Result<Option<crate::events::StreamEventContent>, mm_core::error::MMError> {
        self.get_stream_state_of(room_id, crate::events::LEGACY_STREAM_EVENT_TYPE)
            .await
    }

    /// [`Self::get_stream_state`] for the stream marker under `event_type`.
    pub async fn get_stream_state_of(
        &self,
        room_id: &str,
        event_type: &str,
    ) -> Result<Option<crate::events::StreamEventContent>, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", event_type, ""])?;
        debug!("GET {url}");

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("get stream state failed: {e}"))
            })?;

        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "get stream state returned {status}: {body}"
            )));
        }

        resp.json().await.map(Some).map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("get stream state parse failed: {e}"))
        })
    }

    /// Whether the bot reaches `state_default` (its listed level, else
    /// `users_default`; a room-v12 creator always does).
    ///
    /// Reads the create event as well as the power levels, so a failed read
    /// of either is an error, not a lack of power.
    pub async fn bot_has_state_power(
        &self,
        room_id: &str,
    ) -> Result<bool, mm_core::error::MMError> {
        let p = self.get_room_power(room_id).await?;
        Ok(p.level_of(&self.bot_user_id) >= p.levels.state_default)
    }

    /// Whether the bot may send a state event of `event_type` (the
    /// event's own level, else `state_default`; a room-v12 creator always
    /// may).
    pub async fn bot_can_send_state(
        &self,
        room_id: &str,
        event_type: &str,
    ) -> Result<bool, mm_core::error::MMError> {
        Ok(self
            .get_room_power(room_id)
            .await?
            .can_send_state(&self.bot_user_id, event_type))
    }

    /// Read a room state event's raw content as the bot.
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/state/{event_type}/{state_key}`
    ///
    /// `None` on 404. Used where the whole content must be written back
    /// unchanged apart from one field (power-level pinning, ADR-0011).
    pub async fn get_state_raw(
        &self,
        room_id: &str,
        event_type: &str,
        state_key: &str,
    ) -> Result<Option<serde_json::Value>, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", event_type, state_key])?;
        debug!("GET {url}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("get state failed: {e}")))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "get state returned {status}"
            )));
        }
        resp.json()
            .await
            .map(Some)
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("get state parse failed: {e}")))
    }

    /// Rooms the bot is joined to.
    ///
    /// `GET /_matrix/client/v3/joined_rooms`
    pub async fn joined_rooms(&self) -> Result<Vec<String>, mm_core::error::MMError> {
        let url = format!("{}/_matrix/client/v3/joined_rooms", self.homeserver_url);
        debug!("GET {url}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("joined_rooms failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "joined_rooms returned {status}"
            )));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("joined_rooms parse failed: {e}")))?;
        Ok(body
            .get("joined_rooms")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default())
    }

    /// One page of this server's own public room directory.
    ///
    /// `POST /_matrix/client/v3/publicRooms` with `{"limit", "since"}` and no
    /// `server` field, so Synapse answers from its own directory.
    pub async fn public_rooms(
        &self,
        since: Option<&str>,
        limit: u32,
    ) -> Result<PublicRoomsPage, mm_core::error::MMError> {
        let url = format!("{}/_matrix/client/v3/publicRooms", self.homeserver_url);
        debug!("POST {url}");
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .json(&serde_json::json!({ "limit": limit, "since": since }))
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| mm_core::error::MMError::Homeserver(format!("publicRooms failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "publicRooms returned {status}: {body}"
            )));
        }
        resp.json::<PublicRoomsPage>().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("publicRooms parse failed: {e}"))
        })
    }

    // ---------------------------------------------------------------
    // check_room_encrypted
    // ---------------------------------------------------------------

    /// Check whether a room has encryption enabled.
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/state/m.room.encryption/`
    ///
    /// Returns `true` if the room has an `m.room.encryption` state event,
    /// `false` if the server returns 404 (meaning encryption is not enabled).
    pub async fn check_room_encrypted(
        &self,
        room_id: &str,
    ) -> Result<bool, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "state", "m.room.encryption", ""])?;
        debug!("GET {url}");

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("check encryption failed: {e}"))
            })?;

        if resp.status().as_u16() == 404 {
            // No encryption state event -- room is not encrypted.
            return Ok(false);
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "check encryption returned {status}: {body}"
            )));
        }

        // If we got a 200, the room has an encryption state event.
        Ok(true)
    }

    // ---------------------------------------------------------------
    // get_joined_members
    // ---------------------------------------------------------------

    /// List joined-member MXIDs for a room.
    ///
    /// `GET /_matrix/client/v3/rooms/{room_id}/joined_members`
    ///
    /// Synapse returns a `joined` object keyed by full MXID. The AS bot
    /// must be a member of the room (it joins on invite in the existing
    /// `enable-mm` flow). The Application Service feed indexer uses this
    /// to fan out one `mm_feed_items` row per local member.
    pub async fn get_joined_members(
        &self,
        room_id: &str,
    ) -> Result<Vec<String>, mm_core::error::MMError> {
        let url = self.client_url(&["rooms", room_id, "joined_members"])?;
        debug!("GET {url}");

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.as_token)
            .query(&[("user_id", &self.bot_user_id)])
            .send_timed(mm_core::http::DEP_SYNAPSE)
            .await
            .map_err(|e| {
                mm_core::error::MMError::Homeserver(format!("joined_members failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(mm_core::error::MMError::Homeserver(format!(
                "joined_members returned {status}: {body}"
            )));
        }

        #[derive(Deserialize)]
        struct JoinedMembersResp {
            joined: std::collections::HashMap<String, serde_json::Value>,
        }
        let parsed: JoinedMembersResp = resp.json().await.map_err(|e| {
            mm_core::error::MMError::Homeserver(format!("joined_members parse failed: {e}"))
        })?;

        Ok(parsed.joined.into_keys().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whoami_response_deserializes() {
        let json = r#"{"user_id":"@mmbot:localhost","device_id":"ABCDEF"}"#;
        let resp: WhoamiResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.user_id, "@mmbot:localhost");
        assert_eq!(resp.device_id.as_deref(), Some("ABCDEF"));
    }

    #[test]
    fn openid_userinfo_deserializes() {
        let json = r#"{"sub":"@alice:example.com"}"#;
        let resp: OpenIdUserInfo = serde_json::from_str(json).unwrap();
        assert_eq!(resp.sub, "@alice:example.com");
    }

    #[test]
    fn message_request_serializes() {
        let msg = MessageRequest {
            msgtype: "m.notice".to_string(),
            body: "hello".to_string(),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["msgtype"], "m.notice");
        assert_eq!(json["body"], "hello");
    }

    #[test]
    fn who_may_delete_what_others_have_sent() {
        let room = |v: serde_json::Value| RoomPower { levels: levels(v), privileged_creators: vec!["@creator:x".into()] };
        let usual = room(serde_json::json!({ "users": { "@bot:x": 50, "@fan:x": 49 } }));
        assert!(usual.can_redact("@bot:x") && !usual.can_redact("@fan:x"));
        assert!(usual.can_redact("@creator:x"), "a creator outranks every level");
        let strict = room(serde_json::json!({ "users": { "@bot:x": 50 }, "redact": "75" }));
        assert!(!strict.can_redact("@bot:x"));
        let silent = room(serde_json::json!({ "users": { "@bot:x": 50 }, "events": { "m.room.redaction": 60 } }));
        assert!(!silent.can_redact("@bot:x"), "it cannot send the deletion");
    }

    #[test]
    fn power_levels_content_deserializes_with_defaults() {
        let json = r#"{"users":{"@mmbot:localhost":50}}"#;
        let pls: PowerLevelsContent = serde_json::from_str(json).unwrap();
        assert_eq!(pls.users.get("@mmbot:localhost"), Some(&50));
        assert_eq!(pls.state_default, 50);
        assert_eq!(pls.events_default, 0);
    }

    #[test]
    fn homeserver_url_trailing_slash_stripped() {
        let client = HomeserverClient::new(
            "http://localhost:8008/".to_string(),
            "token".to_string(),
            "@mmbot:localhost".to_string(),
        );
        assert_eq!(client.homeserver_url(), "http://localhost:8008");
    }

    // ---------------------------------------------------------------
    // SSRF prevention tests (H1)
    // ---------------------------------------------------------------

    #[test]
    fn test_private_ip_detection() {
        use std::net::{IpAddr, Ipv4Addr};

        // RFC 1918 private ranges
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            10, 0, 0, 1
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            10, 255, 255, 255
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            172, 16, 0, 1
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            172, 31, 255, 255
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 0, 1
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 255, 255
        ))));

        // CGN range (100.64.0.0/10)
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 1
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            100, 127, 255, 255
        ))));
        // 100.128.x.x is NOT CGN
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            100, 128, 0, 1
        ))));

        // Unspecified / broadcast
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            0, 0, 0, 0
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            255, 255, 255, 255
        ))));

        // 172.15.x.x and 172.32.x.x should NOT be private
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            172, 15, 0, 1
        ))));
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            172, 32, 0, 1
        ))));
    }

    #[test]
    fn test_localhost_blocked() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        // IPv4 loopback
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            127, 0, 0, 1
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            127, 255, 255, 255
        ))));

        // IPv6 loopback
        assert!(is_private_or_reserved_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));

        // IPv6 unspecified
        assert!(is_private_or_reserved_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
    }

    #[test]
    fn test_aws_metadata_blocked() {
        use std::net::{IpAddr, Ipv4Addr};

        // AWS metadata endpoint 169.254.169.254 is in link-local range
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 0, 1
        ))));
    }

    #[test]
    fn test_public_ip_allowed() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        // Google DNS
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            8, 8, 8, 8
        ))));
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            1, 1, 1, 1
        ))));
        assert!(!is_private_or_reserved_ip(IpAddr::V4(Ipv4Addr::new(
            93, 184, 216, 34
        ))));

        // Public IPv6
        let public_v6: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        assert!(!is_private_or_reserved_ip(IpAddr::V6(public_v6)));
    }

    #[test]
    fn test_ipv4_mapped_ipv6_blocked() {
        use std::net::{IpAddr, Ipv6Addr};

        // ::ffff:127.0.0.1
        let mapped_loopback: Ipv6Addr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(is_private_or_reserved_ip(IpAddr::V6(mapped_loopback)));

        // ::ffff:10.0.0.1
        let mapped_private: Ipv6Addr = "::ffff:10.0.0.1".parse().unwrap();
        assert!(is_private_or_reserved_ip(IpAddr::V6(mapped_private)));

        // ::ffff:169.254.169.254
        let mapped_link_local: Ipv6Addr = "::ffff:169.254.169.254".parse().unwrap();
        assert!(is_private_or_reserved_ip(IpAddr::V6(mapped_link_local)));

        // ::ffff:8.8.8.8 (public) should be allowed
        let mapped_public: Ipv6Addr = "::ffff:8.8.8.8".parse().unwrap();
        assert!(!is_private_or_reserved_ip(IpAddr::V6(mapped_public)));
    }

    #[test]
    fn test_ipv6_private_ranges_blocked() {
        for ip in ["fd00::1", "fc00::1", "fe80::1", "febf::1", "fec0::1"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_private_or_reserved_ip(ip), "{ip}");
        }
        // Neighbours of those ranges stay public.
        for ip in ["fe00::1", "2001:db8::1"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_private_or_reserved_ip(ip), "{ip}");
        }
    }

    /// The shared mm-core policy also judges IPv4 carried inside IPv6.
    #[test]
    fn test_ipv4_embedded_in_ipv6_blocked() {
        for ip in [
            "64:ff9b::a9fe:a9fe", // NAT64 -> 169.254.169.254
            "64:ff9b::a00:5",     // NAT64 -> 10.0.0.5
            "2002:a9fe:a9fe::1",  // 6to4 -> 169.254.169.254
            "::10.0.0.1",         // IPv4-compatible
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_private_or_reserved_ip(ip), "{ip}");
        }
        let nat64_public: IpAddr = "64:ff9b::808:808".parse().unwrap();
        assert!(!is_private_or_reserved_ip(nat64_public));
    }

    // ---------------------------------------------------------------
    // Federated OpenID validation over server discovery
    // ---------------------------------------------------------------

    use crate::federation::testing::{MockDns, MockWellKnown, blocks_ten_net, resolver};
    use mm_core::error::{ErrorCode, MMError};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const USERINFO: &str = "/_matrix/federation/v1/openid/userinfo";

    /// A client of the homeserver `server`, with connections of its own. `MockServer` gives the
    /// address of a finished test to the next one, and a kept connection of the process-wide
    /// client ends together with the test that opened it, also in the middle of a request.
    fn client_of(server: &MockServer) -> HomeserverClient {
        let mut client = HomeserverClient::new(server.uri(), "tok".into(), "@bot:x".into());
        client.http = reqwest::Client::new();
        client
    }

    /// A client whose discovery answers from `dns` / `well_known` and speaks
    /// plain HTTP, so it can reach a local mock server. `.test` names never
    /// resolve for real: a request only arrives through the pinned address.
    fn federated_client(
        dns: MockDns,
        well_known: MockWellKnown,
        blocked: fn(IpAddr) -> bool,
    ) -> HomeserverClient {
        let mut client = HomeserverClient::new(
            "http://localhost:8008".to_string(),
            "token".to_string(),
            "@mmbot:localhost".to_string(),
        );
        client.federation = Arc::new(resolver(
            Arc::new(dns),
            Arc::new(well_known),
            "http",
            blocked,
        ));
        client
    }

    #[tokio::test]
    async fn public_rooms_reads_local_directory() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/publicRooms"))
            .and(header("authorization", "Bearer tok"))
            .and(query_param("user_id", "@bot:x"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "chunk": [
                    {"room_id": "!a:x", "name": "A", "join_rule": "public", "num_joined_members": 3},
                    {"room_id": "!b:x", "canonical_alias": "#b:x"}
                ],
                "next_batch": "n2",
                "total_room_count_estimate": 2
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = client_of(&server);
        let page = client.public_rooms(Some("n1"), 100).await.unwrap();
        assert_eq!(page.chunk.len(), 2);
        assert_eq!(page.chunk[0].name.as_deref(), Some("A"));
        assert_eq!(page.chunk[1].canonical_alias.as_deref(), Some("#b:x"));
        assert_eq!(page.next_batch.as_deref(), Some("n2"));
        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["limit"], 100);
        assert_eq!(body["since"], "n1");
        assert!(body.get("server").is_none(), "must read our own directory");
    }

    #[tokio::test]
    async fn public_rooms_without_chunk_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/publicRooms"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let client = client_of(&server);
        assert!(matches!(
            client.public_rooms(None, 100).await,
            Err(MMError::Homeserver(_))
        ));
    }

    fn sub(user_id: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({ "sub": user_id }))
    }

    fn is_forbidden(e: &MMError) -> bool {
        matches!(
            e,
            MMError::Api {
                code: ErrorCode::Forbidden,
                ..
            }
        )
    }

    #[tokio::test]
    async fn federated_validation_follows_srv_and_pins_the_vetted_address() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(USERINFO))
            .and(query_param("access_token", "tok&en"))
            // SRV keeps the server name as Host header (and TLS name).
            .and(header("host", "example.test"))
            .respond_with(sub("@alice:example.test"))
            .expect(1)
            .mount(&server)
            .await;
        let dns = MockDns::default()
            .srv(
                "_matrix-fed._tcp.example.test",
                10,
                server.address().port(),
                "fed.example.test.",
            )
            .ip("fed.example.test", "127.0.0.1");
        let client = federated_client(dns, MockWellKnown::default(), blocks_ten_net);

        let info = client
            .validate_openid_federated("tok&en", "example.test", 5)
            .await
            .unwrap();
        assert_eq!(info.sub, "@alice:example.test");
    }

    #[tokio::test]
    async fn federated_validation_follows_well_known_delegation() {
        let server = MockServer::start().await;
        let delegated = format!("matrix.example.test:{}", server.address().port());
        Mock::given(path(USERINFO))
            .and(header("host", delegated.as_str()))
            .respond_with(sub("@alice:example.test"))
            .expect(1)
            .mount(&server)
            .await;
        let dns = MockDns::default().ip("matrix.example.test", "127.0.0.1");
        let wk = MockWellKnown::default().delegate("example.test", &delegated);
        let client = federated_client(dns, wk, blocks_ten_net);

        let info = client
            .validate_openid_federated("tok", "example.test", 5)
            .await
            .unwrap();
        assert_eq!(info.sub, "@alice:example.test");
    }

    /// The delegate answers for the claimed server only: a user ID on the
    /// delegate's own name is refused.
    #[tokio::test]
    async fn federated_validation_checks_sub_against_the_claimed_server_name() {
        let server = MockServer::start().await;
        let delegated = format!("matrix.example.test:{}", server.address().port());
        Mock::given(path(USERINFO))
            .respond_with(sub("@alice:matrix.example.test"))
            .expect(1)
            .mount(&server)
            .await;
        let dns = MockDns::default().ip("matrix.example.test", "127.0.0.1");
        let wk = MockWellKnown::default().delegate("example.test", &delegated);
        let client = federated_client(dns, wk, blocks_ten_net);

        let e = client
            .validate_openid_federated("tok", "example.test", 5)
            .await
            .unwrap_err();
        assert!(is_forbidden(&e), "{e:?}");
    }

    /// The mock server is reachable, but the production SSRF policy must
    /// stop discovery from ever connecting to it.
    #[tokio::test]
    async fn federated_validation_refuses_a_private_delegated_target() {
        let server = MockServer::start().await;
        Mock::given(path(USERINFO))
            .respond_with(sub("@alice:example.test"))
            .expect(0)
            .mount(&server)
            .await;
        let delegated = format!("matrix.example.test:{}", server.address().port());
        let dns = MockDns::default().ip("matrix.example.test", "127.0.0.1");
        let wk = MockWellKnown::default().delegate("example.test", &delegated);
        let client = federated_client(dns, wk, is_private_or_reserved_ip);

        let e = client
            .validate_openid_federated("tok", "example.test", 5)
            .await
            .unwrap_err();
        assert!(is_forbidden(&e), "{e:?}");
    }

    #[tokio::test]
    async fn federated_validation_refuses_a_malformed_server_name() {
        let client = federated_client(MockDns::default(), MockWellKnown::default(), blocks_ten_net);
        let e = client
            .validate_openid_federated("tok", "evil.test/x?", 5)
            .await
            .unwrap_err();
        assert!(is_forbidden(&e), "{e:?}");
    }

    #[tokio::test]
    async fn federated_validation_is_bounded_by_the_timeout() {
        let server = MockServer::start().await;
        Mock::given(path(USERINFO))
            .respond_with(sub("@alice:example.test").set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let dns = MockDns::default()
            .srv(
                "_matrix-fed._tcp.example.test",
                10,
                server.address().port(),
                "fed.example.test",
            )
            .ip("fed.example.test", "127.0.0.1");
        let client = federated_client(dns, MockWellKnown::default(), blocks_ten_net);

        let started = std::time::Instant::now();
        assert!(
            client
                .validate_openid_federated("tok", "example.test", 1)
                .await
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// reqwest's error text includes the URL, and the URL carries the token;
    /// the error goes back to the client.
    #[tokio::test]
    async fn federated_validation_errors_never_contain_the_token() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let dns = MockDns::default()
            .srv(
                "_matrix-fed._tcp.example.test",
                10,
                port,
                "fed.example.test",
            )
            .ip("fed.example.test", "127.0.0.1");
        let client = federated_client(dns, MockWellKnown::default(), blocks_ten_net);

        let e = client
            .validate_openid_federated("s3cret-token", "example.test", 5)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("federated openid validation"), "{e}");
        assert!(!e.to_string().contains("s3cret-token"), "{e}");
    }

    #[test]
    fn sub_must_be_a_user_of_exactly_the_claimed_server() {
        assert!(is_user_on_server("@alice:example.org", "example.org"));
        assert!(is_user_on_server(
            "@alice:example.org:8448",
            "example.org:8448"
        ));
        assert!(!is_user_on_server(
            "@alice:matrix.example.org",
            "example.org"
        ));
        assert!(!is_user_on_server("@alice:evil-example.org", "example.org"));
        assert!(!is_user_on_server("@admin:victim.org:evil.org", "evil.org"));
        assert!(!is_user_on_server("@:example.org", "example.org"));
        assert!(!is_user_on_server("alice:example.org", "example.org"));
        assert!(!is_user_on_server("@alice:example.org", "example.org:8448"));
    }

    // ---------------------------------------------------------------
    // Effective power levels: room version 12 creators (MSC4289)
    // ---------------------------------------------------------------

    fn levels(v: serde_json::Value) -> PowerLevelsContent {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn v12_creators_are_the_create_sender_and_additional_creators() {
        let create = serde_json::json!({
            "type": "m.room.create",
            "sender": "@owner:x",
            "content": {"room_version": "12", "additional_creators": ["@co:x", 7, "@owner:x"]}
        });
        assert_eq!(privileged_creators(&create), vec!["@co:x", "@owner:x"]);
    }

    #[test]
    fn creators_have_no_privilege_before_v12() {
        let v10 = serde_json::json!({
            "sender": "@owner:x",
            "content": {"room_version": "10", "creator": "@owner:x"}
        });
        assert!(privileged_creators(&v10).is_empty());
        // A create event without room_version is version 1.
        let v1 = serde_json::json!({"sender": "@owner:x", "content": {"creator": "@owner:x"}});
        assert!(privileged_creators(&v1).is_empty());
        // Unknown custom versions are not assumed to privilege creators.
        let custom = serde_json::json!({"sender": "@owner:x", "content": {"room_version": "com.example.12"}});
        assert!(privileged_creators(&custom).is_empty());
    }

    #[test]
    fn later_numeric_versions_and_hydra_privilege_creators() {
        for version in ["13", "org.matrix.hydra.11"] {
            let create =
                serde_json::json!({"sender": "@owner:x", "content": {"room_version": version}});
            assert_eq!(privileged_creators(&create), vec!["@owner:x"], "{version}");
        }
    }

    #[test]
    fn a_content_only_create_body_still_yields_additional_creators() {
        // A homeserver that ignores `format=event` answers with the content
        // alone: the sender is unknown, but additional_creators still count.
        let content = serde_json::json!({"room_version": "12", "additional_creators": ["@co:x"]});
        assert_eq!(privileged_creators(&content), vec!["@co:x"]);
    }

    #[test]
    fn a_privileged_creator_outranks_every_listed_level() {
        let power = RoomPower {
            levels: levels(serde_json::json!({"users": {"@bot:x": 100, "@mod:x": 50}})),
            privileged_creators: vec!["@owner:x".into()],
        };
        assert_eq!(power.level_of("@owner:x"), i64::MAX);
        assert_eq!(power.level_of("@bot:x"), 100);
        assert_eq!(power.level_of("@mod:x"), 50);
    }

    #[test]
    fn an_unlisted_user_gets_users_default() {
        let none = RoomPower {
            levels: levels(serde_json::json!({"users": {}})),
            privileged_creators: vec![],
        };
        assert_eq!(none.level_of("@fan:x"), 0);
        let raised = RoomPower {
            levels: levels(serde_json::json!({"users": {}, "users_default": 10})),
            privileged_creators: vec![],
        };
        assert_eq!(raised.level_of("@fan:x"), 10);
    }

    #[test]
    fn creators_are_privileged_creators_plus_users_listed_at_100() {
        let power = RoomPower {
            levels: levels(serde_json::json!({
                "users": {"@bot:x": 100, "@mod:x": 50, "@owner:x": 100},
                "users_default": 100
            })),
            privileged_creators: vec!["@owner:x".into(), "@co:x".into()],
        };
        // users_default never makes everyone a creator: only named users count.
        assert_eq!(power.creators(), vec!["@bot:x", "@co:x", "@owner:x"]);
    }

    #[test]
    fn level_maps_accept_integer_strings_and_drop_other_entries() {
        let pl = levels(json!({
            "users": {"@a:x": "50", "@b:x": true, "@c:x": 75},
            "events": {"m.room.name": "75", "m.room.topic": null, "dev.matrixmedia.room_config": 100}
        }));
        assert_eq!(pl.users.get("@a:x"), Some(&50));
        assert_eq!(pl.users.get("@b:x"), None);
        assert_eq!(pl.users.get("@c:x"), Some(&75));
        assert_eq!(pl.events.get("m.room.name"), Some(&75));
        assert_eq!(pl.events.get("m.room.topic"), None);
        assert_eq!(pl.events.get("dev.matrixmedia.room_config"), Some(&100));
        assert!(levels(json!({"events": null})).events.is_empty());
        assert!(levels(json!({})).events.is_empty());
    }

    /// Rooms before version 6 may hold numbers with a fraction. Synapse cuts it off.
    #[test]
    fn levels_with_a_fraction_are_read_as_whole_numbers() {
        let power = RoomPower {
            levels: levels(json!({
                "users": {"@admin:x": 100.0, "@mod:x": 50, "@almost:x": 99.9, "@none:x": 0.0, "@low:x": -0.5},
                "events": {"m.room.name": 75.0, "m.room.topic": 1e2},
                "state_default": 100.0, "events_default": 1.5, "users_default": 50.9
            })),
            privileged_creators: vec![],
        };
        let level = |user| power.level_of(user);
        assert_eq!((level("@admin:x"), level("@almost:x")), (100, 99));
        assert_eq!((level("@none:x"), level("@low:x")), (0, 0));
        assert_eq!(level("@fan:x"), 50, "users_default");
        assert_eq!(power.levels.events_default, 1);
        assert_eq!(power.creators(), ["@admin:x"]);
        assert!(power.can_send_state("@admin:x", "dev.matrixmedia.room_config"));
        assert!(!power.can_send_state("@mod:x", "dev.matrixmedia.room_config"));
        assert!(!power.can_send_state("@mod:x", "m.room.name"));
        assert!(!power.can_send_state("@almost:x", "m.room.topic"));
        // A number too large for a level is still the highest or the lowest.
        let far = levels(json!({"users": {"@a:x": 1e300, "@b:x": -1e300}}));
        assert_eq!((far.users["@a:x"], far.users["@b:x"]), (i64::MAX, i64::MIN));
    }

    #[test]
    fn default_levels_are_lenient_through_from_raw() {
        let power = RoomPower::from_raw(
            &json!({"state_default": "50", "events_default": 0.0, "users_default": null,
                    "users": {"@a:x": "100"}}),
            &json!({"sender": "@owner:x", "content": {"room_version": "6"}}),
        )
        .unwrap();
        assert_eq!(power.levels.state_default, 50);
        assert_eq!(power.levels.events_default, 0);
        assert_eq!(power.levels.users_default, 0);
        assert_eq!(power.level_of("@a:x"), 100);
        let junk =
            levels(json!({"state_default": "x", "events_default": " 25 ", "users_default": true}));
        assert_eq!(
            (junk.state_default, junk.events_default, junk.users_default),
            (50, 25, 0)
        );
    }

    #[test]
    fn can_send_state_uses_the_event_level_then_state_default() {
        let mut power = RoomPower {
            levels: levels(json!({"users": {"@bot:x": 50}, "state_default": 50,
                                  "events": {"dev.matrixmedia.room_config": 100}})),
            privileged_creators: vec![],
        };
        assert!(!power.can_send_state("@bot:x", "dev.matrixmedia.room_config"));
        assert!(power.can_send_state("@bot:x", "m.room.topic"));
        assert!(!power.can_send_state("@fan:x", "m.room.topic"));
        power.privileged_creators = vec!["@bot:x".into()];
        assert!(power.can_send_state("@bot:x", "dev.matrixmedia.room_config"));
    }

    #[test]
    fn from_raw_reads_the_levels_and_the_creators() {
        let power = RoomPower::from_raw(
            &json!({"users": {"@a:x": 100}}),
            &json!({"sender": "@bot:x", "content": {"room_version": "12"}}),
        )
        .unwrap();
        assert_eq!(power.level_of("@bot:x"), i64::MAX);
        assert_eq!(power.level_of("@a:x"), 100);
        assert_eq!(power.levels.state_default, 50);
        assert!(RoomPower::from_raw(&json!("x"), &json!({})).is_err());
    }

    #[tokio::test]
    async fn room_power_reads_power_levels_and_the_whole_create_event() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/_matrix/client/v3/rooms/%21r/state/m.room.power_levels/",
            ))
            .and(header("authorization", "Bearer tok"))
            .and(query_param("user_id", "@bot:x"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"users": {"@bot:x": 100}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/rooms/%21r/state/m.room.create/"))
            .and(header("authorization", "Bearer tok"))
            .and(query_param("user_id", "@bot:x"))
            .and(query_param("format", "event"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "type": "m.room.create",
                "state_key": "",
                "sender": "@owner:x",
                "content": {"room_version": "12"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = client_of(&server);
        let power = client.get_room_power("!r").await.unwrap();
        assert_eq!(power.privileged_creators, vec!["@owner:x"]);
        assert_eq!(power.level_of("@owner:x"), i64::MAX);
        assert_eq!(power.level_of("@bot:x"), 100);
    }

    /// Mounts the power-levels and create GETs for `!r` (bot `@bot:x`,
    /// token `tok`).
    async fn room_stub(
        pl: serde_json::Value,
        create: serde_json::Value,
    ) -> (MockServer, HomeserverClient) {
        room_stub_status(pl, 200, create).await
    }

    async fn room_stub_status(
        pl: serde_json::Value,
        create_status: u16,
        create: serde_json::Value,
    ) -> (MockServer, HomeserverClient) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/_matrix/client/v3/rooms/%21r/state/m.room.power_levels/",
            ))
            .and(header("authorization", "Bearer tok"))
            .and(query_param("user_id", "@bot:x"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pl))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/rooms/%21r/state/m.room.create/"))
            .and(header("authorization", "Bearer tok"))
            .and(query_param("user_id", "@bot:x"))
            .and(query_param("format", "event"))
            .respond_with(ResponseTemplate::new(create_status).set_body_json(create))
            .mount(&server)
            .await;
        let client = client_of(&server);
        (server, client)
    }

    #[tokio::test]
    async fn bot_state_power_counts_a_v12_creator_and_users_default() {
        let v =
            |sender: &str, ver: &str| json!({"sender": sender, "content": {"room_version": ver}});
        // v12, the bot created the room: never listed, infinite power.
        let (_s, c) = room_stub(
            json!({"users": {"@alice:x": 100}, "state_default": 50}),
            v("@bot:x", "12"),
        )
        .await;
        assert!(c.bot_has_state_power("!r").await.unwrap());
        // v10, bot unlisted, users_default 50 (false before this change).
        let (_s, c) = room_stub(json!({"users_default": 50}), v("@alice:x", "10")).await;
        assert!(c.bot_has_state_power("!r").await.unwrap());
        // v10, bot at 0; v12, a person created it and the bot is unlisted.
        let (_s, c) = room_stub(json!({"users": {"@bot:x": 0}}), v("@alice:x", "10")).await;
        assert!(!c.bot_has_state_power("!r").await.unwrap());
        let (_s, c) = room_stub(json!({"users": {}}), v("@alice:x", "12")).await;
        assert!(!c.bot_has_state_power("!r").await.unwrap());
    }

    #[tokio::test]
    async fn bot_can_send_state_uses_the_event_level() {
        let (_s, c) = room_stub(
            json!({"users": {"@bot:x": 50}, "events": {"dev.matrixmedia.room_config": 100}}),
            json!({"sender": "@alice:x", "content": {"room_version": "10"}}),
        )
        .await;
        assert!(
            !c.bot_can_send_state("!r", "dev.matrixmedia.room_config")
                .await
                .unwrap()
        );
        assert!(c.bot_can_send_state("!r", "m.room.topic").await.unwrap());
    }

    #[tokio::test]
    async fn a_failed_create_read_is_an_error_not_a_lack_of_power() {
        let (_s, c) = room_stub_status(
            json!({"users": {"@bot:x": 100}}),
            502,
            json!({"errcode": "M_UNKNOWN"}),
        )
        .await;
        assert!(c.bot_has_state_power("!r").await.is_err());
        assert!(c.bot_can_send_state("!r", "m.room.topic").await.is_err());
    }

    // ---------------------------------------------------------------
    // Request paths: every part is encoded, once
    // ---------------------------------------------------------------

    /// A "room id" with everything that has a meaning in an address.
    const ODD_ROOM: &str = "!a:b/c?d=#e%2F";
    const ODD_ROOM_SENT: &str = "%21a%3Ab%2Fc%3Fd%3D%23e%252F";

    /// The one request `call` makes, as `path` or `path?query`, exactly as sent.
    async fn sent<T>(call: impl AsyncFnOnce(&HomeserverClient) -> T) -> String {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id": "$e"})))
            .mount(&server)
            .await;
        let client = client_of(&server);
        call(&client).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
        let url = &requests[0].url;
        url[url::Position::BeforePath..url::Position::AfterQuery].to_string()
    }

    const AS_BOT: &str = "?user_id=%40bot%3Ax";

    fn in_odd_room(rest: &str) -> String {
        format!("/_matrix/client/v3/rooms/{ODD_ROOM_SENT}/{rest}{AS_BOT}")
    }

    #[tokio::test]
    async fn send_state_event_encodes_room_type_and_key() {
        let sent = sent(async |c| {
            c.send_state_event(ODD_ROOM, "m/t", "@u:h/?", &json!({}))
                .await
        })
        .await;
        assert_eq!(sent, in_odd_room("state/m%2Ft/%40u%3Ah%2F%3F"));
    }

    #[tokio::test]
    async fn send_message_encodes_the_room() {
        let sent = sent(async |c| c.send_message(ODD_ROOM, "m.text", "hi").await).await;
        let start = format!("/_matrix/client/v3/rooms/{ODD_ROOM_SENT}/send/m.room.message/");
        assert!(sent.starts_with(&start), "{sent}");
    }

    #[tokio::test]
    async fn send_message_raw_encodes_the_room() {
        let sent = sent(async |c| c.send_message_raw(ODD_ROOM, &json!({})).await).await;
        let start = format!("/_matrix/client/v3/rooms/{ODD_ROOM_SENT}/send/m.room.message/");
        assert!(sent.starts_with(&start), "{sent}");
    }

    #[tokio::test]
    async fn send_custom_event_encodes_room_and_type() {
        let sent = sent(async |c| c.send_custom_event(ODD_ROOM, "m/t?", &json!({})).await).await;
        let start = format!("/_matrix/client/v3/rooms/{ODD_ROOM_SENT}/send/m%2Ft%3F/");
        assert!(sent.starts_with(&start), "{sent}");
    }

    #[tokio::test]
    async fn join_room_encodes_the_room() {
        let sent = sent(async |c| c.join_room(ODD_ROOM).await).await;
        assert_eq!(
            sent,
            format!("/_matrix/client/v3/join/{ODD_ROOM_SENT}{AS_BOT}")
        );
    }

    #[tokio::test]
    async fn membership_changes_encode_the_room() {
        let (room, user) = (ODD_ROOM, "@u:h");
        assert_eq!(
            sent(async |c| c.invite_user(room, user).await).await,
            in_odd_room("invite")
        );
        assert_eq!(
            sent(async |c| c.kick_user(room, user, None).await).await,
            in_odd_room("kick")
        );
        assert_eq!(
            sent(async |c| c.ban_user(room, user, None).await).await,
            in_odd_room("ban")
        );
        assert_eq!(
            sent(async |c| c.unban_user(room, user).await).await,
            in_odd_room("unban")
        );
    }

    #[tokio::test]
    async fn get_power_levels_encodes_the_room() {
        let sent = sent(async |c| c.get_power_levels(ODD_ROOM).await).await;
        assert_eq!(sent, in_odd_room("state/m.room.power_levels/"));
    }

    #[tokio::test]
    async fn get_create_event_encodes_the_room() {
        let sent = sent(async |c| c.get_create_event(ODD_ROOM).await).await;
        assert_eq!(sent, in_odd_room("state/m.room.create/") + "&format=event");
    }

    #[tokio::test]
    async fn get_stream_state_of_encodes_room_and_type() {
        let sent = sent(async |c| c.get_stream_state_of(ODD_ROOM, "m/t").await).await;
        assert_eq!(sent, in_odd_room("state/m%2Ft/"));
    }

    #[tokio::test]
    async fn get_state_raw_encodes_room_type_and_key() {
        let sent = sent(async |c| c.get_state_raw(ODD_ROOM, "m/t", "k#?").await).await;
        assert_eq!(sent, in_odd_room("state/m%2Ft/k%23%3F"));
    }

    #[tokio::test]
    async fn check_room_encrypted_encodes_the_room() {
        let sent = sent(async |c| c.check_room_encrypted(ODD_ROOM).await).await;
        assert_eq!(sent, in_odd_room("state/m.room.encryption/"));
    }

    #[tokio::test]
    async fn get_joined_members_encodes_the_room() {
        let sent = sent(async |c| c.get_joined_members(ODD_ROOM).await).await;
        assert_eq!(sent, in_odd_room("joined_members"));
    }

    #[tokio::test]
    async fn validate_openid_encodes_the_token() {
        let sent = sent(async |c| c.validate_openid("a&b=c#d").await).await;
        assert_eq!(
            sent,
            "/_matrix/federation/v1/openid/userinfo?access_token=a%26b%3Dc%23d"
        );
    }

    /// A normal room: the homeserver decodes the parts to what the caller gave, and the empty
    /// state key keeps its slash.
    #[tokio::test]
    async fn an_ordinary_room_id_arrives_unchanged() {
        let sent = sent(async |c| {
            let answer = c
                .send_state_event("!abc:server", "m.room.topic", "", &json!({}))
                .await;
            assert_eq!(answer.unwrap(), "$e");
        })
        .await;
        assert_eq!(
            sent,
            format!("/_matrix/client/v3/rooms/%21abc%3Aserver/state/m.room.topic/{AS_BOT}")
        );
        assert_eq!(
            urlencoding::decode(sent.split_once('?').unwrap().0).unwrap(),
            "/_matrix/client/v3/rooms/!abc:server/state/m.room.topic/"
        );
    }

    /// The URL parser removes "." and "..", so no homeserver could receive them.
    #[tokio::test]
    async fn a_part_that_is_only_dots_is_refused_without_a_request() {
        let server = MockServer::start().await;
        let c = client_of(&server);
        for dots in [".", ".."] {
            assert!(c.join_room(dots).await.is_err());
            assert!(
                c.send_state_event("!a:b", dots, "", &json!({}))
                    .await
                    .is_err()
            );
            assert!(c.get_state_raw("!a:b", "m.room.topic", dots).await.is_err());
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
