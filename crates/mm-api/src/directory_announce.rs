//! Directory-room announcements (task F1 / TWITCH-50).
//!
//! On stream start/end the bot posts the same `feed.*` payloads it puts
//! in the channel room into each configured directory room
//! (`federation.directory_rooms`). Peer servers joined to those rooms
//! receive them over ordinary Matrix federation (a peer's catalogue mirror
//! takes no rows from them; `broadcast.ended` removes one). Only public,
//! discoverable, non-E2EE streams in a listed channel whose host is not
//! suspended are announced (`catalogue::stream_catalogable`, the gate the
//! catalogue writers use).
//! Best-effort throughout: a failed announce never fails a stream start or
//! end, and the channel check runs inside the spawned task so it never slows
//! one. Sweep-ended streams are not announced (no SharedState there); peers
//! expire those entries via the catalogue TTL instead.

use mm_matrix::events;

use crate::state::SharedState;
use crate::stream_lifecycle::MarkerContext;

/// May this stream be announced? The catalogue gate: `matrix_room_id` is a listed
/// channel and the host is not suspended. Not when it is only for people whom the
/// host has let in. Fails closed.
async fn announceable(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
) -> bool {
    let pool = crate::guards::catalogue_pool(state);
    let origin = state.config().matrix.server_name.clone();
    match mm_db::monetization_db::stream_only_let_in(pool, &stream.id).await {
        Ok(false) => {}
        Ok(true) => return false,
        Err(e) => {
            tracing::warn!(stream_id = %stream.id, error = %e, "directory announce skipped: tiers unknown");
            return false;
        }
    }
    crate::catalogue::stream_catalogable(pool, &origin, matrix_room_id, &stream.host_user_id).await
}

/// The stream as stored now, or `None` when it may not be announced: gone,
/// unreadable, or encrypted. A caller's copy can predate the encryption
/// key, so the stored row decides (fail closed).
async fn fresh_stream(
    state: &SharedState,
    stream: &mm_db::models::Stream,
) -> Option<mm_db::models::Stream> {
    match state
        .db
        .get_stream(&mm_core::types::StreamId(stream.id.clone()))
        .await
    {
        Ok(Some(fresh)) if !fresh.e2ee_enabled => Some(fresh),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(stream_id = %stream.id, error = %e, "directory announce skipped: stream lookup failed");
            None
        }
    }
}

/// Announce a stream start into every configured directory room.
/// `matrix_room_id` is the stream's own room. Returns the spawned task, if any
/// (callers let it run; tests await it).
pub fn announce_started(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    matrix_room_id: &str,
    title: Option<String>,
) -> Option<tokio::task::JoinHandle<()>> {
    let rooms = state.config().federation.directory_rooms.clone();
    if rooms.is_empty() || !stream.discoverable || stream.e2ee_enabled {
        return None;
    }
    let state = state.clone();
    let stream = stream.clone();
    let matrix_room_id = matrix_room_id.to_string();
    Some(tokio::spawn(async move {
        let Some(stream) = fresh_stream(&state, &stream).await else {
            return;
        };
        if !stream.discoverable || !announceable(&state, &stream, &matrix_room_id).await {
            return;
        }
        let cfg = state.config();
        let ctx = MarkerContext::from_state(&state, &cfg);
        let content = events::build_feed_broadcast_started(
            &stream.id,
            &stream.host_user_id,
            title.as_deref(),
            stream.started_at.timestamp_millis(),
        );
        for room in &rooms {
            if let Err(e) =
                crate::matrix_writes::emit_feed_broadcast_started(&ctx, room, &content).await
            {
                tracing::warn!(room_id = %room, stream_id = %stream.id, error = %e, "directory announce (started) failed");
            }
        }
    }))
}

/// Announce a stream end into every configured directory room. The stream's
/// room is read from its `mm_rooms` row; a failed lookup announces nothing.
/// Returns the spawned task, if any (callers let it run; tests await it).
pub fn announce_ended(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    duration_ms: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    if !stream.discoverable {
        return None;
    }
    announce_ended_regardless_of_switch(state, stream, duration_ms)
}

/// A live stream was just unlisted: announce its end into the directory rooms, so
/// the "started" its go-live put there does not stay forever (an unlisted stream's
/// own end announces nothing). Same gates as [`announce_ended`] except the switch:
/// E2EE streams and streams outside a listed channel were never announced and are
/// skipped. Returns the spawned task, if any.
pub fn announce_unlisted(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    duration_ms: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    announce_ended_regardless_of_switch(state, stream, duration_ms)
}

/// [`announce_ended`] without its `discoverable` check.
fn announce_ended_regardless_of_switch(
    state: &SharedState,
    stream: &mm_db::models::Stream,
    duration_ms: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    let rooms = state.config().federation.directory_rooms.clone();
    if rooms.is_empty() || stream.e2ee_enabled {
        return None;
    }
    let state = state.clone();
    let stream = stream.clone();
    Some(tokio::spawn(async move {
        let matrix_room_id = match state.db.get_room(stream.room_id).await {
            Ok(Some(room)) => room.matrix_room_id,
            Ok(None) => {
                tracing::debug!(stream_id = %stream.id, "directory announce (ended) skipped: room row missing");
                return;
            }
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e, "directory announce (ended) skipped: room lookup failed");
                return;
            }
        };
        let Some(stream) = fresh_stream(&state, &stream).await else {
            return;
        };
        if !announceable(&state, &stream, &matrix_room_id).await {
            return;
        }
        let cfg = state.config();
        let ctx = MarkerContext::from_state(&state, &cfg);
        let content = events::build_feed_broadcast_ended(
            &stream.id,
            &stream.host_user_id,
            chrono::Utc::now().timestamp_millis(),
            duration_ms,
            stream.feed_started_event_id.clone(),
        );
        for room in &rooms {
            if let Err(e) =
                crate::matrix_writes::emit_feed_broadcast_ended(&ctx, room, &content).await
            {
                tracing::warn!(room_id = %room, stream_id = %stream.id, error = %e, "directory announce (ended) failed");
            }
        }
    }))
}
