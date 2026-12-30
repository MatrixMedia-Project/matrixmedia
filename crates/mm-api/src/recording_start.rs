//! Starting a recording on mm-switch, or going on with one: for the record button, and for
//! [`crate::recording_restart`].
//!
//! mm-switch writes a recording to one file. When its recorder is gone (mm-switch was
//! restarted) or gave up, the recording goes on in a new part (`_rec2`, `_rec3`, ...), so what
//! was recorded before is kept.
//!
//! The recorder is in mm-switch and the row is in the database, and a second press, a pause,
//! the end of the stream or a takedown may work on both at the same moment. So the rows follow
//! what mm-switch says it is doing:
//! - a row is written only for a recording that mm-switch has started, and only while its
//!   stream is active;
//! - a row that is closed is never opened again;
//! - a recorder that gets no row is closed.
//!
//! A press, a pause and an automatic restart also take turns ([`turn`]).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use mm_core::error::{ErrorCode, MMError};
use mm_core::switch_client::{
    FinalisedRecording, RecordStartError, RecordingFile, SwitchClient, switch_source_id,
};
use mm_db::models::Stream;
use sqlx::PgPool;

use crate::stream_lifecycle::{
    CLOSED, END_SWITCH_CALL_TIMEOUT, fail_open_recording, note_failed_recorder, switch_call_value,
    track_switch_mp4s,
};

/// The locks behind [`turn`], by stream, while somebody holds or awaits them.
static TURNS: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

/// How often a start goes on under another id before it gives up.
const MAX_MOVES: u32 = 5;

/// Why nothing was started.
pub(crate) enum StartFailure {
    /// mm-switch does not have the stream: its host probably publishes through LiveKit.
    NoSource,
    /// The stream ended meanwhile, or the recording was paused, closed or deleted, or somebody
    /// else goes on with it.
    Overtaken,
    /// The video of the stream cannot be recorded, now or later.
    NotRecordable(NotRecordable),
    Error(MMError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotRecordable {
    Codec,
    BFrames,
}

impl NotRecordable {
    /// For the host.
    pub(crate) fn error(self) -> MMError {
        MMError::api(
            ErrorCode::InvalidRequest,
            match self {
                Self::Codec => {
                    "This stream's video format cannot be recorded. Recording needs H.264, as OBS sends it, or VP8."
                }
                Self::BFrames => {
                    "This stream cannot be recorded because its encoder sends B-frames. \
                     Set B-frames to 0 in the encoder (in OBS: Settings, Output, Streaming) and start the stream again."
                }
            },
        )
    }
}

impl From<MMError> for StartFailure {
    fn from(e: MMError) -> Self {
        Self::Error(e)
    }
}

impl From<sqlx::Error> for StartFailure {
    fn from(e: sqlx::Error) -> Self {
        Self::Error(MMError::Database(e.to_string()))
    }
}

fn internal(e: impl std::fmt::Display) -> StartFailure {
    MMError::Internal(format!("mm-switch record failed: {e}")).into()
}

/// The recording of this stream is somebody's to change for as long as they keep this.
pub(crate) type Turn = tokio::sync::OwnedMutexGuard<()>;

/// Wait for the turn to press, pause or restart. Each of them changes mm-switch first and the
/// row afterwards, so two at once could leave the one saying `paused` and the other `recording`.
/// The end of the stream and a takedown do not wait here: they must not depend on a slow press.
pub(crate) async fn turn(stream_id: &str) -> Turn {
    lock_of(stream_id).lock_owned().await
}

/// `None`: somebody has the turn.
pub(crate) fn try_turn(stream_id: &str) -> Option<Turn> {
    lock_of(stream_id).try_lock_owned().ok()
}

fn lock_of(stream_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    turns.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = turns.get(stream_id).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::default();
    turns.insert(stream_id.to_owned(), Arc::downgrade(&lock));
    lock
}

pub(crate) struct RecordingStart {
    pub pool: PgPool,
    pub switch: Arc<SwitchClient>,
    pub stream: Stream,
}

/// A part whose row is open and whose recorder is not there any more.
#[derive(Debug, Clone)]
pub(crate) struct LostPart {
    pub id: String,
    pub recorder: LostRecorder,
}

/// What mm-switch says about the recorder of a [`LostPart`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LostRecorder {
    Gone,
    /// It is there, and was closed. Not final while somebody is closing it.
    Finished,
    /// It is there, and gave up.
    Failed,
}

/// The newest recording of the stream that mm-switch should be making, or that is paused.
#[derive(Debug, Clone, sqlx::FromRow)]
struct OpenPart {
    id: String,
    paused: bool,
}

/// The part that a new one goes on from.
struct Previous {
    id: String,
    /// Its row must still say `recording` when the new one is written down.
    must_run: bool,
}

impl RecordingStart {
    /// The host wants the stream recorded: go on with its open recording, or start the next
    /// part. Returns the id of the recording that is running now.
    ///
    /// Runs to its end even when the caller stops waiting (a host whose connection broke):
    /// half-way there is a recorder without a row.
    pub(crate) async fn press(self) -> Result<String, StartFailure> {
        let press = async move {
            let _turn = turn(&self.stream.id).await;
            self.start(None).await
        };
        tokio::spawn(press).await.unwrap_or_else(|e| Err(internal(e)))
    }

