//! Recording broadcasts that come from an encoder, such as OBS.
//!
//! Whoever broadcasts from an app presses record there. An encoder has no such button, so its
//! creator decides once, beside the stream keys (`/creator/me/ingest-recording`, off at first),
//! and the server presses when the encoder has connected: with [`RecordingStart::first`], which
//! gives the recording the creator's default tier for recordings like any other.
//!
//! mm-core learns about an encoder when mm-switch asks whose key it has. The encoder is not
//! connected then, and perhaps it never will be, so this watches the source list for a while.
//! Nobody is there to be told when it does not work, so the reason is kept for Creator Studio.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use mm_core::error::MMError;
use mm_core::switch_client::switch_source_id;
use mm_core::types::StreamId;
use mm_db::ingest_recording_db::{self, IngestRecording};
use mm_db::models::Stream;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::time::Instant;

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::recording_start::{NotRecordable, RecordingStart, StartFailure};
use crate::state::SharedState;
use crate::stream_lifecycle::SWITCH_LIST_TIMEOUT_SECS;
use crate::stream_pause::{SourceState, switch_source_states_within};

/// How often the source list is read while an encoder connects.
const EVERY: Duration = Duration::from_secs(1);
/// How long after the last look at its key an encoder is waited for, and a start is tried.
const LIMIT: Duration = Duration::from_secs(90);
/// So many looks at a connected encoder without any video, and it sends sound only.
const LOOKS_WITHOUT_VIDEO: u32 = 5;

/// The streams whose encoder is waited for, and until when.
static WAITING: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

/// An encoder is about to publish `stream_id`: have it recorded, if its creator wants that. In
/// the background, because the encoder is waiting for an answer about its key. An encoder that
/// cannot connect asks again and again; that only prolongs the wait.
pub(crate) fn record_when_connected(state: &SharedState, creator: &str, stream_id: &str) {
    let until = Instant::now() + LIMIT;
    let before = WAITING.lock().unwrap_or_else(PoisonError::into_inner).insert(stream_id.to_owned(), until);
    if before.is_some() {
        return;
    }
    let (state, creator, stream_id) = (state.clone(), creator.to_owned(), stream_id.to_owned());
    tokio::spawn(async move {
        // In a task of its own, so that a panic does not leave the entry behind.
        let watch = tokio::spawn({
            let (state, creator, stream_id) = (state.clone(), creator.clone(), stream_id.clone());
            async move { watch(&state, &creator, &stream_id).await }
        });
        let outcome = watch.await.unwrap_or(Outcome::NotStarted);
        WAITING.lock().unwrap_or_else(PoisonError::into_inner).remove(&stream_id);
        let problem = match outcome {
            Outcome::Nothing => return,
            Outcome::Started => None,
            Outcome::LowBalance => Some("balance_too_low"),
            Outcome::NotStarted => Some("not_started"),
        };
        if let Some(problem) = problem {
            tracing::warn!(stream_id, problem, "the broadcast of an encoder is not recorded");
        }
        note(&state.db_pool, &creator, problem).await;
    });
}

enum Outcome {
    /// Not wanted, not needed, nothing to record, or refused for a reason that is noted already.
    Nothing,
    Started,
    LowBalance,
    NotStarted,
}

fn waits_for(stream_id: &str) -> bool {
    let waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    waiting.get(stream_id).is_some_and(|until| Instant::now() < *until)
}

async fn watch(state: &SharedState, creator: &str, stream_id: &str) -> Outcome {
    match ingest_recording_db::get(&state.db_pool, creator).await {
        Ok(choice) if choice.enabled => {}
        Ok(_) => return Outcome::Nothing,
        Err(e) => {
            // A recording that nobody asked for would be worse than one that is missing.
            tracing::warn!(stream_id, error = %e, "could not read whether to record an encoder");
            return Outcome::Nothing;
        }
    }
    let Some(switch) = state.origin_switch() else {
        return Outcome::Nothing;
    };
    let source = switch_source_id(stream_id);
    let limit = Duration::from_secs(SWITCH_LIST_TIMEOUT_SECS);
    let mut looks = Looks::default();
    while waits_for(stream_id) {
        tokio::time::sleep(EVERY).await;
        let sources = switch_source_states_within(Some(&switch), limit, "an encoder waits to be recorded").await;
        if !looks.connected(sources.as_ref().and_then(|all| all.get(&source))) {
            continue;
        }
        let stream = match state.db.get_stream(&StreamId(stream_id.to_owned())).await {
            Ok(Some(stream)) if stream.status == "active" => stream,
            Ok(_) => return Outcome::Nothing,
            Err(e) => {
                tracing::warn!(stream_id, error = %e, "could not read the stream of an encoder");
                continue;
            }
        };
        if crate::ladder_actuator::recording_refusal(state.payments_pool(), stream_id).await.is_some() {
            return Outcome::LowBalance;
        }
        let start = RecordingStart { pool: state.db_pool.clone(), switch: switch.clone(), stream };
        match start.first().await {
            Ok(Some(recording_id)) => {
                tracing::info!(recording_id, "recording the broadcast of an encoder");
                return Outcome::Started;
            }
            Ok(None) | Err(StartFailure::Overtaken | StartFailure::NotRecordable(_)) => return Outcome::Nothing,
            Err(StartFailure::NoSource) => {} // it hung up just now, and may come back
            Err(StartFailure::Error(e)) => {
                tracing::warn!(stream_id, error = %e, "could not record an encoder; trying again");
            }
        }
    }
    // An encoder that never connected has not broadcast anything.
    if looks.active > 0 { Outcome::NotStarted } else { Outcome::Nothing }
}

