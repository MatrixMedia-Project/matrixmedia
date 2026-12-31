//! Stream marker lifecycle hardening (Phase S of the push-driven stream
//! state design).
//!
//! Three jobs live here:
//!
//! 1. [`finalize_stream_marker`] — the ONLY place that emits the terminal
//!    `com.matrixmedia.stream` state event. It guarantees bot membership
//!    first, retries the write (3 attempts with backoff), persists the
//!    terminal event id, and makes permanent failures observable via the
//!    `mm_stream_terminal_event_failures_total` metric instead of the old
//!    fire-and-forget `let _ =` pattern.
//! 2. [`StreamSweeper`] — the 60 s liveness sweep that auto-ends streams
//!    that are not live (see [`sweep_considers_occupied`]: neither carried
//!    by mm-switch nor with participants in the SFU room) for longer than
//!    `streaming.auto_end_grace_secs` (default 600 s). The generous grace
//!    window exists because of the deliberate product decision to prefer
//!    *host resume* (`POST /streams/{id}/resume`) over auto-end: the sweep
//!    must never kill a stream a briefly-disconnected host intends to
//!    resume. The same tick enforces the maximum broadcast duration
//!    (`streaming.max_broadcast_secs`), live or not.
//! 3. [`end_and_finalise_stream`] — the one end path: host end, sweep, and
//!    admin / moderation force-stop (which withhold the recordings, see
//!    [`RecordingRelease`]). Media finalisation (LiveKit egresses, the
//!    mm-switch recording, recording rows, the switch source, the SFU room),
//!    the DB transition, then the Matrix side through
//!    [`finalize_stream_marker`]. What a stop of mm-core cuts off after the DB
//!    transition is finished after the next start ([`finish_cut_off_ends`]).
//!
//! All are factored over [`MarkerContext`] / [`EndContext`] (rather than the full
//! `SharedState`, which is impractical to construct in tests) so the flow
//! tests can drive them against a stub homeserver + stub SFU + real
//! Postgres.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::time::Instant;
use tracing::Instrument;

use std::sync::Arc;

use mm_core::config::MatrixConfig;
use mm_core::error::MMError;
use mm_core::metrics::Metrics;
use mm_core::switch_client::{SwitchClient, switch_source_id};
use mm_core::types::StreamId;
use mm_db::Database;
use mm_db::ends_db::{self, UnfinishedEnd};
use mm_db::models::Stream;
use mm_matrix::client::HomeserverClient;
use mm_matrix::events;
use mm_sfu::SfuAdapter;

use crate::error::ApiError;
use crate::recording_restart::Restarts;
use crate::state::SharedState;
use crate::stream_pause::SourceState;

/// The slice of application state the marker lifecycle actually needs.
#[derive(Clone, Copy)]
pub struct MarkerContext<'a> {
    pub hs_client: &'a HomeserverClient,
    pub db: &'a dyn Database,
    pub matrix: &'a MatrixConfig,
    pub metrics: &'a Metrics,
}

impl<'a> MarkerContext<'a> {
    /// Borrow a context out of the shared handler state and a config snapshot.
    pub fn from_state(state: &'a SharedState, cfg: &'a mm_core::config::Config) -> Self {
        Self {
            hs_client: &state.hs_client,
            db: state.db.as_ref(),
            matrix: &cfg.matrix,
            metrics: &state.metrics,
        }
    }
}

/// What the shared end path needs beyond the marker context: the media plane (SFU and
/// mm-switch) and the Postgres pool.
pub struct EndContext<'a> {
    pub marker: MarkerContext<'a>,
    pub sfu: &'a dyn SfuAdapter,
    /// `None` when no mm-switch is configured.
    pub switch: Option<&'a Arc<SwitchClient>>,
    /// For the recordings and the public catalogue.
    /// `None` only where a test builds the context by hand.
    pub db_pool: Option<&'a sqlx::PgPool>,
    /// `None` with payments off: the stream's TURN rows then stay until they expire.
    pub payments_pool: Option<&'a sqlx::PgPool>,
    /// Trending's engine, whose cache the end drops with the live row. `None` with
    /// payments off (no engine) and where a test builds the context by hand.
    pub trending: Option<&'a mm_recommendations::trending::TrendingEngine>,
    /// `server.public_url` ("" when unset), for the recording.available thumbnail hint.
    pub public_url: &'a str,
    /// Time limit of each mm-switch call in the end path ([`END_SWITCH_CALL_TIMEOUT`]).
    pub switch_call_timeout: Duration,
    /// For what goes on after the end: telling the followers about the recordings.
    /// `None` only where a test builds the context by hand.
    pub state: Option<&'a SharedState>,
}

/// Time limit of each mm-switch call in the end path. mm-switch bounds its own recorder
/// drain at 5 s, so a healthy `record/finalise` answers well within this; a wedged switch
/// must not hold a host's `/end` request or a serial sweep tick for the HTTP client's 60 s
/// per call.
pub const END_SWITCH_CALL_TIMEOUT: Duration = Duration::from_secs(15);

impl<'a> EndContext<'a> {
    /// Borrow a context out of the shared handler state and a config snapshot.
    pub fn from_state(state: &'a SharedState, cfg: &'a mm_core::config::Config) -> Self {
        Self {
            marker: MarkerContext::from_state(state, cfg),
            sfu: state.sfu.as_ref(),
            // The end path finalises recordings and removes the source: both on the
            // origin, where the publisher publishes.
            switch: state.origin_switch_ref(),
            db_pool: Some(&state.db_pool),
            payments_pool: state.payments_pool(),
            trending: state.trending_engine.as_deref(),
            public_url: cfg.server.public_url.as_deref().unwrap_or(""),
            switch_call_timeout: END_SWITCH_CALL_TIMEOUT,
            state: Some(state),
        }
    }
}

/// What an end does with the recordings it finalises (the ones still `recording` /
/// `paused`). Either way they are closed on the switch and flipped to `ready`, so nothing
/// keeps writing to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingRelease {
    /// The host's own end and the sweep: the recordings become VODs and the stream's
    /// visible `ready` recordings are announced (`feed.recording.available`).
    Publish,
    /// Admin and moderation force-stop: the recordings are finalised but hidden
    /// (`mm_recordings.hidden`) and nothing is announced. Publishing a force-stopped
    /// broadcast is an operator's call — the moderation `unhide_recording` action. That goes
    /// for every part mm-switch made of the broadcast, also those closed while it was live.
    /// Other rows that were already `ready` (public or not) are left as they are.
    Withhold,
}

/// How a stream end went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndOutcome {
    /// This call moved the stream from active to ended. `false`: it was already ended
    /// (another end got there first) and only the idempotent media cleanup ran.
    pub ended_now: bool,
    /// The terminal `com.matrixmedia.stream` marker was written by this call.
    pub marker_written: bool,
    /// With [`RecordingRelease::Withhold`]: the recordings this end hid (for the moderation
    /// audit log and the admin response). Empty otherwise.
    pub withheld_recordings: Vec<String>,
}

/// Runs the end that a request asked for to its end, also when whoever asked hangs up in the
/// middle: axum drops the request then, and everything that is awaited in it. As long as the
/// stream is not written as ended the sweep would make up for that, minutes later. After that
/// only the next start of mm-core would ([`finish_cut_off_ends`]).
///
/// Whoever stays gets the answer of `end`.
pub(crate) async fn run_to_its_end<T: Send + 'static>(
    end: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(end.in_current_span())
        .await
        .map_err(|e| MMError::Internal(format!("the end of a broadcast: {e}")))?
}

/// The end path of a live stream. Every end runs it: the host's `POST /streams/{id}/end`,
/// the sweep's auto-end (not live past the grace window, or past the maximum duration) —
/// both with [`RecordingRelease::Publish`] — and the admin / moderation force-stop with
/// [`RecordingRelease::Withhold`]. So a crashed host's broadcast is finalised exactly like
/// one the host ended, and no end leaves a recorder writing.
///
/// Media first, in `end_stream`'s historical order, every step best-effort, with the DB
/// transition between steps 4 and 5:
/// 1. LiveKit egress cleanup — only when an open recording row names a LiveKit egress
///    (`crate::client::cleanup_livekit_egresses`);
/// 2. mm-switch `record/finalise` for `stream-{id}` — writes the WebM trailer and closes the
///    file. Called whenever a switch is configured, row or not: it may record something that
///    mm-core has no row of. The call is idempotent (404 when nothing records);
/// 3. open recording rows flip to `ready`;
/// 4. MP4 rendition tracking for the mm-switch rows just finalised, plus
///    caption-job enqueue for every just-finalised local recording
///    (`caption_tracker`: a stub outcome until the STT backend lands);
///
/// then the DB transition, guarded on `status = 'active'`;
///
/// 5. the `stream-{id}` source is removed from the switch (it never removes one itself; a
///    crashed host's source lingered forever). mm-switch tells every viewer of the source
///    at once that the broadcast is over, and the apps confirm by re-reading the room's
///    streams, which is why the row must already say `ended` here;
/// 6. the SFU room is deleted.
///
/// Each mm-switch call is limited to `ctx.switch_call_timeout`.
///
/// The DB transition is the only step whose failure is returned (the host gets an error,
/// the sweep retries next tick — the row is still active — and every media step is
/// idempotent), and it is returned only after steps 5-6, so the media is cut regardless.
/// Only the call that actually ends the stream goes on to the metrics, the terminal
/// marker, `feed.broadcast.ended`, and `feed.recording.available` per ready recording (in the
/// channel; the followers' rooms get theirs in the background, after everything else): a
/// second end (the host tapping Stop after the sweep ended the broadcast, or the sweep
/// acting on a row the host ended meanwhile) repeats the media cleanup only, steps 5-6
/// included.
pub async fn end_and_finalise_stream(
    ctx: &EndContext<'_>,
    stream: &Stream,
    release: RecordingRelease,
) -> Result<EndOutcome, MMError> {
    end_and_finalise_stream_with_reason(ctx, stream, release, None).await
}