    /// The encoder of the stream has connected, and its host wants that recorded. `None`: the
    /// stream has a recording already. Whatever became of it was somebody's decision, so this
    /// starts none after it, and does not go on with it either.
    pub(crate) async fn first(self) -> Result<Option<String>, StartFailure> {
        let first = async move {
            let _turn = turn(&self.stream.id).await;
            if self.next_part().await? > 1 {
                return Ok(None);
            }
            self.start(None).await.map(Some)
        };
        tokio::spawn(first).await.unwrap_or_else(|e| Err(internal(e)))
    }

    /// Go on after a part that lost its recorder, unless anything has changed since that was
    /// seen. Nobody pressed a button for this, so whatever a person did meanwhile wins. The
    /// caller has the [`turn`].
    pub(crate) async fn go_on(self, part: LostPart) -> Result<String, StartFailure> {
        tokio::spawn(async move { self.start(Some(part)).await }).await.unwrap_or_else(|e| Err(internal(e)))
    }

    /// Close a part that lost its recorder, and do not go on.
    pub(crate) async fn give_up(&self, part: LostPart) -> Result<(), StartFailure> {
        self.put_away(&part).await?;
        close_parts(&self.pool, &self.stream.id, None).await?;
        track_switch_mp4s(&self.pool, &self.switch, &self.stream.id).await;
        Ok(())
    }

    /// Close the recorder of a part that ended by itself. True when it had failed. Its state in
    /// the source list is not final while somebody is closing it; this answer is, and there is
    /// none when somebody else has got it.
    async fn put_away(&self, part: &LostPart) -> Result<bool, StartFailure> {
        // Before mm-switch closes it and forgets about it: the answer can get lost.
        match part.recorder {
            LostRecorder::Gone => return Ok(false),
            LostRecorder::Failed => note_failed_recorder(&self.pool, &part.id).await?,
            LostRecorder::Finished => {}
        }
        let recorder = self.finalise(&part.id).await.map_err(internal)?;
        if !recorder.closed() {
            return Err(StartFailure::Overtaken);
        }
        let failed = recorder.failed();
        if failed {
            note_failed_recorder(&self.pool, &part.id).await?;
        } else if let Some(vtt) = recorder.live_vtt {
            crate::caption_tracker::mark_live_vtt_ready(&self.pool, &vtt.recording_id, &vtt.storage_key).await;
        }
        Ok(failed)
    }

    async fn start(&self, lost: Option<LostPart>) -> Result<String, StartFailure> {
        let Some(part) = lost else {
            let open = self.open_part().await?;
            let previous = open.clone().map(|part| Previous { id: part.id, must_run: false });
            return self.start_after(open, previous).await;
        };
        let failed = self.put_away(&part).await?;
        let previous = Previous { id: part.id.clone(), must_run: true };
        let started = self.start_after(None, Some(previous)).await;
        // Nobody goes on with it, so it is closed here.
        if failed && matches!(started, Err(StartFailure::Overtaken)) {
            fail_open_recording(&self.pool, &self.stream.id, &part.id).await?;
        }
        started
    }

