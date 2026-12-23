//! Starting a recording on mm-switch, or going on with a paused one.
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

use std::sync::Arc;
use std::time::Duration;

use mm_core::error::{ErrorCode, MMError};
use mm_core::switch_client::{RecordStartError, SwitchClient, switch_source_id};
use mm_db::models::Stream;
use sqlx::PgPool;

use crate::stream_lifecycle::{
    END_SWITCH_CALL_TIMEOUT, fail_open_recording, switch_call_value, track_switch_mp4s,
};

/// How often a start goes on under another id before it gives up.
const MAX_MOVES: u32 = 5;

/// Why nothing was started.
pub(crate) enum StartFailure {
    /// mm-switch does not have the stream: its host probably publishes through LiveKit.
    NoSource,
    Error(MMError),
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

pub(crate) struct RecordingStart {
    /// `None` with payments off: then no rows are kept, and mm-switch alone knows.
    pub pool: Option<PgPool>,
    pub switch: Arc<SwitchClient>,
    pub stream: Stream,
}

impl RecordingStart {
    /// Record the stream: go on with its open recording, or start the next part. Returns the
    /// id of the recording that is running now.
    ///
    /// Runs to its end even when the caller stops waiting (a host whose connection broke):
    /// half-way there is a recorder without a row.
    pub(crate) async fn run(self) -> Result<String, StartFailure> {
        tokio::spawn(async move { self.start().await }).await.unwrap_or_else(|e| Err(internal(e)))
    }