/// [`end_and_finalise_stream`], with a `reason` for viewers on the terminal marker.
///
/// For ends that have something to say — the demotion ladder's "balance ran out".
/// The same path, not a second one: a partial end path is how the sweep once left
/// switch sources and recordings behind. `release` is as for [`end_and_finalise_stream`].
pub async fn end_and_finalise_stream_with_reason(
    ctx: &EndContext<'_>,
    stream: &Stream,
    release: RecordingRelease,
    reason: Option<&str>,
) -> Result<EndOutcome, MMError> {
    carry_out_end(ctx, stream, release, reason, None).await
}

/// An end that a stop of mm-core cut off after the stream was written as ended.
#[derive(Clone, Copy)]
struct CutOff<'a> {
    /// The messages that are out already.
    sent: &'a [String],
    /// The room still shows this very broadcast as live, and no newer one.
    shown_as_live: bool,
}

/// How long the end of a broadcast waits for its room to answer before it is finished without
/// the marker.
const CUT_OFF_END_WAITS: Duration = Duration::from_secs(24 * 3600);

/// Finishes the ends that began longer than `ago` and that a stop of mm-core cut off after the
/// stream was written as ended: a source that is still on the switch goes, and whoever was not
/// told yet is told now. Returns how many.
///
/// `ago` must be long enough that none of them can still be running.
pub async fn finish_cut_off_ends(ctx: &EndContext<'_>, ago: Duration) -> usize {
    let Some(pool) = ctx.db_pool else { return 0 };
    let ends = match ends_db::unfinished(pool, ago).await {
        Ok(ends) => ends,
        Err(e) => {
            tracing::warn!(error = %e, "end: could not look for ends that were cut off");
            return 0;
        }
    };
    let mut finished = 0;
    for end in &ends {
        match finish_cut_off_end(ctx, end).await {
            Ok(()) => {
                finished += 1;
                tracing::info!(stream_id = %end.stream_id,
                    "end: finished one that a stop of mm-core had cut off");
            }
            Err(e) => tracing::warn!(stream_id = %end.stream_id, error = %e,
                "end: one that a stop of mm-core cut off cannot be finished yet"),
        }
    }
    finished
}

async fn finish_cut_off_end(ctx: &EndContext<'_>, end: &UnfinishedEnd) -> Result<(), MMError> {
    let stream = ctx
        .marker
        .db
        .get_stream(&StreamId(end.stream_id.clone()))
        .await?
        .filter(|stream| stream.status != "active")
        .ok_or_else(|| MMError::Internal("its stream is not an ended one".into()))?;
    // After this the end is ticked off, so the homeserver has to answer first. When everything
    // was restarted it may not be up yet.
    let shown_as_live = match shown_as_live(&ctx.marker, &stream).await {
        Err(e) if (chrono::Utc::now() - end.begun_at).to_std().is_ok_and(|age| age < CUT_OFF_END_WAITS) => {
            return Err(e);
        }
        shown => shown.unwrap_or(false),
    };
    let release = match end.withhold {
        true => RecordingRelease::Withhold,
        false => RecordingRelease::Publish,
    };
    let cut_off = CutOff { sent: &end.sent, shown_as_live };
    carry_out_end(ctx, &stream, release, end.reason.as_deref(), Some(cut_off)).await?;
    Ok(())
}

/// Does its room show this very broadcast as live, under one of the marker's names?
async fn shown_as_live(ctx: &MarkerContext<'_>, stream: &Stream) -> Result<bool, MMError> {
    let Some(room) = ctx.db.get_room(stream.room_id).await? else { return Ok(false) };
    let names = crate::matrix_writes::write_names(ctx)
        .state_names(mm_core::event_namespace::EventSuffix::Stream, true);
    for name in names {
        let marker = ctx.hs_client.get_state_raw(&room.matrix_room_id, &name.event_type, "").await?;
        if marker.is_some_and(|m| m["stream_id"] == stream.id.as_str() && m["status"] == "active") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`end_and_finalise_stream`]. With `cut_off` the stream is written as ended already, and this
/// is the rest of that end; the media steps are idempotent and simply run again.
async fn carry_out_end(
    ctx: &EndContext<'_>,
    stream: &Stream,
    release: RecordingRelease,
    reason: Option<&str>,
    cut_off: Option<CutOff<'_>>,
) -> Result<EndOutcome, MMError> {
    let mctx = &ctx.marker;
    let stream_id = StreamId(stream.id.clone());
    let source_id = switch_source_id(&stream.id);

    // 1. LiveKit egresses. A switch-only broadcast makes no LiveKit egress call at all: on
    //    a LiveKit without Redis ListEgress answers 500, which the circuit breaker counts as
    //    an outage, so three ended broadcasts within 30 s would block `create_room` for 30 s.
    //    With no open LiveKit recording row nothing is stopped explicitly: an HLS
    //    room-composite egress and a screen-share egress left after the host stopped a
    //    LiveKit recording are ended by `delete_room` (step 6).
    if ctx.sfu.supports_egress()
        && let Some(ref sfu_room_id) = stream.sfu_room_id
    {
        match mctx.db.get_recordings_for_stream(&stream.id).await {
            Ok(rows) => {
                crate::client::cleanup_livekit_egresses(ctx.sfu, &stream_id, sfu_room_id, &rows)
                    .await;
            }
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e,
                    "end: failed to read recordings for egress cleanup");
            }
        }
    }

    // 2-4. The recordings.
    let mut withheld_recordings = close_recordings(ctx, stream, &source_id, release).await;
    if let Some(pool) = ctx.payments_pool {
        // Dynamic TURN rows for this stream die here (fast path; the 60s
        // reaper is the backstop for crashed hosts and non-stream calls).
        // Best-effort like every media step: a missed revoke only costs one
        // row lifetime, never a stuck credential.
        if let Err(e) = mm_db::turn_db::revoke_turn_users_for_call(pool, &stream.id).await {
            tracing::warn!(stream_id = %stream.id, error = %e,
                "end: TURN row revoke failed, reaper will clean up");
        }
    }

    // The DB transition, before the switch source goes (see the doc comment: removing it
    // tells the viewers, and what they re-read must already say ended). Its error waits
    // until steps 5-6 have run: the media is cut whatever the database does — a
    // force-stopped broadcast must not keep reaching viewers until the sweep retries.
    let ended = match (cut_off, ctx.db_pool) {
        (Some(_), _) => Ok(true),
        (None, Some(pool)) => {
            let withhold = release == RecordingRelease::Withhold;
            ends_db::end_stream_if_active(pool, &stream.id, withhold, reason).await
        }
        (None, None) => mctx.db.end_stream_if_active(&stream_id).await,
    };

    // A record press that was on its way may have started another part since step 2. From
    // here on none can: a row is written only for an active stream.
    if let Some(pool) = ctx.db_pool
        && !open_recordings(pool, &stream.id).await.is_empty()
    {
        withheld_recordings.extend(close_recordings(ctx, stream, &source_id, release).await);
    }

    // 5. The switch source. After finalise: removing a source does not close its recorder.
    if let Some(switch) = ctx.switch
        && let Err(e) = switch_call(ctx.switch_call_timeout, switch.remove_source(&source_id)).await
    {
        tracing::warn!(stream_id = %stream.id, source = %source_id, error = %e,
            "end: mm-switch source removal failed");
    }

    // 6. The SFU room.
    if let Some(ref sfu_room_id) = stream.sfu_room_id
        && let Err(e) = ctx.sfu.delete_room(sfu_room_id).await
    {
        tracing::debug!(stream_id = %stream.id, error = %e, "end: SFU room delete failed");
    }

    // Said here too: whoever asked for the end may be gone.
    let ended = ended.inspect_err(|e| {
        tracing::warn!(stream_id = %stream.id, error = %e,
            "end: could not write the stream as ended; it stays live until the next end or the sweep");
    })?;
    if !ended {
        tracing::info!(stream_id = %stream.id,
            "end: stream was already ended; repeated the media cleanup only");
        return Ok(EndOutcome { ended_now: false, marker_written: false, withheld_recordings: Vec::new() });
    }

    // The numbers of a process start anew with it, so this one has not counted the stream.
    if cut_off.is_none() {
        mctx.metrics.streams_ended_total.inc();
        mctx.metrics.streams_active.dec();
        if stream.e2ee_enabled {
            mctx.metrics.streams_e2ee_active.dec();
        }
    }
    let marker_written = tell_everybody(ctx, stream, release, reason, cut_off).await;
    if let Some(pool) = ctx.db_pool
        && let Err(e) = ends_db::finished(pool, &stream.id).await
    {
        tracing::warn!(stream_id = %stream.id, error = %e,
            "end: finished, but it could not be noted; the next start of mm-core looks at it again");
    }
    Ok(EndOutcome { ended_now: true, marker_written, withheld_recordings })
}