    /// Go on with the part that is `open`, or else start the next one. A part that has no
    /// recorder any more is closed together with the row of the next one, so a start that fails
    /// changes nothing.
    async fn start_after(
        &self,
        mut open: Option<OpenPart>,
        previous: Option<Previous>,
    ) -> Result<String, StartFailure> {
        // Read before anything starts: a recording whose tier is unknown must not be made.
        let min_tier_level = recording_min_tier(&self.pool, &self.stream).await?;
        let captions = self.wants_live_captions().await;
        let mut next_part = self.next_part().await?;
        let mut new_id = || {
            let id = format!("{}_rec{next_part}", self.stream.id);
            next_part += 1;
            id
        };
        let mut asked = open.as_ref().map_or_else(&mut new_id, |part| part.id.clone());
        let by_itself = previous.as_ref().is_some_and(|part| part.must_run);
        let (mut waits, mut moves, mut orphan_closed) = (0, 0, false);
        loop {
            let e = match (self.ask(&asked, captions).await, open.as_ref().filter(|part| part.id == asked)) {
                (Ok(_), Some(part)) => return self.resumed(part).await,
                (Ok(file), None) => return self.started(asked, file, previous, min_tier_level).await,
                (Err(e), _) => e,
            };
            tracing::info!(stream_id = %self.stream.id, asked, answer = %e, "mm-switch does not record this part");
            match e {
                // The window where the host's local camera preview lights up (and the user can
                // tap REC) before the publish round trip and ICE gathering are done.
                RecordStartError::SourceNotFound(_) if waits < 4 => {
                    waits += 1;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                RecordStartError::SourceNotFound(_) => return Err(StartFailure::NoSource),
                RecordStartError::IdTaken(_) if moves < MAX_MOVES => {
                    moves += 1;
                    asked = new_id();
                }
                RecordStartError::RecorderOver { recording_id, failed, kept } if moves < MAX_MOVES => {
                    moves += 1;
                    if failed {
                        note_failed_recorder(&self.pool, &recording_id).await?;
                    }
                    if kept {
                        self.finalise(&recording_id).await.map_err(internal)?;
                    }
                    // The recorder of another part was only in the way: ask for the same again.
                    if recording_id == asked {
                        asked = new_id();
                    }
                }
                RecordStartError::OtherRunning { .. } if by_itself => return Err(StartFailure::Overtaken),
                RecordStartError::OtherRunning { recording_id } if moves < MAX_MOVES => {
                    moves += 1;
                    match self.status_once_written(&recording_id).await?.as_deref() {
                        // Another request started it.
                        Some("recording") => return Ok(recording_id),
                        Some("paused") => {
                            open = Some(OpenPart { id: recording_id.clone(), paused: true });
                            asked = recording_id;
                        }
                        // Closed here, so its recorder should have been closed as well.
                        Some(_) if !orphan_closed => {
                            orphan_closed = true;
                            self.finalise(&recording_id).await.map_err(internal)?;
                        }
                        _ => return Err(internal(format!("{recording_id} is running, and is not known"))),
                    }
                }
                RecordStartError::UnsupportedCodec(_) | RecordStartError::BFrames(_) => {
                    // mm-switch looks at the codec only when it has no recorder, so the open
                    // part is over.
                    close_parts(&self.pool, &self.stream.id, None).await?;
                    track_switch_mp4s(&self.pool, &self.switch, &self.stream.id).await;
                    if let Some(Previous { id, must_run: true }) = &previous {
                        log_stopped(id, &self.stream.id, "its video cannot be recorded any more");
                    }
                    let why = match e {
                        RecordStartError::BFrames(_) => NotRecordable::BFrames,
                        _ => NotRecordable::Codec,
                    };
                    crate::ingest_recording::note_not_recordable(&self.pool, &self.stream, why).await;
                    return Err(StartFailure::NotRecordable(why));
                }
                e => {
                    if matches!(e, RecordStartError::NoAnswer(_)) {
                        match open.filter(|part| part.id == asked) {
                            Some(part) => self.undo(&part).await,
                            None => self.discard(&asked).await,
                        }
                    }
                    return Err(internal(e));
                }
            }
        }
    }

    async fn ask(&self, recording_id: &str, captions: bool) -> Result<RecordingFile, RecordStartError> {
        let source = switch_source_id(&self.stream.id);
        let request = self.switch.record_start_or_resume(&source, recording_id, captions);
        tokio::time::timeout(END_SWITCH_CALL_TIMEOUT, request).await.unwrap_or_else(|_| {
            let secs = END_SWITCH_CALL_TIMEOUT.as_secs();
            Err(RecordStartError::NoAnswer(format!("no answer within {secs} s")))
        })
    }

    async fn finalise(&self, recording_id: &str) -> Result<FinalisedRecording, String> {
        let source = switch_source_id(&self.stream.id);
        let request = self.switch.record_finalise(&source, Some(recording_id));
        switch_call_value(END_SWITCH_CALL_TIMEOUT, request).await
    }

    /// The press for this part ends with an error, so nothing must run that did not before: a
    /// part that was paused, or one that was closed or deleted meanwhile.
    async fn undo(&self, part: &OpenPart) {
        if let Ok(status) = status_of(&self.pool, &self.stream.id, &part.id).await
            && !status.as_deref().is_some_and(is_open)
        {
            return self.discard(&part.id).await;
        }
        let source = switch_source_id(&self.stream.id);
        if part.paused
            && let Err(e) = switch_call_value(END_SWITCH_CALL_TIMEOUT, self.switch.record_pause(&source)).await
        {
            tracing::warn!(recording_id = %part.id, error = %e, "a paused recording may be running");
        }
    }

    /// mm-switch goes on with the open recording `part`.
    async fn resumed(&self, part: &OpenPart) -> Result<String, StartFailure> {
        let id = part.id.clone();
        // It has a recorder again, whatever was noted about the one before.
        let updated = sqlx::query(
            "UPDATE mm_recordings SET status = 'recording', completed_at = NULL
              WHERE id = $1 AND status IN ('recording', 'paused')",
        )
        .bind(&id)
        .execute(&self.pool)
        .await;
        if updated.is_err() {
            self.undo(part).await;
        }
        if updated?.rows_affected() == 1 {
            tracing::info!(recording_id = %id, "mm-switch recording resumed");
            return Ok(id);
        }
        // The stream ended or the recording was deleted meanwhile.
        self.discard(&id).await;
        Err(MMError::api(ErrorCode::InvalidRequest, "this recording has ended; press record again").into())
    }

    /// mm-switch has started the new part `id`: write its row, and close the parts before it.
    async fn started(
        &self,
        id: String,
        file: RecordingFile,
        previous: Option<Previous>,
        min_tier_level: Option<i32>,
    ) -> Result<String, StartFailure> {
        let written = self.write_row(&id, file, previous, min_tier_level).await;
        let failure = match written {
            Ok(true) => None,
            Ok(false) => Some(StartFailure::Overtaken),
            // The row may be there all the same: written by another press, or by this one when
            // only the answer to the commit was lost.
            Err(e) => match status_of(&self.pool, &self.stream.id, &id).await {
                Ok(Some(status)) if is_open(&status) => None,
                _ => Some(e.into()),
            },
        };
        if let Some(failure) = failure {
            self.discard(&id).await;
            return Err(failure);
        }
        track_switch_mp4s(&self.pool, &self.switch, &self.stream.id).await;
        tracing::info!(recording_id = %id, "mm-switch recording started");
        Ok(id)
    }

    /// False: the stream is not active any more, or the previous part is not running any more.
    /// Then nothing was written.
    async fn write_row(
        &self,
        id: &str,
        file: RecordingFile,
        previous: Option<Previous>,
        min_tier_level: Option<i32>,
    ) -> sqlx::Result<bool> {
        let stream = &self.stream;
        let is_audio = stream.media_type == "audio";
        let mut tx = begin_row(&self.pool).await?;
        if let Some(Previous { id: part, must_run: true }) = &previous {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM mm_recordings WHERE id = $1 FOR UPDATE")
                    .bind(part)
                    .fetch_optional(&mut *tx)
                    .await?;
            if status.as_deref() != Some("recording") {
                // By a press that goes on with the same new part, perhaps.
                let status = status_of(&mut *tx, &stream.id, id).await?;
                return Ok(status.is_some_and(|status| is_open(&status)));
            }
        }
        // The recorder of the source is making this one now, so the others have none.
        close_parts(&mut *tx, &stream.id, Some(id)).await?;
        // The lock on the stream's row makes this and the end of the stream take turns, so the
        // end finds every recording that is written here.
        let written = sqlx::query(&format!(
            "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key, storage_backend, mime_type, title, egress_id, created_at, min_tier_level, hidden, hidden_at) \
             SELECT $1, s.id, s.room_id, s.host_user_id, 'recording', $3, $4, 'local', $5, $6, $7, now(), NULLIF(GREATEST($8, {TIER_NOW}), 0), h.hidden, CASE WHEN h.hidden THEN now() END \
               FROM mm_streams s, \
                    (SELECT EXISTS (SELECT 1 FROM mm_recordings WHERE id = $9 AND hidden) AS hidden) h \
              WHERE s.id = $2 AND s.status = 'active' FOR SHARE OF s \
             ON CONFLICT (id) DO NOTHING",
        ))
        .bind(id)
        .bind(&stream.id)
        .bind(if is_audio { "audio" } else { "video" })
        .bind(format!("/data/recordings/{id}.webm"))
        .bind(crate::recording_format::mime_type(file, is_audio))
        .bind(format!("Recording: {}", stream.title.as_deref().unwrap_or("Untitled")))
        // egress_id sentinel — distinguishes mm-switch recordings from LiveKit egress: the end
        // path's egress cleanup skips them and MP4 tracking picks them up.
        .bind(format!("mm-switch:{}", switch_source_id(&stream.id)))
        .bind(min_tier_level)
        // A moderator who hid the part before has hidden this recording.
        .bind(previous.as_ref().map(|part| &part.id))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        // Not written, but open: another press was first.
        let open = written
            || status_of(&mut *tx, &stream.id, id).await?.is_some_and(|status| is_open(&status));
        if open {
            tx.commit().await?;
        }
        Ok(open)
    }

    /// Close the recorder of `id`, which has no open row, and have its files deleted when there
    /// is no row at all or a deleted one: nobody would know about them.
    async fn discard(&self, id: &str) {
        if let Err(e) = self.finalise(id).await {
            tracing::warn!(recording_id = %id, error = %e, "a recording without an open row may still be running");
            return;
        }
        if let Err(e) = crate::recording_files::request_deletion_of_unknown(&self.pool, id).await {
            tracing::warn!(recording_id = %id, error = %e, "the files of a recording nobody knows stay");
        }
    }

    async fn open_part(&self) -> sqlx::Result<Option<OpenPart>> {
        sqlx::query_as(
            "SELECT id, status = 'paused' AS paused FROM mm_recordings \
             WHERE stream_id = $1 AND status IN ('recording', 'paused') AND egress_id LIKE 'mm-switch:%' \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&self.stream.id)
        .fetch_optional(&self.pool)
        .await
    }

    /// The number after the highest part this stream has, whatever became of that part. A part
    /// without a row whose files are still to be deleted counts too.
    async fn next_part(&self) -> sqlx::Result<i64> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM mm_recordings WHERE stream_id = $1 \
             UNION ALL \
             SELECT recording_id FROM mm_recording_file_deletions WHERE recording_id LIKE $1 || '%'",
        )
        .bind(&self.stream.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.iter().filter_map(|id| recording_part(&self.stream.id, id)).max().unwrap_or(0) + 1)
    }