    async fn start(&self) -> Result<String, StartFailure> {
        // Read before anything starts: a recording whose tier is unknown must not be made.
        let min_tier_level = match &self.pool {
            Some(pool) => recording_min_tier(pool, &self.stream).await?,
            None => None,
        };
        let captions = self.wants_live_captions().await;
        let mut next_part = self.next_part().await?;
        let mut new_id = || {
            let id = format!("{}_rec{next_part}", self.stream.id);
            next_part += 1;
            id
        };
        let mut open = self.open_part().await?;
        let mut asked = open.clone().unwrap_or_else(&mut new_id);
        // The part that was open, once mm-switch has said that its file is complete. It is
        // closed together with the row of the next one, so a start that fails changes nothing.
        let mut complete: Option<String> = None;
        let (mut waits, mut moves, mut orphan_closed) = (0, 0, false);
        loop {
            let e = match self.ask(&asked, captions).await {
                Ok(()) if open.as_deref() == Some(&asked) => return self.resumed(asked).await,
                Ok(()) => return self.started(asked, complete, min_tier_level).await,
                Err(e) => e,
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
                    complete = complete.or(open.take_if(|id| *id == asked));
                    asked = new_id();
                }
                RecordStartError::RecorderOver { recording_id, failed, kept } if moves < MAX_MOVES => {
                    moves += 1;
                    if kept {
                        self.finalise(&recording_id).await.map_err(internal)?;
                    }
                    if failed && let Some(pool) = &self.pool {
                        fail_open_recording(pool, &self.stream.id, &recording_id).await?;
                    }
                    // The recorder of another part was only in the way: ask for the same again.
                    if recording_id == asked {
                        let part = open.take_if(|id| *id == asked);
                        if !failed {
                            complete = complete.or(part);
                        }
                        asked = new_id();
                    }
                }
                RecordStartError::OtherRunning { recording_id } if moves < MAX_MOVES => {
                    moves += 1;
                    if self.pool.is_none() {
                        asked = recording_id;
                        continue;
                    }
                    match self.status_once_written(&recording_id).await?.as_deref() {
                        // Another request started it.
                        Some("recording") => return Ok(recording_id),
                        Some("paused") => {
                            open = Some(recording_id.clone());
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
                RecordStartError::UnsupportedCodec(_) => {
                    // mm-switch looks at the codec only when it has no recorder, so the open
                    // part is over.
                    if let (Some(pool), Some(part)) = (&self.pool, complete.or(open)) {
                        close_part(pool, &part).await?;
                        track_switch_mp4s(pool, &self.switch, &self.stream.id).await;
                    }
                    return Err(MMError::api(
                        ErrorCode::InvalidRequest,
                        "This stream's video format cannot be recorded. Recording needs VP8; OBS sends H.264.",
                    )
                    .into());
                }
                e => {
                    if matches!(e, RecordStartError::NoAnswer(_)) && open.as_deref() != Some(&asked) {
                        self.discard(&asked).await;
                    }
                    return Err(internal(e));
                }
            }
        }
    }

    async fn ask(&self, recording_id: &str, captions: bool) -> Result<(), RecordStartError> {
        let source = switch_source_id(&self.stream.id);
        let request = self.switch.record_start_or_resume(&source, recording_id, captions);
        tokio::time::timeout(END_SWITCH_CALL_TIMEOUT, request).await.unwrap_or_else(|_| {
            let secs = END_SWITCH_CALL_TIMEOUT.as_secs();
            Err(RecordStartError::NoAnswer(format!("no answer within {secs} s")))
        })
    }

    async fn finalise(&self, recording_id: &str) -> Result<(), String> {
        let source = switch_source_id(&self.stream.id);
        let request = self.switch.record_finalise(&source, Some(recording_id));
        switch_call_value(END_SWITCH_CALL_TIMEOUT, request).await.map(|_| ())
    }

    /// mm-switch goes on with the open recording `id`.
    async fn resumed(&self, id: String) -> Result<String, StartFailure> {
        let Some(pool) = &self.pool else {
            return Ok(id);
        };
        let still_open = sqlx::query(
            "UPDATE mm_recordings SET status = 'recording'
              WHERE id = $1 AND status IN ('recording', 'paused')",
        )
        .bind(&id)
        .execute(pool)
        .await?
        .rows_affected()
            == 1;
        if still_open {
            tracing::info!(recording_id = %id, "mm-switch recording resumed");
            return Ok(id);
        }
        // The stream ended or the recording was deleted meanwhile.
        if let Err(e) = self.finalise(&id).await {
            tracing::warn!(recording_id = %id, error = %e, "a recording that is closed may still be running");
        }
        Err(MMError::api(ErrorCode::InvalidRequest, "this recording has ended; press record again").into())
    }

    /// mm-switch has started the new part `id`: write its row, and close the part before it.
    async fn started(
        &self,
        id: String,
        complete: Option<String>,
        min_tier_level: Option<i32>,
    ) -> Result<String, StartFailure> {
        let Some(pool) = &self.pool else {
            return Ok(id);
        };
        let failure = match self.write_row(pool, &id, complete.as_deref(), min_tier_level).await {
            Ok(true) => None,
            Ok(false) => Some(MMError::api(ErrorCode::InvalidRequest, "stream is not active")),
            // The row may be there all the same: written by another press, or by this one when
            // only the answer to the commit was lost.
            Err(e) => match status_of(pool, &self.stream.id, &id).await {
                Ok(Some(status)) if is_open(&status) => None,
                _ => Some(MMError::Database(e.to_string())),
            },
        };
        if let Some(failure) = failure {
            self.discard(&id).await;
            return Err(failure.into());
        }
        if complete.is_some() {
            track_switch_mp4s(pool, &self.switch, &self.stream.id).await;
        }
        tracing::info!(recording_id = %id, closed = ?complete, "mm-switch recording started");
        Ok(id)
    }

    /// False: the stream is not active any more, and nothing was written.
    async fn write_row(
        &self,
        pool: &PgPool,
        id: &str,
        complete: Option<&str>,
        min_tier_level: Option<i32>,
    ) -> sqlx::Result<bool> {
        let stream = &self.stream;
        let is_audio = stream.media_type == "audio";
        let mut tx = pool.begin().await?;
        if let Some(part) = complete {
            close_part(&mut *tx, part).await?;
        }
        // The lock on the stream's row makes this and the end of the stream take turns, so the
        // end finds every recording that is written here.
        let written = sqlx::query(
            "INSERT INTO mm_recordings (id, stream_id, room_id, host_user_id, status, media_type, storage_key, storage_backend, mime_type, title, egress_id, created_at, min_tier_level) \
             SELECT $1, s.id, s.room_id, s.host_user_id, 'recording', $3, $4, 'local', $5, $6, $7, now(), $8 \
               FROM mm_streams s WHERE s.id = $2 AND s.status = 'active' FOR SHARE \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(&stream.id)
        .bind(if is_audio { "audio" } else { "video" })
        .bind(format!("/data/recordings/{id}.webm"))
        .bind(if is_audio { "audio/webm" } else { "video/webm" })
        .bind(format!("Recording: {}", stream.title.as_deref().unwrap_or("Untitled")))
        // egress_id sentinel — distinguishes mm-switch recordings from LiveKit egress: the end
        // path's egress cleanup skips them and MP4 tracking picks them up.
        .bind(format!("mm-switch:{}", switch_source_id(&stream.id)))
        .bind(min_tier_level)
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

    /// Close the recorder of `id`, which gets no row, and have its files deleted: nobody would
    /// know about them.
    async fn discard(&self, id: &str) {
        if let Err(e) = self.finalise(id).await {
            // Then the files stay as well, and the next press finds this recording again.
            tracing::warn!(recording_id = %id, error = %e, "a recording without a row may still be running");
            return;
        }
        if let Some(pool) = &self.pool
            && let Err(e) = crate::recording_files::request_deletion_of_unknown(pool, id).await
        {
            tracing::warn!(recording_id = %id, error = %e, "the files of a recording without a row stay");
        }
    }

    /// The newest recording of the stream that mm-switch should be making, or that is paused.
    async fn open_part(&self) -> sqlx::Result<Option<String>> {
        let Some(pool) = &self.pool else {
            return Ok(None);
        };
        sqlx::query_scalar(
            "SELECT id FROM mm_recordings \
             WHERE stream_id = $1 AND status IN ('recording', 'paused') AND egress_id LIKE 'mm-switch:%' \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&self.stream.id)
        .fetch_optional(pool)
        .await
    }

    /// The number after the highest part this stream has, whatever became of that part. A part
    /// without a row whose files are still to be deleted counts too.
    async fn next_part(&self) -> sqlx::Result<i64> {
        let Some(pool) = &self.pool else {
            return Ok(1);
        };
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM mm_recordings WHERE stream_id = $1 \
             UNION ALL \
             SELECT recording_id FROM mm_recording_file_deletions WHERE recording_id LIKE $1 || '%'",
        )
        .bind(&self.stream.id)
        .fetch_all(pool)
        .await?;
        Ok(ids.iter().filter_map(|id| recording_part(&self.stream.id, id)).max().unwrap_or(0) + 1)
    }

    /// The status of a recording that mm-switch says is running. The request that started it
    /// may be about to write its row, so this waits a moment for it.
    async fn status_once_written(&self, recording_id: &str) -> sqlx::Result<Option<String>> {
        let Some(pool) = &self.pool else {
            return Ok(None);
        };
        for _ in 0..5 {
            let status = status_of(pool, &self.stream.id, recording_id).await?;
            if status.is_some() {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        status_of(pool, &self.stream.id, recording_id).await
    }

    /// Live captions consent rides record-start so the switch tap needs no extra round trip.
    /// Fail-closed: unreadable consent means no tap.
    async fn wants_live_captions(&self) -> bool {
        let Some(pool) = &self.pool else {
            return false;
        };
        let broadcast = mm_db::captions_db::for_broadcast(pool, &self.stream.id).await;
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

/// A part whose file is complete while its stream goes on becomes `ready`.
async fn close_part(db: impl sqlx::PgExecutor<'_>, recording_id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mm_recordings SET status = 'ready', completed_at = now() \
         WHERE id = $1 AND status IN ('recording', 'paused')",
    )
    .bind(recording_id)
    .execute(db)
    .await
    .map(|_| ())
}

/// The tier a new recording of `stream` is stored with: the strictest of the stream's own
/// tier, the gate its host put on it, and the host's default for recordings. `None` is free.
/// A gate row that is not the host's does not count.
pub(crate) async fn recording_min_tier(
    pool: &PgPool,
    stream: &Stream,
) -> Result<Option<i32>, MMError> {
    sqlx::query_scalar(
        "SELECT NULLIF(GREATEST(
             0,
             (SELECT min_tier_level FROM mm_streams WHERE id = $1),
             (SELECT min_tier_level FROM mm_content_gates
               WHERE content_type = 'stream' AND content_id = $1 AND creator_user_id = $2),
             (SELECT default_recording_min_tier FROM mm_creator_defaults
               WHERE creator_user_id = $2)
         ), 0)",
    )
    .bind(&stream.id)
    .bind(&stream.host_user_id)
    .fetch_one(pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))
}

/// The part number in an mm-switch recording id (`{stream}_rec{N}`).
pub(crate) fn recording_part(stream_id: &str, recording_id: &str) -> Option<i64> {
    recording_id.strip_prefix(stream_id)?.strip_prefix("_rec")?.parse().ok()
}
