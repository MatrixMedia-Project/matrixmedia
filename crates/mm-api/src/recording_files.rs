//! Deleting a recording. For everyone it is gone at once; its files are on the media server,
//! which may be down or still busy with them (it makes the MP4 after the recording ended). So
//! the request to delete them is stored with the new status, and repeated until mm-switch says
//! they are gone.
//!
//! A recording that is still being made cannot be deleted ([`Deletion`]): its files would come
//! back. Every way to delete one is here, [`delete_recording`] and [`delete_older_than`], and
//! checks that ([`RUNNING`]).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use mm_core::error::{ErrorCode, MMError};
use mm_core::switch_client::{RecordingDeletion, SwitchClient};
use mm_core::types::StreamId;
use mm_db::models::Recording;
use sqlx::PgPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::egresses_to_stop;
use crate::state::SharedState;
use crate::stream_lifecycle::{END_SWITCH_CALL_TIMEOUT, switch_call_value};

/// How often the stored requests are looked at. A request that failed waits longer ([`IS_DUE`]).
const EVERY: Duration = Duration::from_secs(60);
/// So many requests in one pass, and no new one after this long.
const BATCH: i64 = 200;
const PASS_WITHIN: Duration = Duration::from_secs(120);
/// SQL: may the request `d` be tried now? After a failure it waits 5 minutes, then twice as
/// long every time, up to 6 hours. It is never given up.
const IS_DUE: &str = "(d.last_attempt_at IS NULL OR d.last_attempt_at <= now()
     - LEAST(interval '5 minutes' * power(2, LEAST(GREATEST(d.attempts, 1), 20) - 1), interval '6 hours'))";
/// A request this old is a problem for the operator.
const OVERDUE_DAYS: i64 = 2;
/// The retention cleanup deletes so many recordings at once, and so many times this in one go.
const CLEANUP_BATCH: i64 = 1000;
const CLEANUP_BATCHES: usize = 100;
/// How long to wait for one answer. Deleting a few files takes no time; a longer silence means
/// the media server is in trouble.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// SQL: is the recording `r` being made? One that was left open by a stream that has ended is
/// not.
const RUNNING: &str = "(r.status IN ('recording', 'paused')
     AND EXISTS (SELECT 1 FROM mm_streams s WHERE s.id = r.stream_id AND s.status = 'active'))";

/// Who may delete a recording that is being made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deletion {
    /// Its host, an administrator, the retention cleanup: nobody. The stream ends first.
    Finished,
    /// A moderator: the recording is stopped, and then deleted.
    Takedown,
}

/// Delete `recording`: status, captions in the making, search and files.
pub(crate) async fn delete_recording(
    state: &SharedState,
    recording: &Recording,
    how: Deletion,
) -> Result<(), MMError> {
    let id = &recording.id;
    let switch = switch_with_files(state, &recording.storage_backend);
    let mut stopped = false;
    let mut marked = mark_deleted(state, recording, how, switch.is_some(), &mut stopped).await;
    // Its recorder is gone now. A row that still said `recording` would go on by itself.
    if stopped && let Err(MMError::Database(e)) = &marked {
        tracing::warn!(recording_id = %id, error = %e, "takedown: could not delete a stopped recording; trying once more");
        marked = mark_deleted(state, recording, how, switch.is_some(), &mut stopped).await;
    }
    marked?;
    // Out of search too (best-effort).
    crate::catalogue::on_recordings_deleted(state, std::slice::from_ref(id)).await;
    match switch {
        Some(switch) => {
            let (pool, id) = (state.signup_pool.clone(), id.clone());
            tokio::spawn(async move { delete_files(&pool, &switch, &id).await });
        }
        None => delete_without_switch(id, &recording.storage_backend, &recording.storage_key).await,
    }
    Ok(())
}

