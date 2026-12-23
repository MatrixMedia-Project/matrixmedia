//! Who may act on a Matrix room: the checks shared by the handlers that take a room id.
//!
//! mm-core keeps no copy of a room's members or power levels, so every check asks Synapse,
//! and every one fails closed: a question Synapse does not answer is a refusal
//! (`MM_FORBIDDEN`), never a yes and never a 503.

use std::time::Duration;

use mm_core::config::Config;
use mm_core::error::{ErrorCode, MMError};
use mm_core::http::{DEP_SYNAPSE, SendTimed};
use mm_matrix::client::{HomeserverClient, RoomPower, has_unreadable_level};
use serde::Deserialize;
use serde_json::Value;

use crate::error::ApiError;

/// The power level a caller needs to control streaming in a room, unless the room asks for
/// more for its own settings (`state_default`).
const ROOM_CONTROL_LEVEL: i64 = 50;

/// The most that is read of a room's state. A Synapse that does not know the `type` filter
/// answers with every member of the room.
const ROOM_STATE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// How long one read of a room's state may take, the body included.
const ROOM_STATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether `id` is shaped like a Matrix room id: `!` and an opaque part, with or
/// without the `:server` suffix (room v12 ids have none), at most 255 bytes, and
/// no whitespace, control characters, `/`, `?` or `#`. A cheap first filter only:
/// the real gate is the exact match against the caller's joined rooms.
fn is_matrix_room_id(id: &str) -> bool {
    id.len() > 1
        && id.len() <= 255
        && id.starts_with('!')
        && !id.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '?' || c == '#')
}

/// 400 unless `id` is shaped like a Matrix room id ([`is_matrix_room_id`]).
pub(crate) fn require_room_id(id: &str) -> Result<(), MMError> {
    if is_matrix_room_id(id) {
        Ok(())
    } else {
        Err(MMError::api(ErrorCode::InvalidRequest, "room_id must be a Matrix room id"))
    }
}

/// Refuses unless `user_id` may go live in `matrix_room_id`: a Matrix room id (else 400)
/// the user has joined, per Synapse's admin `joined_rooms`.
///
/// Fails closed, like every membership gate here, and never with a 503. No admin token,
/// a failed lookup and "not joined" are all `MM_FORBIDDEN`, each with its own message and
/// a warning, so neither the caller nor the operator is told to "join" a room they are in.
/// Used by every stream start (app and WHIP ingest) and when a WHIP default room is set.
pub(crate) async fn require_joined_room(
    cfg: &Config,
    user_id: &str,
    matrix_room_id: &str,
) -> Result<(), ApiError> {
    if let Err(e) = require_room_id(matrix_room_id) {
        tracing::warn!(user_id, room_id_len = matrix_room_id.len(), "go-live refused: room_id is not a Matrix room id");
        return Err(e.into());
    }
    if cfg.matrix.synapse_admin_token.is_empty() {
        tracing::warn!(user_id, room_id = matrix_room_id, "go-live refused: room membership cannot be checked (MM_SYNAPSE_ADMIN_TOKEN is not set)");
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "this server cannot check room membership (MM_SYNAPSE_ADMIN_TOKEN is not set), so it cannot start streams",
        )
        .into());
    }
    match crate::membership::synapse_joined_rooms(
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        user_id,
    )
    .await
    {
        Ok(rooms) if rooms.iter().any(|r| r == matrix_room_id) => Ok(()),
        Ok(_) => {
            tracing::warn!(user_id, room_id = matrix_room_id, "go-live refused: the user has not joined the room");
            Err(MMError::api(ErrorCode::Forbidden, "join the room before going live in it").into())
        }
        Err(e) => {
            tracing::warn!(user_id, room_id = matrix_room_id, error = %e, "go-live refused: the room membership lookup failed");
            Err(MMError::api(
                ErrorCode::Forbidden,
                "room membership could not be checked right now; try again shortly",
            )
            .into())
        }
    }
}

