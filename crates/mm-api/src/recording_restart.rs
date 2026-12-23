//! A recording goes on by itself when its recorder is gone while the stream goes on:
//! mm-switch was restarted, or the encoder hung up and came back, or the recorder gave up.
//! What was recorded until then is one part, and the next part starts here, on the stream
//! sweep.
//!
//! Only a recording that should be running goes on: its row is the stream's newest and says
//! `recording`. So one that its host paused, or that was deleted or is over, stays as it is.
//! And it does not go on for ever: a disk that is full fails the next part as well.

use std::collections::HashMap;

use mm_core::switch_client::switch_source_id;
use mm_core::types::StreamId;

use crate::recording_start::{
    LostPart, LostRecorder, RecordingStart, StartFailure, log_stopped, try_turn,
};
use crate::state::SharedState;
use crate::stream_pause::SourceState;

/// A recording that has had this many parts in the last hour does not go on by itself.
const MAX_PARTS_AN_HOUR: i64 = 5;
/// How often a next part that does not start is tried. The waits between are 1, 2, 4, ... sweeps.
const MAX_TRIES: u32 = 5;
/// After so many failures in one sweep the rest waits for the next: mm-switch is in trouble,
/// and every try may take a while.
const MAX_FAILURES_A_SWEEP: u32 = 3;

/// A recording that should be running.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Running {
    id: String,
    stream_id: String,
}

/// The recordings that mm-switch should be making now.
pub(crate) async fn running(state: &SharedState) -> Vec<Running> {
    let (Some(pool), Some(_)) = (state.pg_pool.as_ref(), state.origin_switch_ref()) else {
        return Vec::new();
    };
    sqlx::query_as(
        "SELECT r.id, r.stream_id
           FROM mm_recordings r JOIN mm_streams s ON s.id = r.stream_id
          WHERE r.status = 'recording' AND r.egress_id LIKE 'mm-switch:%'
            AND s.status = 'active' AND s.paused_since IS NULL
            AND NOT EXISTS (SELECT 1 FROM mm_recordings n
                             WHERE n.stream_id = r.stream_id AND n.created_at > r.created_at)",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read which recordings should be running");
        Vec::new()
    })
}

/// What `source` says about the recorder of `recording_id`: `None` when it is at work, or when
/// that is not known.
fn lost_recorder(source: &SourceState, recording_id: &str) -> Option<LostRecorder> {
    if !source.active || source.paused {
        return None;
    }
    let of_another = source.recording_id.as_deref().is_some_and(|id| id != recording_id);
    match source.recorder.as_deref()? {
        "failed" if !of_another => Some(LostRecorder::Failed),
        "finished" if !of_another => Some(LostRecorder::Finished),
        "none" | "failed" | "finished" => Some(LostRecorder::Gone),
        _ => None,
    }
}

/// The recordings whose next part did not start.
#[derive(Default)]
pub(crate) struct Restarts {
    tries: HashMap<String, Tries>,
}

#[derive(Default)]
struct Tries {
    made: u32,
    /// Sweeps to wait before the next one.
    wait: u32,
}

impl Restarts {
    /// Go on with those of `recordings` that have lost their recorder, by the source list of
    /// this sweep, which was read after them.
    pub(crate) async fn run(
        &mut self,
        state: &SharedState,
        recordings: Vec<Running>,
        sources: &HashMap<String, SourceState>,
    ) {
        self.tries.retain(|id, _| recordings.iter().any(|r| r.id == *id));
        let mut failures = 0;
        for Running { id, stream_id } in recordings {
            let source = sources.get(&switch_source_id(&stream_id));
            let Some(recorder) = source.and_then(|source| lost_recorder(source, &id)) else {
                continue;
            };
            if let Some(tries) = self.tries.get_mut(&id).filter(|tries| tries.wait > 0) {
                tries.wait -= 1;
                continue;
            }
            // Its host is pressing or pausing right now, and the others must not wait for that.
            let Some(_turn) = try_turn(&stream_id) else {
                continue;
            };
            let part = LostPart { id: id.clone(), recorder };
            let Err(e) = go_on(state, &stream_id, part.clone()).await else {
                continue;
            };
            tracing::warn!(recording_id = %id, error = %e, "a recording that lost its recorder could not go on");
            let tries = self.tries.entry(id).or_default();
            tries.made += 1;
            tries.wait = (1 << (tries.made - 1)) - 1;
            if tries.made >= MAX_TRIES {
                // Also when mm-switch does not close the recorder, which is over in any case.
                let part = LostPart { recorder: LostRecorder::Gone, ..part };
                give_up(state, &stream_id, part, "its next part does not start").await;
            }
            failures += 1;
            if failures >= MAX_FAILURES_A_SWEEP {
                return;
            }
        }
    }
}