/// The part of an end after the stream is written as ended and its media is gone. Returns
/// whether the terminal marker was written.
async fn tell_everybody(
    ctx: &EndContext<'_>,
    stream: &Stream,
    release: RecordingRelease,
    reason: Option<&str>,
    cut_off: Option<CutOff<'_>>,
) -> bool {
    let mctx = &ctx.marker;
    crate::late_announcement::is_out(&stream.id).await;
    let room = match mctx.db.get_room(stream.room_id).await {
        Ok(Some(room)) => room,
        Ok(None) => {
            tracing::error!(stream_id = %stream.id, "end: room row missing; cannot write terminal marker");
            return false;
        }
        Err(e) => {
            tracing::error!(stream_id = %stream.id, error = %e,
                "end: room lookup failed; terminal marker and feed events not written");
            return false;
        }
    };

    // Terminal marker: guaranteed-write path (ensure bot in room + retry + failure metric;
    // also clears the E2EE key state event). A Matrix failure never fails the end. An end that
    // was cut off is late: the room may show a newer broadcast by now, which stays.
    let marker_written = match cut_off {
        Some(end) if !end.shown_as_live => stream.ended_event_id.is_some(),
        _ => finalize_stream_marker_with_reason(mctx, stream, &room.matrix_room_id, reason)
            .await
            .is_some(),
    };

    // Newsfeed: flip the LIVE indicator off. `feed_started_event_id` (V023) threads an
    // `m.reference` so consumers can pair started↔ended.
    let now = stream.ended_at.unwrap_or_else(chrono::Utc::now);
    let duration_ms = now
        .signed_duration_since(stream.started_at)
        .num_milliseconds()
        .max(0);
    let feed_ended_content = events::build_feed_broadcast_ended(
        &stream.id,
        &stream.host_user_id,
        now.timestamp_millis(),
        duration_ms,
        stream.feed_started_event_id.clone(),
    );
    let ended_message =
        crate::matrix_writes::emit_feed_broadcast_ended(mctx, &room.matrix_room_id, &feed_ended_content);
    if let Err(e) = send_once(ctx, stream, cut_off, "ended", ended_message).await {
        tracing::warn!(
            stream_id = %stream.id,
            room_id = %room.matrix_room_id,
            error = %e,
            "end: failed to emit feed broadcast.ended event"
        );
    }

    let mut announced = Vec::new();
    if release == RecordingRelease::Publish
        && let Some(pool) = ctx.db_pool
    {
        announced =
            announce_ready_recordings(ctx, pool, stream, &room.matrix_room_id, duration_ms, cut_off)
                .await;
    }

    // Public catalogue (V070, C1): the live entry dies with the stream, and trending's
    // cached list with it.
    if let Some(pool) = ctx.db_pool
        && let Err(e) = mm_db::catalog_db::tombstone(
            pool,
            &mctx.matrix.server_name,
            "live",
            &stream.id,
        )
        .await
    {
        tracing::warn!(stream_id = %stream.id, error = %e, "catalogue live tombstone failed");
    }
    crate::catalogue::invalidate_trending(ctx.trending).await;

    // New-video follow fan-out (V065): the same content into the followers' own rooms.
    if let Some(state) = ctx.state {
        crate::follow_rooms::spawn_notify_new_videos(state, &stream.host_user_id, announced);
    }

    marker_written
}

/// Sends a message of an end and notes that it is out. One that was out when the end was cut
/// off does not go again.
async fn send_once(
    ctx: &EndContext<'_>,
    stream: &Stream,
    cut_off: Option<CutOff<'_>>,
    what: &str,
    message: impl Future<Output = Result<String, MMError>>,
) -> Result<(), MMError> {
    if cut_off.is_some_and(|end| end.sent.iter().any(|sent| sent == what)) {
        return Ok(());
    }
    message.await?;
    if let Some(pool) = ctx.db_pool
        && let Err(e) = ends_db::note_sent(pool, &stream.id, what).await
    {
        tracing::warn!(stream_id = %stream.id, what, error = %e, "end: could not note a message as sent");
    }
    Ok(())
}

/// Steps 2-4 of [`end_and_finalise_stream`]. Returns the recordings that were withheld.
async fn close_recordings(
    ctx: &EndContext<'_>,
    stream: &Stream,
    source_id: &str,
    release: RecordingRelease,
) -> Vec<String> {
    // Before the recorder is closed. A part that starts after that has a recorder of its own,
    // so it stays open for the second look.
    let open = match ctx.db_pool {
        Some(pool) => open_recordings(pool, &stream.id).await,
        None => Vec::new(),
    };
    // 2. Close the switch recorder before the row says `ready`. A live
    // captions VTT rendered from tap finals rides back here (None when the
    // stream never opted in or stayed silent).
    let mut live_vtt: Option<mm_core::switch_client::LiveVtt> = None;
    if let Some(switch) = ctx.switch {
        match switch_call_value(ctx.switch_call_timeout, switch.record_finalise(source_id, None)).await {
            Ok(closed) => {
                if let (Some(pool), Some(id)) = (ctx.db_pool, closed.failed_id()) {
                    mark_recording_failed(pool, &stream.id, id).await;
                }
                live_vtt = closed.live_vtt;
            }
            Err(e) => tracing::warn!(stream_id = %stream.id, source = %source_id, error = %e,
                "end: mm-switch record finalise failed"),
        }
    }

    // 3-4. Recording rows.
    let mut withheld_recordings = Vec::new();
    if let Some(pool) = ctx.db_pool {
        let finalised = mark_recordings_ready(pool, &stream.id, &open, release).await;
        if release == RecordingRelease::Withhold {
            withheld_recordings = finalised;
            withheld_recordings.extend(hide_closed_parts(pool, &stream.id).await);
        }
        if let Some(switch) = ctx.switch {
            track_switch_mp4s(pool, switch, &stream.id).await;
        }
        // Live captions VTT (P2): the switch rendered it from tap finals,
        // so mark the row ready directly — the worker only polls `pending`
        // and the enqueue below no-ops on the existing row. Must precede
        // the enqueue: a pending row first would invite a redundant worker
        // transcription over the same storage key.
        if let Some(vtt) = live_vtt {
            crate::caption_tracker::mark_live_vtt_ready(
                pool,
                &vtt.recording_id,
                &vtt.storage_key,
            )
            .await;
        }
        // Caption consent (V057): only schedule STT work when the streamer
        // opted in (per-broadcast override wins, else the creator default).
        // Unknown/error reads fail closed — no STT without a clear yes.
        match mm_db::captions_db::for_broadcast(pool, &stream.id).await {
            Ok(Some(b)) if b.opt_in.opted_in() => {
                crate::caption_tracker::enqueue_caption_jobs(pool, &stream.id).await;
            }
            Ok(_) => {
                tracing::info!(stream_id = %stream.id, "captions not opted in; skipping caption jobs");
            }
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e,
                    "caption consent unreadable; skipping caption jobs");
            }
        }
    }
    withheld_recordings
}

/// The recordings of this stream that are still open. None when that cannot be read.
async fn open_recordings(pool: &sqlx::PgPool, stream_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT id FROM mm_recordings WHERE stream_id = $1 AND status IN ('recording', 'paused')",
    )
    .bind(stream_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(stream_id = %stream_id, error = %e, "end: could not look for open recordings");
        Vec::new()
    })
}

/// Run one mm-switch call within `limit`; running out of time is an error like any other.
async fn switch_call(
    limit: Duration,
    call: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    tokio::time::timeout(limit, call)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} ms", limit.as_millis())))
}

/// [`switch_call`] for calls that return a value (record finalise hands
/// back the live VTT the switch rendered, if any).
pub(crate) async fn switch_call_value<T>(
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(limit, call)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} ms", limit.as_millis())))
}

/// The recorder gave up on this recording, so it must not become `ready`. Runs before
/// [`mark_recordings_ready`], which closes what is still open.
async fn mark_recording_failed(pool: &sqlx::PgPool, stream_id: &str, recording_id: &str) {
    if let Err(e) = fail_open_recording(pool, stream_id, recording_id).await {
        tracing::warn!(stream_id = %stream_id, recording_id = %recording_id, error = %e,
            "could not mark a recording as failed");
    }
}

/// SQL to `SET` when an open recording is closed. `completed_at` of a recording that is still
/// open says that its recorder gave up then ([`note_failed_recorder`]), so it is not complete.
pub(crate) const CLOSED: &str = "status = CASE WHEN completed_at IS NULL THEN 'ready' ELSE 'failed' END, \
     completed_at = COALESCE(completed_at, now())";