/// Room rights that could not be checked are a refusal.
fn unchecked() -> ApiError {
    MMError::api(
        ErrorCode::Forbidden,
        "room rights could not be checked right now; try again shortly",
    )
    .into()
}

/// Refuses unless `caller` is in `matrix_room_id` now, per Synapse's admin `joined_rooms`.
/// Asked of everyone who changes something by their power level: the levels alone do not
/// say so, they keep the entries of people who left. `MM_FORBIDDEN` also when Synapse
/// cannot be asked.
pub(crate) async fn require_in_room(
    cfg: &Config,
    caller: &str,
    matrix_room_id: &str,
) -> Result<(), ApiError> {
    if cfg.matrix.synapse_admin_token.is_empty() {
        tracing::warn!(caller, room_id = matrix_room_id, "room control refused: room membership cannot be checked (MM_SYNAPSE_ADMIN_TOKEN is not set)");
        return Err(unchecked());
    }
    let joined = crate::membership::synapse_joined_rooms(
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        caller,
    )
    .await
    .map_err(|e| {
        tracing::warn!(caller, room_id = matrix_room_id, error = %e, "room control refused: the room membership lookup failed");
        unchecked()
    })?;
    if !joined.iter().any(|r| r == matrix_room_id) {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "join the room before changing its streaming settings",
        )
        .into());
    }
    Ok(())
}

/// Refuses unless `caller` may control streaming in `matrix_room_id`: decide who may
/// stream there, and switch MatrixMedia on or off. In this order:
///
/// 1. A Matrix room id, else 400.
/// 2. The caller has joined the room ([`require_in_room`]).
/// 3. The caller's power level reaches [`ROOM_CONTROL_LEVEL`] and the room's
///    `state_default`, the level the room asks for its own settings. A creator of a
///    version 12 room outranks every level.
///
/// Everything else is `MM_FORBIDDEN`, also when Synapse cannot be asked or a level cannot
/// be read. Call it before the first write.
pub(crate) async fn require_room_control(
    cfg: &Config,
    hs: &HomeserverClient,
    caller: &str,
    matrix_room_id: &str,
) -> Result<(), ApiError> {
    require_room_id(matrix_room_id)?;
    require_in_room(cfg, caller, matrix_room_id).await?;

    let power = room_power(cfg, hs, caller, matrix_room_id).await.map_err(|e| {
        tracing::warn!(caller, room_id = matrix_room_id, error = %e, "room control refused: the power levels could not be read");
        unchecked()
    })?;
    if power.level_of(caller) < power.levels.state_default.max(ROOM_CONTROL_LEVEL) {
        return Err(MMError::api(
            ErrorCode::Forbidden,
            "only a moderator of the room can change its streaming settings",
        )
        .into());
    }
    Ok(())
}

/// The room's power levels and creators, for a decision about `caller`: read as the bot
/// where the bot is a member, else through Synapse's admin API, which answers for every room
/// on this homeserver. The apps offer the MatrixMedia switch in rooms the bot never joined.
async fn room_power(
    cfg: &Config,
    hs: &HomeserverClient,
    caller: &str,
    matrix_room_id: &str,
) -> Result<RoomPower, MMError> {
    let bot_err = match bot_room_power(hs, caller, matrix_room_id).await {
        Ok(power) => return Ok(power),
        Err(e) => e,
    };
    synapse_room_power(
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        caller,
        matrix_room_id,
        ROOM_STATE_MAX_BYTES,
    )
    .await
    .map_err(|admin_err| MMError::Homeserver(format!("{bot_err}; {admin_err}")))
}

/// [`RoomPower`] as the bot reads it. The bot's own membership is read first because a user
/// who left a room is still answered, with the state from the moment they left.
async fn bot_room_power(
    hs: &HomeserverClient,
    caller: &str,
    matrix_room_id: &str,
) -> Result<RoomPower, MMError> {
    let member = hs.get_state_raw(matrix_room_id, "m.room.member", hs.bot_user_id()).await?;
    if member.is_none_or(|m| m["membership"] != "join") {
        return Err(MMError::Homeserver("the bot is not in the room".into()));
    }
    let levels = hs
        .get_state_raw(matrix_room_id, "m.room.power_levels", "")
        .await?
        .ok_or_else(|| MMError::Homeserver("the room has no power levels".into()))?;
    let create = hs.get_create_event(matrix_room_id).await?;
    certain_power(caller, &levels, &create)
}

