//! The pause watcher: every [`PAUSE_WATCH_INTERVAL_SECS`] mm-core reads mm-switch's source
//! list. A listed programme source the switch reports as held (`paused: true`) marks its
//! stream paused, with the switch's reason (`host`, else `publisher_gone`); a marked stream
//! whose source is listed active again is cleared. A source listed inactive but not held is
//! still connecting and is neither marked nor cleared.
//!
//! A held source is never listed active, so a host pause is never undone here: marking is
//! first-wins. An unreadable list changes nothing, and a stream absent from the list is
//! never touched.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use mm_core::metrics_global::{STREAM_PAUSES_TOTAL, STREAM_PAUSE_SECONDS, STREAMS_PAUSED};
use mm_core::switch_client::SwitchClient;
use mm_core::types::{PauseReason, StreamId};
use mm_db::Database;

use crate::state::SharedState;
use crate::stream_lifecycle::SWITCH_LIST_TIMEOUT_SECS;

/// Seconds between two pause-watch rounds.
pub const PAUSE_WATCH_INTERVAL_SECS: u64 = 5;

/// mm-switch's `type` of a source fed by a host's WebRTC publish.
const WEBRTC_SOURCE_TYPE: &str = "webrtc";

/// Prefix of a programme source id (`mm_core::switch_client::switch_source_id`).
const SOURCE_ID_PREFIX: &str = "stream-";

/// How many paused streams one round looks at.
const PAUSED_LIST_LIMIT: u32 = 1000;

/// What mm-switch lists about one WebRTC source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceState {
    /// A publisher is feeding the source and its media is forwarded.
    pub active: bool,
    /// The switch holds the programme (its media is not forwarded): the publisher is gone
    /// or the host asked. `false` for a source still connecting and from an older switch
    /// that does not report the field.
    pub paused: bool,
    /// Why it is held (`host`, `publisher_gone`); absent when not held.
    pub pause_reason: Option<String>,
    /// The state of its recorder and the recording it is of, as
    /// [`SwitchSource`](mm_core::switch_client::SwitchSource) has them.
    pub recorder: Option<String>,
    pub recording_id: Option<String>,
    /// The codec of its video; `None` while no video has arrived.
    pub video_codec: Option<String>,
    /// Its publisher is known to be an encoder, not an app.
    pub whip: bool,
}

/// The WebRTC sources mm-switch lists, as `source id -> state`.
///
/// `None` when the list is unavailable (an error, a 401, or no answer within `limit`),
/// with one `warn!` that ends in `if_unreadable` (what the calling round does then), and
/// `None` without any I/O when there is no switch client. "Unknown" is never an empty map:
/// an empty map would say "the switch carries nothing".
pub async fn switch_source_states_within(
    switch: Option<&SwitchClient>,
    limit: Duration,
    if_unreadable: &str,
) -> Option<HashMap<String, SourceState>> {
    let client = switch?;
    match tokio::time::timeout(limit, client.list_sources()).await {
        Ok(Ok(sources)) => Some(
            sources
                .into_iter()
                .filter(|s| s.source_type == WEBRTC_SOURCE_TYPE)
                .map(|s| {
                    (
                        s.id,
                        SourceState {
                            active: s.active,
                            paused: s.paused,
                            pause_reason: s.pause_reason,
                            recorder: s.recorder,
                            recording_id: s.recording_id,
                            video_codec: s.video_codec,
                            whip: s.whip,
                        },
                    )
                })
                .collect(),
        ),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "mm-switch source list unavailable; {if_unreadable}");
            None
        }
        Err(_) => {
            tracing::warn!(
                limit_ms = limit.as_millis() as u64,
                "mm-switch source list timed out; {if_unreadable}"
            );
            None
        }
    }
}

/// What one round changed.
#[derive(Debug, Default)]
pub struct PauseWatchReport {
    /// Stream ids marked paused this round.
    pub marked: Vec<String>,
    /// Stream ids whose mark was cleared this round.
    pub cleared: Vec<String>,
}

/// One round over a readable source list. `None` returns at once with no database call.
pub async fn pause_watch_tick(
    db: &dyn Database,
    states: Option<&HashMap<String, SourceState>>,
    now: DateTime<Utc>,
) -> PauseWatchReport {
    let mut report = PauseWatchReport::default();
    let Some(states) = states else {
        return report;
    };

    // Held listed sources: mark. `false` = already paused (any reason). A source listed
    // inactive but not held is still connecting (or the switch is older): left alone.
    for (source, state) in states {
        if !state.paused {
            continue;
        }
        let Some(stream_id) = source.strip_prefix(SOURCE_ID_PREFIX) else {
            continue;
        };
        let reason = match state.pause_reason.as_deref() {
            Some("host") => PauseReason::Host,
            _ => PauseReason::PublisherGone,
        };
        match db
            .mark_stream_paused(&StreamId(stream_id.to_string()), reason, now)
            .await
        {
            Ok(true) => {
                STREAM_PAUSES_TOTAL.with_label_values(&[reason.as_str()]).inc();
                report.marked.push(stream_id.to_string());
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(stream = stream_id, error = %error, "pause watch: mark failed")
            }
        }
    }

    // Paused streams whose source is listed active again: clear. One list serves the
    // clearing and the gauge (marked this round count, cleared ones do not).
    match db.list_paused_streams(PAUSED_LIST_LIMIT).await {
        Ok(paused) => {
            let mut still_paused = paused.len() as i64;
            for stream in paused {
                let source = mm_core::switch_client::switch_source_id(&stream.id);
                if !states.get(&source).is_some_and(|s| s.active) {
                    continue;
                }
                match db.clear_stream_pause(&StreamId(stream.id.clone())).await {
                    Ok(Some(since)) => {
                        let secs = (now - since).num_milliseconds().max(0) as f64 / 1000.0;
                        STREAM_PAUSE_SECONDS.observe(secs);
                        still_paused -= 1;
                        report.cleared.push(stream.id);
                    }
                    Ok(None) => still_paused -= 1,
                    Err(error) => tracing::warn!(
                        stream = %stream.id, error = %error, "pause watch: clear failed"
                    ),
                }
            }
            STREAMS_PAUSED.set(still_paused);
        }
        Err(error) => tracing::warn!(error = %error, "pause watch: listing paused streams failed"),
    }
    report
}

/// Read the switch's list, run one round, and keep the list for those who ask about a broadcast
/// ([`SwitchPool::source_of`](crate::switch_pool::SwitchPool::source_of)).
pub async fn run_pause_watch(state: &SharedState) -> PauseWatchReport {
    let states = switch_source_states_within(
        state.origin_switch_ref().map(|c| c.as_ref()),
        Duration::from_secs(SWITCH_LIST_TIMEOUT_SECS),
        "this round changes nothing",
    )
    .await;
    let report = pause_watch_tick(state.db.as_ref(), states.as_ref(), Utc::now()).await;
    if let (Some(pool), Some(states)) = (&state.switch_pool, states) {
        pool.set_sources(states).await;
    }
    report
}