/// `Err`: worth another try.
async fn go_on(state: &SharedState, stream_id: &str, part: LostPart) -> Result<(), String> {
    let Some((start, parts)) = still_running(state, stream_id, &part.id).await? else {
        return Ok(());
    };
    if crate::ladder_actuator::recording_refusal(state.pg_pool.as_ref(), stream_id).await.is_some() {
        return Ok(());
    }
    if parts >= MAX_PARTS_AN_HOUR {
        give_up(state, stream_id, part, "it was cut off too often").await;
        return Ok(());
    }
    let id = part.id.clone();
    match start.go_on(part).await {
        Ok(next) => {
            tracing::info!(recording_id = %id, next = %next, "a recording that lost its recorder goes on");
            Ok(())
        }
        Err(StartFailure::Overtaken) => Ok(()),
        Err(StartFailure::NoSource) => Err("mm-switch does not have the stream any more".into()),
        Err(StartFailure::Error(e)) => Err(e.to_string()),
    }
}

/// The start for this recording, and how many parts its stream has had in the last hour, if it
/// should be running even now. The sweep may have taken a while since its look at the rows.
async fn still_running(
    state: &SharedState,
    stream_id: &str,
    recording_id: &str,
) -> Result<Option<(RecordingStart, i64)>, String> {
    let (Some(pool), Some(switch)) = (state.pg_pool.clone(), state.origin_switch()) else {
        return Ok(None);
    };
    let stream = state.db.get_stream(&StreamId(stream_id.to_owned())).await.map_err(|e| e.to_string())?;
    let Some(stream) = stream.filter(|s| s.status == "active" && s.paused_since.is_none()) else {
        return Ok(None);
    };
    let (is_running, parts): (bool, i64) = sqlx::query_as(
        "SELECT COALESCE((SELECT id = $2 AND status = 'recording' FROM mm_recordings
                           WHERE stream_id = $1 ORDER BY created_at DESC LIMIT 1), false),
                (SELECT count(*) FROM mm_recordings
                  WHERE stream_id = $1 AND created_at > now() - interval '1 hour')",
    )
    .bind(stream_id)
    .bind(recording_id)
    .fetch_one(&pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(is_running.then_some((RecordingStart { pool: Some(pool), switch, stream }, parts)))
}

/// Close the part and leave it at that. Its host can press record again.
async fn give_up(state: &SharedState, stream_id: &str, part: LostPart, why: &str) {
    let id = part.id.clone();
    let closed = match still_running(state, stream_id, &id).await {
        Ok(Some((start, _))) => start.give_up(part).await,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(recording_id = %id, error = %e, "could not close a recording that lost its recorder");
            return;
        }
    };
    match closed {
        Ok(()) => log_stopped(&id, stream_id, why),
        Err(StartFailure::Error(e)) => {
            tracing::warn!(recording_id = %id, error = %e, "could not close a recording that lost its recorder");
        }
        Err(StartFailure::Overtaken | StartFailure::NoSource) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_active_source_that_says_so_has_lost_its_recorder() {
        let source = |recorder: Option<&str>, of: Option<&str>| SourceState {
            active: true,
            recorder: recorder.map(Into::into),
            recording_id: of.map(Into::into),
            ..SourceState::default()
        };
        for (recorder, of, lost) in [
            (None, None, None),
            (Some("recording"), Some("a"), None),
            (Some("paused"), Some("a"), None),
            (Some("a state from later"), None, None),
            (Some("none"), None, Some(LostRecorder::Gone)),
            (Some("failed"), Some("a"), Some(LostRecorder::Failed)),
            (Some("finished"), Some("a"), Some(LostRecorder::Finished)),
            // Before the source list named the recording.
            (Some("failed"), None, Some(LostRecorder::Failed)),
            // Of a part before: the next start puts it away.
            (Some("failed"), Some("b"), Some(LostRecorder::Gone)),
        ] {
            assert_eq!(lost_recorder(&source(recorder, of), "a"), lost, "{recorder:?} of {of:?}");
        }
        let none = source(Some("none"), None);
        assert_eq!(lost_recorder(&SourceState { active: false, ..none.clone() }, "a"), None);
        assert_eq!(lost_recorder(&SourceState { paused: true, ..none }, "a"), None);
    }
}