/// mm-switch says that the recorder of this recording gave up, and the recording is to go on in
/// a next part. It stays open until that starts, and is `failed` whoever closes it.
pub(crate) async fn note_failed_recorder(pool: &sqlx::PgPool, recording_id: &str) -> sqlx::Result<()> {
    let noted = sqlx::query(
        "UPDATE mm_recordings SET completed_at = now() \
         WHERE id = $1 AND status IN ('recording', 'paused') AND completed_at IS NULL",
    )
    .bind(recording_id)
    .execute(pool)
    .await?;
    if noted.rows_affected() > 0 {
        tracing::warn!(recording_id = %recording_id, "mm-switch could not finish this recording");
    }
    Ok(())
}

/// mm-switch says that the recorder of this recording gave up.
pub(crate) async fn fail_open_recording(
    pool: &sqlx::PgPool,
    stream_id: &str,
    recording_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_recordings SET status = 'failed', completed_at = now() \
         WHERE id = $1 AND stream_id = $2 AND status IN ('recording', 'paused')",
    )
    .bind(recording_id)
    .bind(stream_id)
    .execute(pool)
    .await?;
    tracing::warn!(stream_id = %stream_id, recording_id = %recording_id,
        "mm-switch could not finish this recording");
    Ok(())
}

/// Flip those of `ids` that are open (`recording` / `paused`) to `ready` (`failed` when their
/// recorder gave up) — and, with [`RecordingRelease::Withhold`], hide them in the same
/// statement. Returns their ids.
async fn mark_recordings_ready(
    pool: &sqlx::PgPool,
    stream_id: &str,
    ids: &[String],
    release: RecordingRelease,
) -> Vec<String> {
    let withhold = release == RecordingRelease::Withhold;
    let updated: Result<Vec<String>, _> = sqlx::query_scalar(&format!(
        "UPDATE mm_recordings SET {CLOSED}, \
             hidden = (hidden OR $2), \
             hidden_at = CASE WHEN $2 AND NOT hidden THEN now() ELSE hidden_at END \
         WHERE stream_id = $1 AND id = ANY($3) AND status IN ('recording', 'paused') \
         RETURNING id",
    ))
    .bind(stream_id)
    .bind(withhold)
    .bind(ids)
    .fetch_all(pool)
    .await;
    match updated {
        Ok(ids) => {
            if !ids.is_empty() {
                tracing::info!(stream_id = %stream_id, count = ids.len(), withheld = withhold,
                    "Auto-finalized recordings on stream end");
            }
            ids
        }
        Err(e) => {
            tracing::warn!(stream_id = %stream_id, error = %e, "end: failed to finalize recordings");
            Vec::new()
        }
    }
}

/// A broadcast has several parts on mm-switch when its recorder was lost on the way. Hide those
/// that were closed while the stream was live, which it still is here unless it had ended
/// before. Returns the ones that were not hidden yet.
async fn hide_closed_parts(pool: &sqlx::PgPool, stream_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "UPDATE mm_recordings r SET hidden = true, hidden_at = now() \
           FROM mm_streams s \
          WHERE r.stream_id = $1 AND r.egress_id LIKE 'mm-switch:%' \
            AND r.status IN ('ready', 'failed') AND NOT r.hidden \
            AND s.id = r.stream_id AND s.status = 'active' \
         RETURNING r.id",
    )
    .bind(stream_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::error!(stream_id = %stream_id, error = %e, "force-stop: could not hide the parts recorded before");
        Vec::new()
    })
}

/// Start MP4 rendition tracking for the stream's just-finalised mm-switch recordings (the
/// transcode runs async in mm-switch; see `mp4_tracker`). Must run after their rows are
/// closed: it matches `status = 'ready'`.
pub(crate) async fn track_switch_mp4s(pool: &sqlx::PgPool, switch: &Arc<SwitchClient>, stream_id: &str) {
    let rec_ids: Vec<String> = match sqlx::query_scalar(
        "UPDATE mm_recordings SET mp4_status = 'pending' \
         WHERE stream_id = $1 AND egress_id LIKE 'mm-switch:%' \
           AND status = 'ready' AND mp4_status = 'none' \
         RETURNING id",
    )
    .bind(stream_id)
    .fetch_all(pool)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(stream_id = %stream_id, error = %e, "end: failed to start MP4 tracking");
            return;
        }
    };
    for rec_id in rec_ids {
        tokio::spawn(crate::mp4_tracker::track_mp4_transcode(
            pool.clone(),
            switch.clone(),
            rec_id,
            crate::mp4_tracker::Pace::default(),
        ));
    }
}

/// Emit `feed.recording.available` for each of the stream's visible `ready` recordings
/// (never one a moderator hid) into the channel, and return them for the followers. Local
/// recordings get a thumbnail hint derived from `public_url` (Matrix-MXC thumbnails aren't
/// generated for them). Best-effort: failures are logged.
async fn announce_ready_recordings(
    ctx: &EndContext<'_>,
    pool: &sqlx::PgPool,
    stream: &Stream,
    matrix_room_id: &str,
    stream_duration_ms: i64,
    cut_off: Option<CutOff<'_>>,
) -> Vec<events::FeedRecordingAvailableContent> {
    let rows = match sqlx::query_as::<_, (String, Option<String>, Option<i64>, String, String, Option<i32>)>(
        "SELECT id, title, duration_ms, storage_key, storage_backend, min_tier_level \
         FROM mm_recordings \
         WHERE stream_id = $1 AND status = 'ready' AND hidden = false",
    )
    .bind(&stream.id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(stream_id = %stream.id, error = %e,
                "Failed to query finalized recordings for feed.recording.available emission");
            return Vec::new();
        }
    };
    // Ready caption tracks for this stream's recordings (V057): the feed
    // carries the summary alongside the thumbnail hint, but no caption link:
    // the event stays for good and links to captions end. Best-effort like
    // everything here — a captions table that predates V057 (or any query
    // failure) just means no summary.
    let captions: Vec<(String, String, Option<String>)> =
        match sqlx::query_as(
            "SELECT c.recording_id, c.lang, c.summary_text \
             FROM mm_recording_captions c JOIN mm_recordings r ON r.id = c.recording_id \
             WHERE r.stream_id = $1 AND c.status = 'ready' AND c.storage_key IS NOT NULL \
             ORDER BY c.recording_id, c.lang, c.kind",
        )
        .bind(&stream.id)
        .fetch_all(pool)
        .await
        {
            Ok(tracks) => tracks,
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e,
                    "Failed to query caption tracks for feed.recording.available emission");
                Vec::new()
            }
        };
    let public_url = ctx.public_url.trim_end_matches('/');
    let mut announced = Vec::with_capacity(rows.len());
    for (rec_id, title, rec_duration_ms, storage_key, storage_backend, min_tier_level) in rows {
        let thumbnail_url_hint = if storage_backend == "local" && !public_url.is_empty() {
            storage_key.rsplit('/').next().map(|filename| {
                let stem = filename
                    .strip_suffix(".webm")
                    .or_else(|| filename.strip_suffix(".mp4"))
                    .unwrap_or(filename);
                format!("{public_url}/_mm/recordings/{stem}.jpg")
            })
        } else {
            None
        };
        // Prefer the English summary; fall back to the first by (lang, kind).
        let mut summary: Option<String> = None;
        for (track_rec, lang, track_summary) in &captions {
            if *track_rec != rec_id {
                continue;
            }
            if let Some(s) = track_summary.as_deref().filter(|s| !s.is_empty())
                && (summary.is_none() || lang == "en")
            {
                summary = Some(s.to_string());
            }
        }
        let content = events::build_feed_recording_available(
            &stream.id,
            &rec_id,
            &stream.host_user_id,
            title.as_deref(),
            rec_duration_ms.unwrap_or(stream_duration_ms),
            thumbnail_url_hint,
            summary,
        );
        let message =
            crate::matrix_writes::emit_feed_recording_available(&ctx.marker, matrix_room_id, &content);
        if let Err(e) = send_once(ctx, stream, cut_off, &rec_id, message).await {
            tracing::warn!(stream_id = %stream.id, recording_id = %rec_id, error = %e,
                "Failed to emit feed recording.available event");
        }
        // Public catalogue (V070, C1): VOD entry for this recording, only when the
        // stream's room is a listed channel (its `kind=room` row exists; a failed
        // lookup writes nothing) and the stream, as stored now, is discoverable and
        // not E2EE: `stream` was read when the end began, and an unlist may have
        // landed since. A failed read writes nothing.
        let current = match ctx.marker.db.get_stream(&StreamId(stream.id.clone())).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(stream_id = %stream.id, error = %e,
                    "catalogue: stream re-read failed, no vod row");
                None
            }
        };
        if let Some(pool) = ctx.db_pool
            && let Some(stream) = current.as_ref()
            && stream.discoverable
            && !stream.e2ee_enabled
            && room_listed_for_vod(
                pool,
                &ctx.marker.matrix.server_name,
                matrix_room_id,
                &rec_id,
            )
            .await
        {
            let category_slug = match stream.category_id {
                Some(cid) => ctx.marker.db.get_categories().await.ok().and_then(|cats| {
                    cats.into_iter().find(|c| c.id == cid).and_then(|c| c.slug)
                }),
                None => None,
            };
            if let Some(entry) = mm_db::catalog_db::vod_entry(
                &ctx.marker.matrix.server_name,
                stream,
                &rec_id,
                title.as_deref(),
                min_tier_level,
                matrix_room_id,
                category_slug,
                content.thumbnail_url_hint.clone(),
            ) {
                let written = match mm_db::catalog_db::upsert_entry(pool, &entry).await {
                    // Its tier was read before the messages above: a gate may have come since.
                    // (`false`: the gate of a recording is in its row.)
                    Ok(()) => {
                        mm_db::catalog_db::sync_tiers(pool, &entry.origin_server, &rec_id, false)
                            .await
                            .map(|_| ())
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = written {
                    tracing::warn!(stream_id = %stream.id, recording_id = %rec_id, error = %e,
                        "catalogue vod upsert failed");
                }
            }
        }
        announced.push(content);
    }
    announced
}

