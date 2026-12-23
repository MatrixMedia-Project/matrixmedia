//! Deleting a recording. For everyone it is gone at once; its files are on the media server,
//! which may be down or still busy with them (it makes the MP4 after the recording ended). So
//! the request to delete them is stored with the new status, and repeated until mm-switch says
//! they are gone.
//!
//! A recording that is still being made cannot be deleted ([`Deletion`]): its files would come
//! back. Every way to delete one goes through [`mark_deleted`], which checks that.

use std::sync::Arc;
use std::time::Duration;

use mm_core::error::{ErrorCode, MMError};
use mm_core::switch_client::{RecordingDeletion, SwitchClient};
use mm_db::models::Recording;
use sqlx::PgPool;

use crate::state::SharedState;
use crate::stream_lifecycle::{END_SWITCH_CALL_TIMEOUT, switch_call_value};

const EVERY: Duration = Duration::from_secs(300);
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
    mark_deleted(state, recording, how).await?;
    if let Some(switch) = switch_with_files(state, recording) {
        let (pool, id) = (state.signup_pool.clone(), recording.id.clone());
        tokio::spawn(async move { delete_files(&pool, &switch, &id).await });
    }
    Ok(())
}

/// [`delete_recording`] for many: the files wait for the next [`delete_pending`].
pub(crate) async fn mark_deleted(
    state: &SharedState,
    recording: &Recording,
    how: Deletion,
) -> Result<(), MMError> {
    let id = &recording.id;
    let db = |e: sqlx::Error| MMError::Database(e.to_string());
    let on_switch = switch_with_files(state, recording).is_some();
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
        return Err(MMError::api(ErrorCode::NotFound, "recording not found"));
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
        Deletion::Takedown if running && newest => stop(state, recording).await?,
        _ => {}
    }
    sqlx::query("UPDATE mm_recordings SET status = 'deleted' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // A caption worker publishes its file only while its row is pending.
    sqlx::query(
        "UPDATE mm_recording_captions
            SET status = 'failed', error = 'recording deleted', updated_at = now()
          WHERE recording_id = $1 AND status = 'pending'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if on_switch {
        sqlx::query(
            "INSERT INTO mm_recording_file_deletions (recording_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    if !on_switch {
        delete_without_switch(recording).await;
    }
    // Out of search too (best-effort).
    crate::catalogue::on_recording_deleted(state, id).await;
    Ok(())
}

/// Stop a recording that is being made, whichever media server makes it.
async fn stop(state: &SharedState, recording: &Recording) -> Result<(), MMError> {
    let Some(egress) = recording.egress_id.as_deref() else {
        return Ok(());
    };
    let Some(source) = egress.strip_prefix("mm-switch:") else {
        // LiveKit answers with an error also when this egress is over already.
        if let Err(e) = state.sfu.stop_egress(egress).await {
            tracing::warn!(recording_id = %recording.id, egress_id = %egress, error = %e, "takedown: could not stop the egress");
        }
        return Ok(());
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
    .map_err(|e| {
        tracing::warn!(recording_id = %recording.id, error = %e, "takedown: could not stop the recording");
        MMError::api(
            ErrorCode::SfuUnavailable,
            "The media server did not confirm that the recording has stopped. Nothing was deleted; try again.",
        )
    })
}

/// The media server that has the recording's files. Recordings are made on the origin.
fn switch_with_files(state: &SharedState, recording: &Recording) -> Option<Arc<SwitchClient>> {
    (recording.storage_backend == "local").then(|| state.origin_switch()).flatten()
}

/// Have the files of a recording deleted that mm-switch made and that has no row here.
pub(crate) async fn request_deletion_of_unknown(pool: &PgPool, id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_recording_file_deletions (recording_id)
         SELECT $1 WHERE NOT EXISTS (SELECT 1 FROM mm_recordings WHERE id = $1)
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
        }
        Some(problem) => {
            tracing::warn!(recording_id = %id, problem, "recording files not deleted yet; trying again later");
            sqlx::query(
                "UPDATE mm_recording_file_deletions
                    SET attempts = attempts + 1, last_attempt_at = now(), last_error = $2
                  WHERE recording_id = $1",
            )
            .bind(id)
            .bind(problem)
            .execute(pool)
            .await
        }
    };
    if let Err(e) = stored {
        tracing::warn!(recording_id = %id, error = %e, "could not store how deleting the files went");
    }
    answered
}

/// Try every stored request once, those that waited longest first. Ends early when the media
/// server does not answer.
pub async fn delete_pending(pool: &PgPool, switch: &SwitchClient) {
    let ids: Vec<String> = match sqlx::query_scalar(
        "SELECT recording_id FROM mm_recording_file_deletions d
          WHERE NOT EXISTS (SELECT 1 FROM mm_recordings r
                             WHERE r.id = d.recording_id AND r.status <> 'deleted')
          ORDER BY COALESCE(last_attempt_at, requested_at)",
    )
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
        if !delete_files(pool, switch, &id).await {
            return;
        }
    }
}

/// [`delete_pending`] at the start and then every few minutes.
pub fn spawn(pool: PgPool, switch: Arc<SwitchClient>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            delete_pending(&pool, &switch).await;
        }
    });
}

/// For recordings that are not on a media server. Best effort: a failure is logged, and the
/// recording is deleted for everyone all the same.
async fn delete_without_switch(recording: &Recording) {
    match recording.storage_backend.as_str() {
        "local" => match tokio::fs::remove_file(&recording.storage_key).await {
            Ok(()) => tracing::info!(recording_id = %recording.id, "Deleted local recording file"),
            Err(e) => tracing::warn!(
                recording_id = %recording.id, path = %recording.storage_key, error = %e,
                "Failed to delete local recording file"
            ),
        },
        // Not wired to the storage adapter yet.
        "s3" => tracing::warn!(
            recording_id = %recording.id, storage_key = %recording.storage_key,
            "recording deleted, its S3 object is not"
        ),
        other => tracing::warn!(
            recording_id = %recording.id, backend = %other,
            "Unknown storage backend; skipping object delete"
        ),
    }
}