    /// The status of a recording that mm-switch says is running. The request that started it
    /// may be about to write its row, so this waits a moment for it.
    async fn status_once_written(&self, recording_id: &str) -> sqlx::Result<Option<String>> {
        for _ in 0..5 {
            let status = status_of(&self.pool, &self.stream.id, recording_id).await?;
            if status.is_some() {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        status_of(&self.pool, &self.stream.id, recording_id).await
    }

    /// Live captions consent rides record-start so the switch tap needs no extra round trip.
    /// Fail-closed: unreadable consent means no tap.
    async fn wants_live_captions(&self) -> bool {
        let broadcast = mm_db::captions_db::for_broadcast(&self.pool, &self.stream.id).await;
        broadcast.is_ok_and(|b| b.is_some_and(|b| b.opt_in.opted_in()))
    }
}

fn is_open(status: &str) -> bool {
    matches!(status, "recording" | "paused")
}

async fn status_of(
    db: impl sqlx::PgExecutor<'_>,
    stream_id: &str,
    recording_id: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT status FROM mm_recordings WHERE id = $1 AND stream_id = $2")
        .bind(recording_id)
        .bind(stream_id)
        .fetch_optional(db)
        .await
}

/// For the operator: nobody goes on with this recording, and its stream does.
pub(crate) fn log_stopped(recording_id: &str, stream_id: &str, why: &str) {
    tracing::error!(recording_id, stream_id, why, "a recording has stopped while its stream goes on");
}

/// Close every open part that mm-switch made of this stream, but `running`, while the stream
/// goes on.
async fn close_parts(
    db: impl sqlx::PgExecutor<'_>,
    stream_id: &str,
    running: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(&format!(
        "UPDATE mm_recordings SET {CLOSED} \
         WHERE stream_id = $1 AND id IS DISTINCT FROM $2 \
           AND status IN ('recording', 'paused') AND egress_id LIKE 'mm-switch:%'",
    ))
    .bind(stream_id)
    .bind(running)
    .execute(db)
    .await
    .map(|_| ())
}

/// SQL: the tier that a new recording of the stream `s` needs now: the strictest of the
/// stream's own tier, the gate its host put on it, and the host's default for recordings. NULL
/// and 0 are free. A gate row that is not the host's does not count.
pub(crate) const TIER_NOW: &str = "GREATEST(s.min_tier_level,
    (SELECT g.min_tier_level FROM mm_content_gates g
      WHERE g.content_type = 'stream' AND g.content_id = s.id AND g.creator_user_id = s.host_user_id),
    (SELECT d.default_recording_min_tier FROM mm_creator_defaults d
      WHERE d.creator_user_id = s.host_user_id))";

/// Begin the transaction that writes the row of a new recording with [`TIER_NOW`]. Saving a
/// gate raises the tier of the recordings there are, so it must come before this row reads the
/// gate or after the row is there: no gate is saved during this transaction. Nothing else is
/// locked before, so the two cannot wait for each other.
pub(crate) async fn begin_row(
    pool: &PgPool,
) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE mm_content_gates IN SHARE MODE").execute(&mut *tx).await?;
    Ok(tx)
}

/// The tier of a new recording of `stream`, `None` when it is free. For a look before anything
/// starts: the row gets [`TIER_NOW`] as well, because a gate can come while it starts.
pub(crate) async fn recording_min_tier(
    pool: &PgPool,
    stream: &Stream,
) -> Result<Option<i32>, MMError> {
    sqlx::query_scalar(&format!("SELECT NULLIF({TIER_NOW}, 0) FROM mm_streams s WHERE s.id = $1"))
        .bind(&stream.id)
        .fetch_one(pool)
        .await
        .map_err(|e| MMError::Database(e.to_string()))
}

/// The part number in an mm-switch recording id (`{stream}_rec{N}`).
pub(crate) fn recording_part(stream_id: &str, recording_id: &str) -> Option<i64> {
    recording_id.strip_prefix(stream_id)?.strip_prefix("_rec")?.parse().ok()
}