/// Is `matrix_room_id` a listed channel of `origin` (so its recordings may be
/// catalogued)? Fails closed: a lookup error is logged and counts as "no".
async fn room_listed_for_vod(
    pool: &sqlx::PgPool,
    origin: &str,
    matrix_room_id: &str,
    recording_id: &str,
) -> bool {
    match mm_db::catalog_db::local_room_listed(pool, origin, matrix_room_id).await {
        Ok(listed) => {
            if !listed {
                tracing::debug!(
                    recording_id,
                    room_id = matrix_room_id,
                    "catalogue: room is not a listed channel, no vod row"
                );
            }
            listed
        }
        Err(e) => {
            tracing::warn!(
                recording_id,
                room_id = matrix_room_id,
                error = %e,
                "catalogue: channel lookup failed, no vod row"
            );
            false
        }
    }
}

/// Did a marker of this stream's start reach its room? Read fresh: the caller's copy may be older
/// than a late announcement. When it cannot be read: yes, so that the end is tried.
async fn was_announced(ctx: &MarkerContext<'_>, stream: &Stream) -> bool {
    let id = StreamId(stream.id.clone());
    let legacy = ctx.db.get_stream(&id).await.map(|s| s.and_then(|s| s.state_event_id));
    let current = ctx.db.get_stream_current_event_ids(&id).await.map(|(started, _)| started);
    !matches!((legacy, current), (Ok(None), Ok(None)))
}

/// Number of attempts for the terminal state-event write.
const TERMINAL_WRITE_ATTEMPTS: u32 = 3;

/// Backoff before retry `attempt + 1` (250 ms, then 1 s).
fn retry_backoff(attempt: u32) -> Duration {
    Duration::from_millis(250 * 4u64.pow(attempt))
}

/// Terminal Matrix write for a stream. MUST be the only place that emits
/// the ended marker. Returns the terminal state-event id when written.
///
/// Sequence:
/// 1. `ensure_bot_in_room` (warn-and-continue — the write is still
///    attempted so a transient invite failure can't lose the event when the
///    bot is in fact already a member). Only when the homeserver refuses the
///    invitation and the start was never announced
///    ([`crate::late_announcement`]) nothing is written;
/// 2. bump `mm_streams.marker_generation` so the terminal payload carries a
///    generation strictly greater than the active marker's;
/// 3. clear the per-stream E2EE key state event when applicable (moved here
///    from `end_stream` so moderation/admin/sweep ends clear it too);
/// 4. publish the explicit `status: "ended"` payload with 3-attempt retry;
///    success increments `mm_stream_terminal_events_total` and persists
///    `mm_streams.ended_event_id`; permanent failure increments
///    `mm_stream_terminal_event_failures_total` and returns `None` (the DB
///    end transition is never rolled back — clients reconcile via REST).
pub async fn finalize_stream_marker(
    ctx: &MarkerContext<'_>,
    stream: &Stream,
    matrix_room_id: &str,
) -> Option<String> {
    finalize_stream_marker_with_reason(ctx, stream, matrix_room_id, None).await
}

/// Stop every open recording for a stream and mark it ready, while the broadcast
/// itself may carry on.
///
/// For the demotion ladder, which stops recordings mid-broadcast (§17.4 — recording
/// is the one charge that keeps accruing after the broadcast ends). The end path does
/// the same steps for a whole broadcast (`end_and_finalise_stream` steps 1-3), with
/// the same bounded switch call and the same row update, so the two cannot drift.
///
/// `stop_sfu_egress` decides whether **LiveKit** recording egresses are stopped here.
/// The ladder passes `true`, because it must stop the recording and nothing else. The
/// first extraction dropped this step: on a legacy LiveKit recording the ladder marked
/// the row `ready` while the egress kept recording and uploading — the exact storage
/// charge `ReduceQuality` exists to stop.
pub async fn finalise_open_recordings(
    state: &SharedState,
    stream_id: &str,
    stop_sfu_egress: bool,
) -> u64 {
    let sfu: Option<&dyn mm_sfu::SfuAdapter> = if stop_sfu_egress && state.sfu.supports_egress() {
        Some(state.sfu.as_ref())
    } else {
        None
    };
    finalise_open_recordings_with(
        &state.db_pool,
        state.origin_switch_ref().map(|c| c.as_ref()),
        sfu,
        stream_id,
    )
    .await
}

/// [`finalise_open_recordings`] over the three things it actually needs, so it can be
/// tested without an `AppState` (30+ fields — see `tests/ladder_recording_test.rs`).
///
/// Each open recording is stopped by the system that is writing it: an
/// `mm-switch:{source}` egress by the switch (bounded like every end-path switch
/// call), anything else by the SFU (when `sfu` is given). Every step is best-effort and
/// independent: a switch or SFU that cannot be reached must not stop the rows being
/// closed, or a recording stuck in `recording` keeps its charge alive in the
/// operator's view forever. Returns rows closed.
pub async fn finalise_open_recordings_with(
    pool: &sqlx::PgPool,
    switch: Option<&mm_core::switch_client::SwitchClient>,
    sfu: Option<&dyn mm_sfu::SfuAdapter>,
    stream_id: &str,
) -> u64 {
    // Option<String>: egress_id is nullable (V007), and one NULL row must not fail the
    // whole fetch and leave every recording running.
    let open: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, egress_id FROM mm_recordings \
         WHERE stream_id = $1 AND status IN ('recording', 'paused')",
    )
    .bind(stream_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let ids: Vec<String> = open.iter().map(|(id, _)| id.clone()).collect();
    let mut live_vtts: Vec<mm_core::switch_client::LiveVtt> = Vec::new();
    for (id, eid) in open {
        let Some(eid) = eid else { continue };
        if let Some(source) = eid.strip_prefix("mm-switch:") {
            // Idempotent on 404, so finalising an already-finalised recording is a
            // no-op rather than an error — which is what lets the ladder retry.
            if let Some(switch) = switch {
                match switch_call_value(END_SWITCH_CALL_TIMEOUT, switch.record_finalise(source, Some(&id))).await {
                    Ok(closed) => {
                        if let Some(id) = closed.failed_id() {
                            mark_recording_failed(pool, stream_id, id).await;
                        }
                        live_vtts.extend(closed.live_vtt);
                    }
                    Err(e) => tracing::warn!(source = %source, error = %e,
                        "mm-switch record finalise failed"),
                }
            }
        } else if let Some(sfu) = sfu
            && let Err(e) = sfu.stop_egress(&eid).await
        {
            tracing::warn!(egress_id = %eid, error = %e,
                "failed to stop a recording egress");
        }
    }

    // Publish: the ladder stops a recording to stop its cost; the VOD stays the
    // broadcaster's, exactly as when the host stops it.
    let n = mark_recordings_ready(pool, stream_id, &ids, RecordingRelease::Publish).await.len() as u64;
    // Live tap finals rendered by the switch: mark ready directly (same
    // skip-the-worker reasoning as the host end path).
    for vtt in live_vtts {
        crate::caption_tracker::mark_live_vtt_ready(pool, &vtt.recording_id, &vtt.storage_key).await;
    }
    n
}

