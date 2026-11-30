//! The pause watcher: every [`PAUSE_WATCH_INTERVAL_SECS`] mm-core reads mm-switch's source
//! list. A listed programme source that is inactive marks its stream paused
//! (`publisher_gone`); a marked stream whose source is listed active again is cleared.
//!
//! mm-switch reports a source held by a host pause as `active: false` even with its
//! publisher connected, so a host pause is never undone here: marking is first-wins, and a
//! held source is never listed active. An unreadable list changes nothing, and a stream
//! absent from the list is never touched.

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

/// The WebRTC sources mm-switch lists, as `source id -> active`.
///
/// `None` — and one `warn!` — when the list is unavailable (an error, a 401, or no answer
/// within `limit`), and `None` without any I/O when there is no switch client. "Unknown" is
/// never an empty map: an empty map would say "the switch carries nothing".
pub async fn switch_source_states_within(
    switch: Option<&SwitchClient>,
    limit: Duration,
) -> Option<HashMap<String, bool>> {
    let client = switch?;
    match tokio::time::timeout(limit, client.list_sources()).await {
        Ok(Ok(sources)) => Some(
            sources
                .into_iter()
                .filter(|s| s.source_type == WEBRTC_SOURCE_TYPE)
                .map(|s| (s.id, s.active))
                .collect(),
        ),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "mm-switch source list unavailable; this round changes nothing");
            None
        }
        Err(_) => {
            tracing::warn!(
                limit_ms = limit.as_millis() as u64,
                "mm-switch source list timed out; this round changes nothing"
            );
            None
        }
    }
}

/// What one round changed.
#[derive(Debug, Default)]
pub struct PauseWatchReport {
    /// Stream ids marked paused (`publisher_gone`) this round.
    pub marked: Vec<String>,
    /// Stream ids whose mark was cleared this round.
    pub cleared: Vec<String>,
}

/// One round over a readable source list. `None` returns at once with no database call.
pub async fn pause_watch_tick(
    db: &dyn Database,
    states: Option<&HashMap<String, bool>>,
    now: DateTime<Utc>,
) -> PauseWatchReport {
    let mut report = PauseWatchReport::default();
    let Some(states) = states else {
        return report;
    };

    // Inactive listed sources: mark. `false` = already paused (any reason) or not active.
    for (source, active) in states {
        if *active {
            continue;
        }
        let Some(stream_id) = source.strip_prefix(SOURCE_ID_PREFIX) else {
            continue;
        };
        match db
            .mark_stream_paused(&StreamId(stream_id.to_string()), PauseReason::PublisherGone, now)
            .await
        {
            Ok(true) => {
                STREAM_PAUSES_TOTAL
                    .with_label_values(&[PauseReason::PublisherGone.as_str()])
                    .inc();
                report.marked.push(stream_id.to_string());
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(stream = stream_id, error = %error, "pause watch: mark failed")
            }
        }
    }

    // Paused streams whose source is listed active again: clear.
    match db.list_paused_streams(PAUSED_LIST_LIMIT).await {
        Ok(paused) => {
            for stream in paused {
                let source = mm_core::switch_client::switch_source_id(&stream.id);
                if states.get(&source) != Some(&true) {
                    continue;
                }
                match db.clear_stream_pause(&StreamId(stream.id.clone())).await {
                    Ok(Some(since)) => {
                        let secs = (now - since).num_milliseconds().max(0) as f64 / 1000.0;
                        STREAM_PAUSE_SECONDS.observe(secs);
                        report.cleared.push(stream.id);
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(
                        stream = %stream.id, error = %error, "pause watch: clear failed"
                    ),
                }
            }
        }
        Err(error) => tracing::warn!(error = %error, "pause watch: listing paused streams failed"),
    }

    match db.list_paused_streams(PAUSED_LIST_LIMIT).await {
        Ok(paused) => STREAMS_PAUSED.set(paused.len() as i64),
        Err(error) => tracing::warn!(error = %error, "pause watch: counting paused streams failed"),
    }
    report
}

/// Read the switch's list and run one round.
pub async fn run_pause_watch(state: &SharedState) -> PauseWatchReport {
    let states = switch_source_states_within(
        state.origin_switch_ref().map(|c| c.as_ref()),
        Duration::from_secs(SWITCH_LIST_TIMEOUT_SECS),
    )
    .await;
    pause_watch_tick(state.db.as_ref(), states.as_ref(), Utc::now()).await
}
