//! Tracks mm-switch MP4 transcodes and writes mm_recordings.mp4_status.
//!
//! mm-switch transcodes asynchronously after finalise (transcode.go);
//! it has no DB access, so mm-core polls GET /api/recordings/{id}/mp4
//! and owns the column. Spawned from the end path (host end and sweep,
//! `stream_lifecycle::end_and_finalise_stream`) per recording, plus a
//! one-shot startup sweep for rows orphaned by an mm-core restart.
//!
//! A restart of mm-switch cuts a conversion off and forgets it ("unknown").
//! Then mm-core asks for it again.

use std::sync::Arc;
use std::time::Duration;

use mm_core::switch_client::{ConversionAnswer, SwitchClient};
use sqlx::PgPool;
use tokio::time::Instant;

/// How often and how long a recording's MP4 is asked about. A conversion can take a multiple of
/// the recording's length, and waits for the ones before it, so time alone never ends it
/// (apart from `give_up_after`); answers without a conversion do.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// The time between two polls, during `quick_for` and after it.
    pub every: Duration,
    pub slow: Duration,
    pub quick_for: Duration,
    /// So many polls in a row without an answer, or with "unknown", and the MP4 has failed.
    pub misses: u32,
    /// How often mm-switch is asked to make the MP4.
    pub requests: u32,
    /// Longer than any conversion can take.
    pub give_up_after: Duration,
    /// The time between two recordings that are taken up at the start of mm-core.
    pub apart: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            every: Duration::from_secs(15),
            slow: Duration::from_secs(60),
            quick_for: Duration::from_secs(3600),
            misses: 240,
            requests: 5,
            give_up_after: Duration::from_secs(7 * 24 * 3600),
            apart: Duration::from_millis(500),
        }
    }
}

/// Poll mm-switch until the recording's MP4 rendition resolves, then
/// persist the outcome. The WebM (`storage_key` / `status`) is never
/// touched — a failed rendition leaves playback exactly as pre-feature.
/// Ends without an outcome when the recording is deleted.
pub async fn track_mp4_transcode(
    pool: PgPool,
    switch: Arc<SwitchClient>,
    recording_id: String,
    pace: Pace,
) {
    let started = Instant::now();
    let (mut misses, mut requests) = (0, 0);
    while misses < pace.misses && started.elapsed() < pace.give_up_after {
        let quick = started.elapsed() < pace.quick_for;
        tokio::time::sleep(if quick { pace.every } else { pace.slow }).await;
        if !is_wanted(&pool, &recording_id).await {
            tracing::debug!(recording_id = %recording_id, "mp4 no longer wanted");
            return;
        }
        // Until the answer says that somebody works on it.
        misses += 1;
        let Ok(report) = switch.record_mp4_status(&recording_id).await else {
            continue;
        };
        // Persist the finalised file size + duration the moment
        // mm-switch reports them (idempotent COALESCE) — they belong
        // to the WebM and must land even if the MP4 transcode fails.
        if report.size_bytes.is_some() || report.duration_ms.is_some() {
            let _ = sqlx::query(
                "UPDATE mm_recordings SET \
                     size_bytes = COALESCE($2, size_bytes), \
                     duration_ms = COALESCE($3, duration_ms) \
                 WHERE id = $1",
            )
            .bind(&recording_id)
            .bind(report.size_bytes)
            .bind(report.duration_ms)
            .execute(&pool)
            .await;
        }
        match report.status.as_str() {
            "ready" => {
                let _ = sqlx::query(
                    "UPDATE mm_recordings \
                     SET mp4_status = 'ready', \
                         mp4_key = regexp_replace(storage_key, '\\.webm$', '.mp4') \
                     WHERE id = $1",
                )
                .bind(&recording_id)
                .execute(&pool)
                .await;
                tracing::info!(recording_id = %recording_id, "mp4 rendition ready");
                return;
            }
            "failed" => {
                mark_failed(&pool, &recording_id).await;
                tracing::warn!(recording_id = %recording_id, "mp4 transcode failed");
                return;
            }
            "pending" => misses = 0,
            // Unknown: nobody works on it.
            _ if requests < pace.requests => {
                requests += 1;
                let answer = switch.convert_to_mp4(&recording_id).await;
                tracing::info!(recording_id = %recording_id, ?answer, "asked mm-switch for the mp4 again");
                match answer {
                    Ok(ConversionAnswer::NoRecording) => {
                        mark_failed(&pool, &recording_id).await;
                        tracing::warn!(recording_id = %recording_id, "mm-switch has no file of this recording");
                        return;
                    }
                    Ok(ConversionAnswer::Unsupported) => requests = pace.requests,
                    Ok(ConversionAnswer::Accepted | ConversionAnswer::NotNow { .. }) | Err(_) => {}
                }
            }
            _ => {}
        }
    }
    // Guard on 'pending' so a racing success isn't
    // clobbered; the backfill script repairs files that land later.
    mark_failed(&pool, &recording_id).await;
    tracing::warn!(recording_id = %recording_id, "mp4 transcode given up");
}

/// Does the recording still wait for its MP4? Yes, when that cannot be read.
async fn is_wanted(pool: &PgPool, recording_id: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_recordings \
                         WHERE id = $1 AND mp4_status = 'pending' AND status <> 'deleted')",
    )
    .bind(recording_id)
    .fetch_one(pool)
    .await
    .unwrap_or(true)
}

async fn mark_failed(pool: &PgPool, recording_id: &str) {
    let _ = sqlx::query(
        "UPDATE mm_recordings SET mp4_status = 'failed' \
         WHERE id = $1 AND mp4_status = 'pending'",
    )
    .bind(recording_id)
    .execute(pool)
    .await;
}

/// One-shot boot sweep: re-attach pollers to rows left 'pending' by a
/// restart. Bounded by the V030 partial index. One after the other: mm-switch
/// is often starting as well, and there can be hundreds.
pub async fn resume_pending(pool: PgPool, switch: Arc<SwitchClient>, pace: Pace) {
    // Of an H.264 recording there is nothing to play without the MP4. So one that nobody asked
    // for, because mm-core stopped at that moment, is asked for now; and one that failed gets
    // another chance, because its recording is there all the same.
    let missing = sqlx::query(
        "UPDATE mm_recordings SET mp4_status = 'pending' \
          WHERE mp4_status IN ('none', 'failed') AND status = 'ready' AND mime_type = $1",
    )
    .bind(crate::recording_format::RAW_H264)
    .execute(&pool)
    .await;
    if let Err(e) = missing {
        tracing::warn!(error = %e, "could not look for recordings without an mp4");
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM mm_recordings WHERE mp4_status = 'pending' AND status <> 'deleted' \
         ORDER BY created_at DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    if !ids.is_empty() {
        tracing::info!(count = ids.len(), "resuming mp4 transcode pollers");
    }
    for id in ids {
        tokio::spawn(track_mp4_transcode(pool.clone(), switch.clone(), id, pace));
        tokio::time::sleep(pace.apart).await;
    }
}