/// The status of `recording` and what goes with it, in one transaction. `stopped`: a takedown
/// has stopped its recorder.
async fn mark_deleted(
    state: &SharedState,
    recording: &Recording,
    how: Deletion,
    on_switch: bool,
    stopped: &mut bool,
) -> Result<(), MMError> {
    let id = &recording.id;
    let db = |e: sqlx::Error| MMError::Database(e.to_string());
    // The row is locked from the look at its status to the change, also while a takedown waits
    // for mm-switch: a press, a pause or the end of the stream comes before or after.
    let mut tx = state.signup_pool.begin().await.map_err(db)?;
    let row: Option<(bool, bool)> = sqlx::query_as(&format!(
        "SELECT {RUNNING},
                NOT EXISTS (SELECT 1 FROM mm_recordings n
                             WHERE n.stream_id = r.stream_id AND n.status IN ('recording', 'paused')
                               AND n.created_at > r.created_at)
           FROM mm_recordings r WHERE r.id = $1 AND r.status <> 'deleted' FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((running, newest)) = row else {
        // The second time: only the answer to the commit was lost.
        return match *stopped {
            true => Ok(()),
            false => Err(MMError::api(ErrorCode::NotFound, "recording not found")),
        };
    };
    match how {
        Deletion::Finished if running => {
            return Err(MMError::api(
                ErrorCode::StreamActive,
                "This recording is still running. End the stream first, then delete it.",
            ));
        }
        // An older part that was left open is not the one that runs, and an older mm-switch
        // would close the one that does.
        Deletion::Takedown if running && newest && !*stopped => {
            stop(state, recording).await?;
            *stopped = true;
        }
        _ => {}
    }
    sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    end_captions_and_files(&mut tx, std::slice::from_ref(id), on_switch).await.map_err(db)?;
    tx.commit().await.map_err(db)
}

/// Delete every recording that was made before `cutoff`, but not one that is still being made.
/// Returns how many are deleted now. Their files follow with [`delete_pending`].
pub(crate) async fn delete_older_than(
    state: &SharedState,
    cutoff: DateTime<Utc>,
) -> Result<usize, MMError> {
    let mut deleted = 0;
    for _ in 0..CLEANUP_BATCHES {
        match delete_some_older_than(state, cutoff).await {
            Ok(0) => return Ok(deleted),
            Ok(n) => deleted += n,
            // What is deleted stays deleted, and the caller must learn about it.
            Err(e) if deleted > 0 => {
                tracing::warn!(deleted, error = %e, "the retention cleanup ended early");
                return Ok(deleted);
            }
            Err(e) => return Err(MMError::Database(e.to_string())),
        }
    }
    tracing::warn!(deleted, "the retention cleanup left recordings for the next one");
    Ok(deleted)
}

async fn delete_some_older_than(state: &SharedState, cutoff: DateTime<Utc>) -> sqlx::Result<usize> {
    let mut tx = state.signup_pool.begin().await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(&format!(
        "WITH old AS (
             SELECT r.id FROM mm_recordings r
              WHERE r.created_at < $1 AND r.status <> 'deleted' AND NOT {RUNNING}
              ORDER BY r.created_at LIMIT $2
                FOR UPDATE SKIP LOCKED
         )
         UPDATE mm_recordings r SET status = 'deleted' FROM old WHERE r.id = old.id
         RETURNING r.id, r.storage_backend, r.storage_key"
    ))
    .bind(cutoff)
    .bind(CLEANUP_BATCH)
    .fetch_all(&mut *tx)
    .await?;
    let (on_switch, elsewhere): (Vec<_>, Vec<_>) =
        rows.iter().partition(|(_, backend, _)| switch_with_files(state, backend).is_some());
    for (rows, on_switch) in [(&on_switch, true), (&elsewhere, false)] {
        let ids: Vec<String> = rows.iter().map(|(id, ..)| id.clone()).collect();
        end_captions_and_files(&mut tx, &ids, on_switch).await?;
    }
    tx.commit().await?;
    let ids: Vec<String> = rows.iter().map(|(id, ..)| id.clone()).collect();
    crate::catalogue::on_recordings_deleted(state, &ids).await;
    for (id, backend, storage_key) in elsewhere {
        delete_without_switch(id, backend, storage_key).await;
    }
    Ok(rows.len())
}

/// What goes with the status of recordings that are deleted: their captions in the making, and
/// the request to delete their files when mm-switch has them.
async fn end_captions_and_files(
    tx: &mut sqlx::PgConnection,
    ids: &[String],
    on_switch: bool,
) -> sqlx::Result<()> {
    // A caption worker publishes its file only while its row is pending.
    sqlx::query(
        "UPDATE mm_recording_captions
            SET status = 'failed', error = 'recording deleted', updated_at = now()
          WHERE recording_id = ANY($1) AND status = 'pending'",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;
    if on_switch {
        sqlx::query(
            "INSERT INTO mm_recording_file_deletions (recording_id)
             SELECT unnest($1::text[]) ON CONFLICT DO NOTHING",
        )
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Stop a recording that is being made, whichever media server makes it.
async fn stop(state: &SharedState, recording: &Recording) -> Result<(), MMError> {
    let Some(egress) = recording.egress_id.as_deref() else {
        return Ok(());
    };
    let not_confirmed = |e: String| {
        tracing::warn!(recording_id = %recording.id, egress_id = %egress, error = %e, "takedown: could not stop the recording");
        MMError::api(
            ErrorCode::SfuUnavailable,
            "The media server did not confirm that the recording has stopped. Nothing was deleted; try again.",
        )
    };
    let Some(source) = egress.strip_prefix("mm-switch:") else {
        let Err(e) = state.sfu.stop_egress(egress).await else {
            return Ok(());
        };
        // LiveKit refuses also when this egress is over already, and its list says so.
        let stream = state.db.get_stream(&StreamId(recording.stream_id.clone())).await?;
        let room = stream.and_then(|s| s.sfu_room_id).unwrap_or_else(|| recording.stream_id.clone());
        return match state.sfu.list_egresses(&room).await {
            Ok(all) if !egresses_to_stop(&all).iter().any(|id| id == egress) => Ok(()),
            _ => Err(not_confirmed(e.to_string())),
        };
    };
    let Some(switch) = state.origin_switch() else {
        return Ok(());
    };
    switch_call_value(
        END_SWITCH_CALL_TIMEOUT,
        switch.record_finalise(source, Some(&recording.id)),
    )
    .await
    .map(|_| ())
    .map_err(not_confirmed)
}

/// The media server that has the files of a recording. Recordings are made on the origin.
fn switch_with_files(state: &SharedState, storage_backend: &str) -> Option<Arc<SwitchClient>> {
    (storage_backend == "local").then(|| state.origin_switch()).flatten()
}

/// Have the files of a recording deleted that mm-switch made and that has no row here, or a
/// deleted one: then it was made once more after its files had been deleted.
pub(crate) async fn request_deletion_of_unknown(pool: &PgPool, id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_recording_file_deletions (recording_id)
         SELECT $1 WHERE NOT EXISTS (SELECT 1 FROM mm_recordings WHERE id = $1 AND status <> 'deleted')
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Ask for the files of one recording to be deleted, and store how it went. False when the
/// media server gave no answer.
async fn delete_files(pool: &PgPool, switch: &SwitchClient, id: &str) -> bool {
    let answer = tokio::time::timeout(ANSWER_WITHIN, switch.delete_recording(id))
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} s", ANSWER_WITHIN.as_secs())));
    let answered = answer.is_ok();
    let problem = match answer {
        Ok(RecordingDeletion::Deleted { files }) => {
            tracing::info!(recording_id = %id, files, "recording files deleted");
            None
        }
        Ok(RecordingDeletion::Refused { status }) => Some(format!("mm-switch answered {status}")),
        Err(e) => Some(e),
    };
    let stored = match &problem {
        None => {
            sqlx::query("DELETE FROM mm_recording_file_deletions WHERE recording_id = $1")
                .bind(id)
                .execute(pool)
                .await
                .map(|_| ())
        }
        Some(problem) => sqlx::query_as::<_, (i32, i64)>(
            "UPDATE mm_recording_file_deletions
                SET attempts = attempts + 1, last_attempt_at = now(), last_error = $2
              WHERE recording_id = $1
              RETURNING attempts, extract(day FROM now() - requested_at)::bigint",
        )
        .bind(id)
        .bind(problem)
        .fetch_optional(pool)
        .await
        .map(|request| {
            let (attempts, days) = request.unwrap_or_default();
            if days >= OVERDUE_DAYS {
                tracing::error!(recording_id = %id, problem, attempts, days, "the files of a deleted recording are still there");
            } else {
                tracing::warn!(recording_id = %id, problem, attempts, "recording files not deleted yet; trying again later");
            }
        }),
    };
    if let Err(e) = stored {
        tracing::warn!(recording_id = %id, error = %e, "could not store how deleting the files went");
    }
    answered
}

/// Try the stored requests that are due: new ones first, then those that failed least. Ends
/// early when the media server is gone, but not for one recording that gets no answer.
pub async fn delete_pending(pool: &PgPool, switch: &SwitchClient) {
    let started = Instant::now();
    let ids: Vec<String> = match sqlx::query_scalar(&format!(
        "SELECT d.recording_id FROM mm_recording_file_deletions d
          WHERE {IS_DUE}
            AND NOT EXISTS (SELECT 1 FROM mm_recordings r
                             WHERE r.id = d.recording_id AND r.status <> 'deleted')
          ORDER BY d.attempts, COALESCE(d.last_attempt_at, d.requested_at) LIMIT $1"
    ))
    .bind(BATCH)
    .fetch_all(pool)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "could not read which recording files to delete");
            return;
        }
    };
    for id in ids {
        if started.elapsed() > PASS_WITHIN {
            return;
        }
        if !delete_files(pool, switch, &id).await && !is_there(switch).await {
            return;
        }
    }
}

async fn is_there(switch: &SwitchClient) -> bool {
    matches!(tokio::time::timeout(ANSWER_WITHIN, switch.health()).await, Ok(Ok(true)))
}

/// [`delete_pending`] at the start and then every minute, until `cancel`. A request that is
/// under way then is repeated after the next start.
pub async fn run(pool: PgPool, switch: Arc<SwitchClient>, cancel: CancellationToken) {
    // At once, so that a first pass that never ends is noticed.
    mm_core::metrics_global::heartbeat("recording_file_deletions");
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let work = async {
        loop {
            tick.tick().await;
            delete_pending(&pool, &switch).await;
            mm_core::metrics_global::heartbeat("recording_file_deletions");
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = work => {}
    }
}

/// For recordings that are not on a media server. Best effort: a failure is logged, and the
/// recording is deleted for everyone all the same.
async fn delete_without_switch(id: &str, storage_backend: &str, storage_key: &str) {
    match storage_backend {
        "local" => match tokio::fs::remove_file(storage_key).await {
            Ok(()) => tracing::info!(recording_id = %id, "Deleted local recording file"),
            Err(e) => tracing::warn!(
                recording_id = %id, path = %storage_key, error = %e,
                "Failed to delete local recording file"
            ),
        },
        // Not wired to the storage adapter yet.
        "s3" => tracing::warn!(
            recording_id = %id, storage_key = %storage_key,
            "recording deleted, its S3 object is not"
        ),
        other => tracing::warn!(
            recording_id = %id, backend = %other,
            "Unknown storage backend; skipping object delete"
        ),
    }
}