/// [`RoomPower`] from the content of `m.room.power_levels` and the whole create event.
/// `Err` when a level that decides about `caller` is there but cannot be read.
fn certain_power(caller: &str, levels: &Value, create: &Value) -> Result<RoomPower, MMError> {
    if has_unreadable_level(levels, caller) {
        return Err(MMError::Homeserver("a power level is not a number".into()));
    }
    RoomPower::from_raw(levels, create)
        .map_err(|e| MMError::Homeserver(format!("power levels: {e}")))
}

#[derive(Deserialize)]
struct RoomStateResp {
    state: Vec<Value>,
}

/// [`RoomPower`] from Synapse's admin API
/// (`GET /_synapse/admin/v1/rooms/{room_id}/state`). `Err` when either of the two events
/// is missing: without the create event a version 12 creator would look like anybody else.
async fn synapse_room_power(
    http: &reqwest::Client,
    homeserver_url: &str,
    admin_token: &str,
    caller: &str,
    matrix_room_id: &str,
    max_bytes: usize,
) -> Result<RoomPower, MMError> {
    const LEVELS: &str = "m.room.power_levels";
    const CREATE: &str = "m.room.create";
    let (mut levels, mut create) = (None, None);
    for wanted in [LEVELS, CREATE] {
        // A Synapse that ignores the filter sent both with the first answer.
        if wanted == CREATE && create.is_some() {
            break;
        }
        let state =
            synapse_room_state(http, homeserver_url, admin_token, matrix_room_id, wanted, max_bytes)
                .await?;
        for event in state {
            if event["state_key"] != "" {
                continue;
            }
            match event["type"].as_str() {
                Some(LEVELS) => levels = Some(event),
                Some(CREATE) => create = Some(event),
                _ => {}
            }
        }
    }
    let missing = |what: &str| MMError::Homeserver(format!("room state has no {what}"));
    let levels = levels.ok_or_else(|| missing(LEVELS))?;
    let create = create.ok_or_else(|| missing(CREATE))?;
    certain_power(caller, &levels["content"], &create)
}

/// The room's current state events of `event_type`, or all of them from a Synapse that does
/// not know that filter. Stops reading at `max_bytes`.
async fn synapse_room_state(
    http: &reqwest::Client,
    homeserver_url: &str,
    admin_token: &str,
    matrix_room_id: &str,
    event_type: &str,
    max_bytes: usize,
) -> Result<Vec<Value>, MMError> {
    let url = format!(
        "{}/_synapse/admin/v1/rooms/{}/state",
        homeserver_url.trim_end_matches('/'),
        urlencoding::encode(matrix_room_id)
    );
    let failed = |e: reqwest::Error| MMError::Homeserver(format!("room state request failed: {e}"));
    let mut resp = http
        .get(&url)
        .query(&[("type", event_type)])
        .bearer_auth(admin_token)
        .timeout(ROOM_STATE_TIMEOUT)
        .send_timed(DEP_SYNAPSE)
        .await
        .map_err(failed)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(MMError::Homeserver(format!("room state returned {status}")));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(MMError::Homeserver(format!("room state is larger than {max_bytes} bytes")));
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: RoomStateResp = serde_json::from_slice(&body)
        .map_err(|e| MMError::Homeserver(format!("room state parse failed: {e}")))?;
    Ok(parsed.state)
}

#[cfg(test)]
mod room_id_shape_tests {
    use super::is_matrix_room_id;