/// `finalize_stream_marker`, carrying an explanation for the viewer.
///
/// Separate entry point rather than a fourth parameter on the existing one: every
/// current caller ends a stream for a reason the viewer already knows (the host
/// pressed stop), and `None` at six call sites reads as noise. The demotion ladder
/// and moderation are the callers that have something to say.
pub async fn finalize_stream_marker_with_reason(
    ctx: &MarkerContext<'_>,
    stream: &Stream,
    matrix_room_id: &str,
    reason: Option<&str>,
) -> Option<String> {
    // 1. Bot membership first. Without it the PUT 403s and the old
    //    `let _ =` silently dropped the terminal event. The host is the
    //    natural inviter on every end path; when the host's account is
    //    unusable (e.g. deactivated by moderation) we still attempt the
    //    write directly — failure there is counted, not swallowed.
    if let Err(e) =
        crate::rooms::ensure_bot_in_room_cfg(ctx.matrix, &stream.host_user_id, matrix_room_id)
            .await
    {
        if crate::rooms::invites_refused_for(&e).is_some() && !was_announced(ctx, stream).await {
            tracing::info!(stream_id = %stream.id, room_id = %matrix_room_id,
                "finalize: over before it was announced; the room has nothing to take back");
            return None;
        }
        tracing::warn!(
            stream_id = %stream.id,
            room_id = %matrix_room_id,
            error = %e.0,
            "finalize: ensure_bot_in_room failed; attempting terminal write anyway"
        );
    }

    // 2. Monotonic marker generation for the terminal payload.
    let stream_id = StreamId(stream.id.clone());
    let generation = match ctx.db.bump_stream_marker_generation(&stream_id).await {
        Ok(g) => g.max(1) as u32,
        Err(e) => {
            tracing::warn!(
                stream_id = %stream.id,
                error = %e,
                "finalize: marker_generation bump failed; deriving from stream row"
            );
            (stream.marker_generation.max(0) as u32).saturating_add(1)
        }
    };

    // ADR-0011: a stream that started with a legacy write ends with one, and
    // its key is cleared under both names, even if the legacy contract was
    // retired in between.
    let with_legacy = crate::matrix_writes::legacy_for_stream(ctx, stream).await;

    // 3. Clear the E2EE key state event (best-effort, independent of the
    //    terminal marker outcome).
    if stream.e2ee_enabled {
        let clear = crate::matrix_writes::clear_stream_e2ee_key(ctx, matrix_room_id, stream).await;
        if let Some(e) = clear.first_error() {
            tracing::warn!(
                stream_id = %stream.id,
                room_id = %matrix_room_id,
                error = %e,
                "finalize: failed to clear E2EE key state event"
            );
        }
    }

    // 4. Terminal event with retry. Brief 8.1: the anchor write (the legacy
    //    name while one is written, else the current name) alone decides the
    //    return value, the success / failure metrics, the retry and the
    //    backoff. The other name gets one attempt after it; a failure there is
    //    counted (`mm_matrix_current_name_write_failures_total`) and logged,
    //    and never delays or fails an end that landed under the legacy name.
    let content = match reason {
        Some(r) => events::StreamEndedEventContent::new(&stream.id, generation).with_reason(r),
        None => events::StreamEndedEventContent::new(&stream.id, generation),
    };
    let names = crate::matrix_writes::write_names(ctx)
        .state_names(mm_core::event_namespace::EventSuffix::Stream, with_legacy);
    let Some((anchor, others)) = names.split_first() else {
        return None;
    };
    let mut anchor_result: Option<String> = None;
    for attempt in 0..TERMINAL_WRITE_ATTEMPTS {
        match crate::matrix_writes::send_state(
            ctx,
            matrix_room_id,
            &anchor.event_type,
            crate::matrix_writes::StatePayload::Ended(&content),
        )
        .await
        {
            Ok(event_id) => {
                ctx.metrics.stream_terminal_events_total.inc();
                let persisted = ctx.db.set_stream_ended_event_id(&stream_id, &event_id).await;
                let persisted_current = if anchor.legacy {
                    Ok(())
                } else {
                    ctx.db.set_stream_current_ended_event_id(&stream_id, &event_id).await
                };
                if let Err(e) = persisted.and(persisted_current) {
                    tracing::warn!(
                        stream_id = %stream.id,
                        event_type = %anchor.event_type,
                        error = %e,
                        "finalize: failed to persist ended_event_id"
                    );
                }
                anchor_result = Some(event_id);
                break;
            }
            Err(e) if attempt + 1 < TERMINAL_WRITE_ATTEMPTS => {
                tracing::warn!(
                    stream_id = %stream.id,
                    attempt,
                    event_type = %anchor.event_type,
                    error = %e,
                    "finalize: terminal state event write failed; retrying"
                );
                tokio::time::sleep(retry_backoff(attempt)).await;
            }
            Err(e) => {
                ctx.metrics.stream_terminal_event_failures_total.inc();
                tracing::error!(
                    stream_id = %stream.id,
                    room_id = %matrix_room_id,
                    event_type = %anchor.event_type,
                    error = %e,
                    "finalize: terminal state event PERMANENTLY failed — \
                     clients will reconcile via REST"
                );
            }
        }
    }
    // The current name, once. Nothing later rewrites a current-name marker
    // left `active` by a failure here: the next stream start in the room
    // replaces it, and until then content-capable readers see its stale
    // `updated_at_ms` and reconcile over REST.
    for name in others {
        match crate::matrix_writes::send_state(
            ctx,
            matrix_room_id,
            &name.event_type,
            crate::matrix_writes::StatePayload::Ended(&content),
        )
        .await
        {
            Ok(event_id) => {
                if let Err(e) = ctx.db.set_stream_current_ended_event_id(&stream_id, &event_id).await {
                    tracing::warn!(stream_id = %stream.id, error = %e,
                        "finalize: failed to persist current_ended_event_id");
                }
            }
            Err(e) => {
                crate::matrix_writes::note_current_name_failure(ctx, &name.event_type);
                tracing::warn!(
                    stream_id = %stream.id,
                    room_id = %matrix_room_id,
                    event_type = %name.event_type,
                    error = %e,
                    "finalize: terminal write under the current name failed (the legacy one \
                     decides the end)"
                );
            }
        }
    }
    anchor_result
}