/// What the source list has said about the encoder until now.
#[derive(Default)]
struct Looks {
    active: u32,
    with_video: u32,
}

impl Looks {
    /// Is it time to start? Not for the creator's app: when that is live in the room, mm-switch
    /// refuses the encoder, and whether that broadcast is recorded is decided in the app.
    ///
    /// A recording is of one codec, so the video must have arrived. And that since the look
    /// before: by now mm-switch knows whether the pictures are out of order, and refuses them
    /// instead of starting a file that it has to give up.
    fn connected(&mut self, source: Option<&SourceState>) -> bool {
        let Some(source) = source.filter(|s| s.whip && s.active && !s.paused) else {
            return false;
        };
        self.active += 1;
        self.with_video += u32::from(source.video_codec.is_some());
        self.with_video > 1 || (self.with_video == 0 && self.active > LOOKS_WITHOUT_VIDEO)
    }
}

/// The broadcast cannot be recorded, whoever wanted that.
pub(crate) async fn note_not_recordable(pool: &PgPool, stream: &Stream, why: NotRecordable) {
    let problem = match why {
        NotRecordable::BFrames => "b_frames",
        NotRecordable::Codec => "unsupported_codec",
    };
    note(pool, &stream.host_user_id, Some(problem)).await;
}

async fn note(pool: &PgPool, creator: &str, problem: Option<&str>) {
    if let Err(e) = ingest_recording_db::note(pool, creator, problem).await {
        tracing::warn!(error = %e, "could not note how the recording of an encoder went");
    }
}

// ---------------------------------------------------------------------------
// GET / PUT /creator/me/ingest-recording
// ---------------------------------------------------------------------------
//
// Its own endpoint rather than a field on `CreatorDefaults`, for the same reason as the
// transcode default: `PUT /defaults` replaces the whole row.

#[derive(Debug, Serialize)]
pub struct IngestRecordingView {
    enabled: bool,
    /// Why the last broadcast that was to be recorded was not. `null` when it was.
    problem: Option<Problem>,
}

#[derive(Debug, Serialize)]
struct Problem {
    /// `b_frames`, `unsupported_codec`, `balance_too_low` or `not_started`. More may come.
    code: String,
    at: String,
}

#[derive(Debug, Deserialize)]
pub struct IngestRecordingUpdate {
    enabled: bool,
}

impl From<IngestRecording> for IngestRecordingView {
    fn from(choice: IngestRecording) -> Self {
        let problem = choice.problem.map(|(code, at)| Problem { code, at: at.to_rfc3339() });
        Self { enabled: choice.enabled, problem }
    }
}

pub async fn get_mine(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<IngestRecordingView>, ApiError> {
    let choice = ingest_recording_db::get(&state.db_pool, &auth.user_id.0)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(Json(choice.into()))
}

pub async fn put_mine(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<IngestRecordingUpdate>,
) -> Result<Json<IngestRecordingView>, ApiError> {
    ingest_recording_db::set(&state.db_pool, &auth.user_id.0, req.enabled)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    tracing::info!(user_id = %auth.user_id.0, enabled = req.enabled, "recording of encoder broadcasts changed");
    Ok(Json(IngestRecording { enabled: req.enabled, problem: None }.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_starts_once_the_video_is_there_for_a_moment() {
        let source = |active, paused, codec: Option<&str>| SourceState {
            whip: true,
            active,
            paused,
            video_codec: codec.map(Into::into),
            ..SourceState::default()
        };
        let connecting = source(false, false, None);
        let sound = source(true, false, None);
        let video = source(true, false, Some("H264"));
        let held = source(true, true, Some("H264"));

        let mut looks = Looks::default();
        let seen = [None, Some(&connecting), Some(&sound), Some(&held), Some(&video), Some(&video)];
        assert_eq!(seen.map(|s| looks.connected(s)), [false, false, false, false, false, true]);

        let mut looks = Looks::default();
        let started = (1..).find(|_| looks.connected(Some(&sound)));
        assert_eq!(started, Some(LOOKS_WITHOUT_VIDEO + 1), "an encoder without video");

        let app = SourceState { whip: false, ..video };
        let mut looks = Looks::default();
        assert!(!(0..20).any(|_| looks.connected(Some(&app))), "an app");
    }
}
