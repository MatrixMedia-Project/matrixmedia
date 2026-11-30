//! Directory-room announcements (task F1 / TWITCH-50).
//!
//! On stream start/end the bot posts the same `feed.*` payloads it puts
//! in the channel room into each configured directory room
//! (`federation.directory_rooms`). Peer servers joined to those rooms
//! receive them over ordinary Matrix federation and ingest them into
//! their public catalogue (F2). Only public, discoverable, non-E2EE
//! streams are announced. Best-effort throughout: a failed announce
//! never fails a stream start or end. Sweep-ended streams are not
//! announced (no SharedState there); peers expire those entries via
//! the catalogue TTL instead.

use mm_matrix::events;

use crate::state::SharedState;
use crate::stream_lifecycle::MarkerContext;

/// Announce a stream start into every configured directory room.
pub fn announce_started(state: &SharedState, stream: &mm_db::models::Stream, title: Option<String>) {
    let rooms = state.config().federation.directory_rooms.clone();
    if rooms.is_empty() || !stream.discoverable || stream.e2ee_enabled {
        return;
    }
    let state = state.clone();
    let stream = stream.clone();
    tokio::spawn(async move {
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
    });
}

/// Announce a stream end into every configured directory room.
pub fn announce_ended(state: &SharedState, stream: &mm_db::models::Stream, duration_ms: i64) {
    let rooms = state.config().federation.directory_rooms.clone();
    if rooms.is_empty() || !stream.discoverable || stream.e2ee_enabled {
        return;
    }
    let state = state.clone();
    let stream = stream.clone();
    tokio::spawn(async move {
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
    });
}