/// The stream's ACTIVE marker as the room holds it now: the current name first, then the
/// legacy one (a stream started while the legacy contract was active has both; one started
/// after it was retired has only the current name). `None` when neither marker in the room
/// is this stream's (the room has none, or a newer stream's). An error only when no read
/// found it and a read failed.
pub async fn read_active_marker(
    ctx: &MarkerContext<'_>,
    stream_id: &str,
    matrix_room_id: &str,
) -> Result<Option<events::StreamEventContent>, MMError> {
    let names = crate::matrix_writes::write_names(ctx);
    let current = names.current(mm_core::event_namespace::EventSuffix::Stream);
    let legacy = mm_core::event_namespace::EventSuffix::Stream.legacy_name();
    let mut failure = None;
    for event_type in std::iter::once(current.as_str()).chain(legacy) {
        match ctx
            .hs_client
            .get_stream_state_of(matrix_room_id, event_type)
            .await
        {
            Ok(Some(marker)) if marker.stream_id == stream_id => return Ok(Some(marker)),
            Ok(_) => {}
            Err(e) => failure = Some(e),
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// Republish the ACTIVE marker for a stream (stream-info edit, `PATCH /streams/{id}`).
/// Host resume no longer calls this: it keeps the stored marker and its id.
///
/// Bumps `marker_generation`, stamps `updated_at_ms`/`started_at_ms` onto
/// the provided base content and publishes it under the names the stream's
/// writes use. Neither stored id moves: comments and reactions hang off
/// `state_event_id`, and moving only `current_state_event_id` would make the
/// stream look legacy-anchored ([`crate::matrix_writes::stream_is_legacy_anchored`]).
/// Returns `(event_id, generation)` on success; `None` on publish failure
/// (best-effort — an edit must not fail because the marker write did).
pub async fn republish_active_marker(
    ctx: &MarkerContext<'_>,
    stream: &Stream,
    matrix_room_id: &str,
    mut content: events::StreamEventContent,
) -> Option<(String, u32)> {
    let stream_id = StreamId(stream.id.clone());
    let generation = match ctx.db.bump_stream_marker_generation(&stream_id).await {
        Ok(g) => g.max(1) as u32,
        Err(e) => {
            tracing::warn!(
                stream_id = %stream.id,
                error = %e,
                "republish: marker_generation bump failed; deriving from stream row"
            );
            (stream.marker_generation.max(0) as u32).saturating_add(1)
        }
    };
    content.marker_generation = generation;
    content.started_at_ms = stream.started_at.timestamp_millis();
    content.updated_at_ms = chrono::Utc::now().timestamp_millis();

    // ADR-0011: both names while the stream's writes include the legacy one.
    let with_legacy = crate::matrix_writes::legacy_for_stream(ctx, stream).await;
    let write = crate::matrix_writes::write_state(
        ctx,
        matrix_room_id,
        crate::matrix_writes::write_names(ctx)
            .state_names(mm_core::event_namespace::EventSuffix::Stream, with_legacy),
        crate::matrix_writes::StatePayload::Active(&content),
    )
    .await;
    match write.anchor_id() {
        Some(event_id) => Some((event_id.to_string(), generation)),
        None => {
            tracing::warn!(
                stream_id = %stream.id,
                room_id = %matrix_room_id,
                error = ?write.first_error(),
                "republish: failed to publish the edited active marker"
            );
            None
        }
    }
}

/// What the SFU said about a stream's room, as the liveness sweep sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomLookup {
    /// The stream has no SFU room id.
    NoRoom,
    /// The SFU listed this many participants.
    Participants(usize),
    /// The SFU call failed: an error, a timeout, an open circuit. (LiveKit answers a room
    /// it does not know with an empty list — that is `Participants(0)`, not `Failed`.)
    Failed,
}

/// Ask the SFU about a stream's room.
pub async fn lookup_room(sfu: &dyn SfuAdapter, stream: &Stream) -> RoomLookup {
    match &stream.sfu_room_id {
        Some(room) => match sfu.list_participants(room).await {
            Ok(participants) => RoomLookup::Participants(participants.len()),
            Err(_) => RoomLookup::Failed,
        },
        None => RoomLookup::NoRoom,
    }
}

/// THE liveness rule of the auto-end sweep: a broadcast is occupied (live) when mm-switch is
/// carrying it (`switch_live == Some(true)`) or its LiveKit room has participants.
///
/// - `switch_live`: whether the switch lists an ACTIVE source `stream-{id}` for the
///   broadcast. The shipped host apps publish only to the switch, and LiveKit answers a room
///   it does not know with an empty list, so LiveKit alone would read every such broadcast
///   as empty. The switch marks a WebRTC publisher's source inactive when its connection
///   fails or closes, so an active WebRTC source means the host is publishing.
/// - `None` means the switch is not configured or its source list was unavailable this tick
///   (see [`switch_live_sources`]): LiveKit alone decides. So a switch outage longer than the
///   grace period still ends broadcasts — the switch carries all the media, nothing is live
///   without it — and `Some(false)` (the switch answered and does not carry it) is judged by
///   LiveKit the same way.
/// - LiveKit: only a room with participants counts. A missing or erroring room is empty — a
///   crashed host's room is deleted by LiveKit once everyone times out, and the grace window
///   absorbs transient SFU errors.
///
/// The one place this rule lives: change it here, nowhere else. (The broadcast-servers
/// collector raises no warning of its own about it: a broadcast the switch carries is live
/// by this rule, so there is nothing for a warning to disagree with.)
pub fn sweep_considers_occupied(room: RoomLookup, switch_live: Option<bool>) -> bool {
    switch_live == Some(true) || matches!(room, RoomLookup::Participants(n) if n > 0)
}

/// Time limit of the sweep's one mm-switch source listing per tick.
pub const SWITCH_LIST_TIMEOUT_SECS: u64 = 5;

/// The ids of the WebRTC publisher sources that `states`, one tick's source list of mm-switch
/// ([`switch_source_states_within`](crate::stream_pause::switch_source_states_within)), has as
/// active.
///
/// Only a source that is `active` AND of type `webrtc` counts. The switch clears a WebRTC
/// publisher source's `active` when its PeerConnection fails or closes, so "active" there
/// means the host is publishing. The legacy LiveKit-subscriber source
/// (`advertising.switch_legacy_lk_source`) sets `active` on its first track and never
/// clears it — counting it could keep a broadcast alive forever after a fatal LiveKit
/// disconnect — so a broadcast on that path keeps the LiveKit rule (the switch's own bot is a
/// participant in the LiveKit room). File sources are not publishers either.
pub fn switch_live_sources(states: &HashMap<String, SourceState>) -> HashSet<String> {
    states.iter().filter(|(_, state)| state.active).map(|(id, _)| id.clone()).collect()
}

/// Outcome of one liveness sweep tick.
#[derive(Debug, Default)]
pub struct SweepReport {
    /// Active streams examined this tick.
    pub checked: usize,
    /// Stream ids auto-ended this tick.
    pub ended: Vec<String>,
    /// Auto-ended streams whose terminal marker write permanently failed.
    pub marker_failures: usize,
    /// The subset of `ended` ended for running past `streaming.max_broadcast_secs`.
    pub over_max_duration: Vec<String>,
    /// The subset of `ended` ended for being paused past `streaming.auto_end_grace_secs`.
    pub ended_paused: Vec<String>,
}

/// The two rules one sweep tick enforces; `None` turns a rule off. They are independent:
/// pausing the liveness rule does not lift the duration cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepPolicy {
    /// End a stream not live for this long (`streaming.auto_end_grace_secs`).
    pub grace: Option<Duration>,
    /// End a stream this long after it started, live or not (`streaming.max_broadcast_secs`).
    pub max_broadcast: Option<Duration>,
}

impl SweepPolicy {
    /// Both rules from a config snapshot (`0` turns either off).
    pub fn from_config(cfg: &mm_core::config::Config) -> Self {
        Self {
            grace: sweep_grace(cfg),
            max_broadcast: match cfg.streaming.max_broadcast_secs {
                0 => None,
                secs => Some(Duration::from_secs(secs)),
            },
        }
    }

    /// Neither rule is on: a tick has nothing to do.
    pub fn is_off(&self) -> bool {
        self.grace.is_none() && self.max_broadcast.is_none()
    }
}

/// How long ago a stream started (zero if `started_at` is in the future).
fn broadcast_age(stream: &Stream) -> Duration {
    chrono::Utc::now()
        .signed_duration_since(stream.started_at)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

/// Most active streams one sweep tick examines (newest first).
pub const SWEEP_STREAM_LIMIT: u32 = 1000;

/// Liveness sweep state: per-stream "not live since" clocks (a stream the switch does
/// not carry, with an empty or missing SFU room).
///
/// In-memory only — a process restart resets the clocks, which at worst
/// delays an auto-end by one extra grace period (accepted trade-off).
#[derive(Default)]
pub struct StreamSweeper {
    empty_since: HashMap<String, Instant>,
    restarts: Restarts,
}

impl StreamSweeper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear every tracked "room empty since" clock.
    ///
    /// `empty_since` is only ever updated or pruned inside [`Self::run_once`]. Before
    /// `sweep_tick` existed, the disabled path (`streaming.auto_end_grace_secs == 0`)
    /// returned early WITHOUT calling `run_once` at all, so a clock started before the
    /// sweep was paused stayed frozen for as long as the pause lasted. Un-pausing later
    /// then saw `since.elapsed()` covering the entire paused interval too — long enough
    /// to blow past any grace window — and could auto-end a stream that had in fact
    /// reconnected normally while the sweep was off. `run_once` calls this on every tick
    /// with the liveness rule off, so a pause can never leave a stale clock behind.
    pub fn reset(&mut self) {
        self.empty_since.clear();
    }

    /// Number of rooms currently tracked with an "empty since" clock.
    ///
    /// Test-only visibility into the sweep's internal state (used by the DB-backed flow
    /// tests to assert `reset` actually clears the map rather than merely returning early).
    pub fn tracked(&self) -> usize {
        self.empty_since.len()
    }

    /// Run one sweep tick over every active stream, ending streams through the same path
    /// a host end uses ([`end_and_finalise_stream`]):
    ///
    /// - `policy.max_broadcast`: a stream that started longer ago than this is ended,
    ///   live or not (reported in `over_max_duration` too);
    /// - `policy.grace`: track how long each stream has been not live per
    ///   [`sweep_considers_occupied`] and end those whose time exceeded the grace. With
    ///   the rule off no clock is kept and the SFU is never asked.
    ///
    /// `live_sources` is the tick's [`switch_live_sources`]: the ids of the
    /// sources mm-switch lists as active, or `None` when the switch is not
    /// configured or its list was unavailable (then LiveKit alone decides).
    /// A stream whose source `stream-{id}` is in the set is live, so is a
    /// stream whose SFU room has participants; either clears its clock —
    /// resume within the grace window is never killed, and a broadcast
    /// published only to the switch (an empty or missing SFU room, which
    /// counts as empty) is never auto-ended while the switch carries it.
    pub async fn run_once(
        &mut self,
        ectx: &EndContext<'_>,
        live_sources: Option<&HashSet<String>>,
        policy: SweepPolicy,
    ) -> SweepReport {
        let mut report = SweepReport::default();
        if policy.grace.is_none() {
            // The liveness rule is paused: no clock may survive the pause.
            self.reset();
        }
        if policy.is_off() {
            return report;
        }
        let ctx = &ectx.marker;

        let streams = match ctx.db.list_all_active_streams(SWEEP_STREAM_LIMIT).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "stream sweep: failed to list active streams");
                return report;
            }
        };
        if streams.len() >= SWEEP_STREAM_LIMIT as usize {
            // The listing is newest first: what falls off are the OLDEST streams, the very
            // ones the duration cap targets.
            tracing::warn!(
                limit = SWEEP_STREAM_LIMIT,
                "stream sweep: active streams at the listing limit; the oldest are not examined this tick"
            );
        }
        report.checked = streams.len();

        let mut seen: HashSet<String> = HashSet::with_capacity(streams.len());
        for stream in &streams {
            seen.insert(stream.id.clone());

            // The duration cap first: it ends a stream whether or not it is live.
            if let Some(cap) = policy.max_broadcast
                && broadcast_age(stream) >= cap
            {
                tracing::info!(
                    stream_id = %stream.id,
                    host = %stream.host_user_id,
                    age_secs = broadcast_age(stream).as_secs(),
                    max_secs = cap.as_secs(),
                    "stream sweep: ending broadcast past streaming.max_broadcast_secs"
                );
                if let Some(outcome) = self.auto_end_stream(ectx, stream).await {
                    if outcome.ended_now {
                        report.ended.push(stream.id.clone());
                        report.over_max_duration.push(stream.id.clone());
                        if !outcome.marker_written {
                            report.marker_failures += 1;
                        }
                    }
                    self.empty_since.remove(&stream.id);
                }
                continue;
            }

            let Some(grace) = policy.grace else {
                continue;
            };
            let switch_live = live_sources.map(|live| live.contains(&switch_source_id(&stream.id)));

            // A marked (paused) stream is judged by its DB mark, which survives restarts:
            // no in-memory clock, and never ended while its source is live again.
            if let Some(paused_since) = stream.paused_since {
                self.empty_since.remove(&stream.id);
                // Live or unknown (switch list unreadable) both skip: a round that cannot
                // read the list changes nothing.
                if switch_live != Some(false) {
                    continue;
                }
                let paused_for = chrono::Utc::now()
                    .signed_duration_since(paused_since)
                    .to_std()
                    .unwrap_or(Duration::ZERO);
                if paused_for < grace {
                    continue;
                }
                tracing::info!(
                    stream_id = %stream.id,
                    host = %stream.host_user_id,
                    paused_secs = paused_for.as_secs(),
                    "stream sweep: auto-ending stream paused past the grace window"
                );
                if let Some(outcome) = self.auto_end_stream(ectx, stream).await
                    && outcome.ended_now
                {
                    mm_core::metrics_global::STREAM_PAUSE_SECONDS.observe(paused_for.as_secs_f64());
                    report.ended.push(stream.id.clone());
                    report.ended_paused.push(stream.id.clone());
                    if !outcome.marker_written {
                        report.marker_failures += 1;
                    }
                }
                continue;
            }

            let occupied =
                sweep_considers_occupied(lookup_room(ectx.sfu, stream).await, switch_live);

            if occupied {
                self.empty_since.remove(&stream.id);
                continue;
            }

            let since = *self
                .empty_since
                .entry(stream.id.clone())
                .or_insert_with(Instant::now);
            if since.elapsed() < grace {
                continue;
            }

            tracing::info!(
                stream_id = %stream.id,
                host = %stream.host_user_id,
                empty_secs = since.elapsed().as_secs(),
                "stream sweep: auto-ending stale stream (not live past grace window)"
            );
            match self.auto_end_stream(ectx, stream).await {
                Some(outcome) => {
                    if outcome.ended_now {
                        report.ended.push(stream.id.clone());
                        if !outcome.marker_written {
                            report.marker_failures += 1;
                        }
                    }
                    self.empty_since.remove(&stream.id);
                }
                None => {
                    // DB end failed; keep the clock so the next tick retries.
                }
            }
        }

        // Drop clocks for streams that are no longer active (host-ended,
        // moderated, etc. between ticks).
        self.empty_since.retain(|id, _| seen.contains(id));

        report
    }

    /// End one stream through the shared end path ([`end_and_finalise_stream`]). Returns
    /// `None` when the DB end transition failed (retry next tick). An outcome with
    /// `ended_now == false` means another end got there first: not reported as ended.
    async fn auto_end_stream(&self, ctx: &EndContext<'_>, stream: &Stream) -> Option<EndOutcome> {
        match end_and_finalise_stream(ctx, stream, RecordingRelease::Publish).await {
            Ok(outcome) => Some(outcome),
            Err(e) => {
                tracing::warn!(
                    stream_id = %stream.id,
                    error = %e,
                    "stream sweep: failed to mark stream ended; will retry next tick"
                );
                None
            }
        }
    }
}