    #[test]
    fn room_ids_of_every_version_pass() {
        assert!(is_matrix_room_id("!pwvCnMXTLiIieaxiku:steegler.com"));
        assert!(is_matrix_room_id("!p_p8Z4wAR6dA86s3PL6OznNwFejJNSwUg_Plo8pLTAo"));
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in ["", "!", "pwvCnMX:steegler.com", "#alias:steegler.com", "@user:s", "!a b:s", "!a/b:s", "!a?x", "!a#x", "!a\n:s"] {
            assert!(!is_matrix_room_id(bad), "{bad:?}");
        }
        assert!(!is_matrix_room_id(&format!("!{}", "a".repeat(255))), "over 255 bytes");
        assert!(is_matrix_room_id(&format!("!{}", "a".repeat(254))), "exactly 255 bytes is fine");
    }
}

#[cfg(test)]
mod synapse_room_power_tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::{Request, State};
    use serde_json::json;

    /// A Synapse holding `state`. With `filters` it answers only the events of the asked
    /// type; without, all of them, as versions before the `type` parameter do. Records
    /// `(path and query as sent, Authorization)`.
    struct Synapse {
        state: Vec<Value>,
        filters: bool,
        seen: Mutex<Vec<(String, String)>>,
    }

    async fn room_state(State(s): State<Arc<Synapse>>, req: Request) -> axum::Json<Value> {
        let auth = req.headers()["authorization"].to_str().unwrap().to_string();
        let target = req.uri().path_and_query().unwrap().to_string();
        let wanted = target.split("type=").nth(1).unwrap_or_default().to_string();
        s.seen.lock().unwrap().push((target, auth));
        let state: Vec<_> =
            s.state.iter().filter(|e| !s.filters || e["type"] == wanted.as_str()).collect();
        axum::Json(json!({ "state": state }))
    }

    async fn synapse(filters: bool, members: usize) -> (Arc<Synapse>, String) {
        let mut state: Vec<Value> = (0..members)
            .map(|n| {
                json!({ "type": "m.room.member", "state_key": format!("@member-{n}:hs"),
                        "sender": "@a:hs", "content": { "membership": "join" } })
            })
            .collect();
        state.push(json!({ "type": "m.room.power_levels", "state_key": "", "sender": "@a:hs",
                           "content": { "users": { "@mod:hs": 50 }, "state_default": 60 } }));
        state.push(json!({ "type": "m.room.create", "state_key": "", "sender": "@creator:hs",
                           "content": { "room_version": "12" } }));
        let synapse = Arc::new(Synapse { state, filters, seen: Mutex::default() });
        let app = Router::new().fallback(room_state).with_state(synapse.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (synapse, format!("http://{addr}/"))
    }

    async fn power(base: &str, max_bytes: usize) -> Result<RoomPower, MMError> {
        let http = reqwest::Client::new();
        synapse_room_power(&http, base, "admin-tok", "@mod:hs", "!r%2F:hs", max_bytes).await
    }

    #[tokio::test]
    async fn reads_the_levels_and_the_creator_with_the_admin_token() {
        for (filters, calls) in [(true, 2), (false, 1)] {
            let (synapse, base) = synapse(filters, 3).await;
            let power = power(&base, 100_000).await.expect("power levels");
            assert_eq!(power.level_of("@mod:hs"), 50);
            assert_eq!(power.levels.state_default, 60);
            assert_eq!(power.level_of("@creator:hs"), i64::MAX);

            let seen = synapse.seen.lock().unwrap().clone();
            assert_eq!(seen.len(), calls, "{seen:?}");
            for (target, auth) in seen {
                // Encoded once: what came in as `%` stays part of the id.
                assert!(
                    target.starts_with("/_synapse/admin/v1/rooms/%21r%252F%3Ahs/state?type="),
                    "{target}"
                );
                assert_eq!(auth, "Bearer admin-tok");
            }
        }
    }

    #[tokio::test]
    async fn a_state_over_the_limit_is_an_error() {
        let (_, base) = synapse(false, 500).await;
        let err = power(&base, 10_000).await.expect_err("too large").to_string();
        assert!(err.contains("larger than 10000 bytes"), "{err}");
        assert!(!err.contains("admin-tok"), "{err}");
        // The same room is fine where Synapse sends only what was asked for.
        let (_, base) = synapse(true, 500).await;
        assert!(power(&base, 10_000).await.is_ok());
    }
}