/// The sweep's grace period from a config snapshot; `None` when the sweep is off (0).
pub fn sweep_grace(cfg: &mm_core::config::Config) -> Option<Duration> {
    match cfg.streaming.auto_end_grace_secs {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    }
}

/// One sweep tick, factored out of [`run_stream_sweep`] so it can be driven directly
/// against an `EndContext` over stubs in tests (`SharedState` is impractical to
/// construct there — see the module doc).
///
/// Reads both rules from `cfg` ([`SweepPolicy::from_config`]) and delegates to
/// [`StreamSweeper::run_once`] with the tick's `live_sources` (see
/// [`switch_live_sources`]; `None` = judge by LiveKit alone). With the liveness rule off
/// the tracked clocks are reset ([`StreamSweeper::reset`]); with both rules off the tick
/// returns without touching the DB at all.
pub async fn sweep_tick(
    cfg: &mm_core::config::Config,
    ctx: &EndContext<'_>,
    live_sources: Option<&HashSet<String>>,
    sweeper: &mut StreamSweeper,
) -> SweepReport {
    sweeper
        .run_once(ctx, live_sources, SweepPolicy::from_config(cfg))
        .await
}

/// One sweep tick over the shared handler state (called from the mm-server ticker).
/// Reads both rules from the live config each tick, so a change applies without a restart.
/// Then recordings that lost their recorder go on ([`crate::recording_restart`]), and ends that
/// were cut off are finished ([`finish_cut_off_ends`]), whatever the rules.
///
/// Lists mm-switch's sources at most once per tick: while the liveness rule is on (the
/// duration cap needs no liveness), or a recording is open. Otherwise a paused
/// liveness sweep never calls the switch.
pub async fn run_stream_sweep(state: &SharedState, sweeper: &mut StreamSweeper) -> SweepReport {
    let cfg = state.config();
    let liveness = sweep_grace(&cfg).is_some();
    // Before the list: a recording has its row after its recorder, so one that is read here
    // and has no recorder in the list has lost it.
    let recordings = crate::recording_restart::open(state).await;
    let switch = state.origin_switch_ref();
    let states = if liveness || !recordings.is_empty() {
        crate::stream_pause::switch_source_states_within(
            switch.map(|c| c.as_ref()),
            Duration::from_secs(SWITCH_LIST_TIMEOUT_SECS),
            "the sweep judges unmarked streams by LiveKit alone and leaves paused streams and recordings as they are",
        )
        .await
    } else {
        None
    };
    // "Unknown" (`None`) is never an empty set: an empty set says "the switch carries nothing".
    let live_sources = match (liveness, switch) {
        (false, _) => None,
        (true, Some(_)) => states.as_ref().map(switch_live_sources),
        // No switch configured: nothing is live there, so a paused stream still ends at
        // the limit. For an unmarked stream `None` and `Some(false)` judge the same.
        (true, None) => Some(HashSet::new()),
    };
    let ctx = EndContext::from_state(state, &cfg);
    let report = sweep_tick(&cfg, &ctx, live_sources.as_ref(), sweeper).await;
    if let Some(states) = &states {
        sweeper.restarts.run(state, recordings, states).await;
    }
    // Those that began before this start: the stop before it cut them off. The minute is for a
    // deployment that stops the old mm-core only when the new one runs.
    finish_cut_off_ends(&ctx, state.started_at.elapsed().max(Duration::from_secs(60))).await;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_grace_is_read_from_the_snapshot_and_zero_disables() {
        let mut c = mm_core::config::Config::default();
        c.streaming.auto_end_grace_secs = 0;
        assert_eq!(sweep_grace(&c), None);
        c.streaming.auto_end_grace_secs = 42;
        assert_eq!(sweep_grace(&c), Some(Duration::from_secs(42)));
    }

    #[test]
    fn sweep_policy_reads_both_rules_and_zero_turns_each_off() {
        let mut c = mm_core::config::Config::default();
        assert_eq!(
            SweepPolicy::from_config(&c),
            SweepPolicy {
                grace: Some(Duration::from_secs(600)),
                max_broadcast: Some(Duration::from_secs(12 * 3600)),
            }
        );
        c.streaming.auto_end_grace_secs = 0;
        let cap_only = SweepPolicy::from_config(&c);
        assert_eq!(cap_only.grace, None);
        assert!(!cap_only.is_off(), "the cap stays on while liveness is paused");
        c.streaming.max_broadcast_secs = 0;
        assert!(SweepPolicy::from_config(&c).is_off());
    }

    #[test]
    fn the_liveness_rule_table() {
        use RoomLookup::{Failed, NoRoom, Participants};
        // (LiveKit room, switch carries it, occupied)
        let table = [
            // The switch is not configured or its list was unavailable: LiveKit alone decides.
            (NoRoom, None, false),
            (Failed, None, false),
            (Participants(0), None, false),
            (Participants(1), None, true),
            // The switch answered and does not carry the broadcast: LiveKit alone decides.
            (NoRoom, Some(false), false),
            (Failed, Some(false), false),
            (Participants(0), Some(false), false),
            (Participants(1), Some(false), true),
            (Participants(2), Some(false), true),
            // The switch carries it: live, whatever LiveKit says (it answers [] for a room
            // it does not know, and a broadcast published only to the switch has none).
            (NoRoom, Some(true), true),
            (Failed, Some(true), true),
            (Participants(0), Some(true), true),
            (Participants(2), Some(true), true),
        ];
        for (room, switch_live, expected) in table {
            assert_eq!(
                sweep_considers_occupied(room, switch_live),
                expected,
                "room {room:?}, switch {switch_live:?}"
            );
        }
    }
}
