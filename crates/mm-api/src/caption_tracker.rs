//! Caption-job enqueue + serving helpers (video-to-text E1).
//!
//! On end/finalise the end path ([`crate::stream_lifecycle`]) enqueues one
//! caption job per just-finalised local recording via [`enqueue_caption_jobs`],
//! next to `mp4_tracker::track_mp4_transcode`. Each job owns a
//! `mm_recording_captions` row (V057) for the source language. The row is
//! the whole handoff: mm-caption-worker polls `pending` rows, transcribes
//! with whisper.cpp, publishes the `.vtt` sidecar, and marks rows `ready`
//! (or `failed` + error). Serving (`caption_urls`, nginx `text/vtt`) and the
//! feed announcement read only `ready` rows, so they need no changes as
//! engines land.

use std::collections::{BTreeMap, HashMap};

use mm_db::models::CaptionTrack;
use sqlx::PgPool;

use crate::recording_links::RecordingLinks;

/// Source language transcribed first. Translations (E2) add rows per target
/// language; serving and the feed prefer this one.
pub const SOURCE_LANG: &str = "en";

/// SQL: can captions be made of the recording `r`? The worker reads the finished file on this
/// server's disk, and it cannot read what an encrypted stream recorded.
const CAPTIONABLE: &str = "(r.status = 'ready' AND r.storage_backend = 'local'
     AND NOT EXISTS (SELECT 1 FROM mm_streams s WHERE s.id = r.stream_id AND s.e2ee_enabled))";

/// Storage key of the `.vtt` sibling for a recording file + language:
/// `/data/recordings/{id}.webm` → `/data/recordings/{id}.en.vtt`
/// (same stem-swap trick as the MP4 rendition key in `mp4_tracker`).
pub fn vtt_storage_key(recording_storage_key: &str, lang: &str) -> String {
    let stem = recording_storage_key
        .strip_suffix(".webm")
        .or_else(|| recording_storage_key.strip_suffix(".mp4"))
        .unwrap_or(recording_storage_key);
    format!("{stem}.{lang}.vtt")
}

/// Build the `caption_urls` map (language tag → signed WebVTT URL) for one
/// recording from its ready tracks. Tracks without a storage key are
/// skipped: the map must never contain a URL that 404s.
pub fn caption_urls_for(
    links: &RecordingLinks,
    recording_id: &str,
    tracks: &[CaptionTrack],
) -> BTreeMap<String, String> {
    tracks
        .iter()
        .filter(|t| t.recording_id == recording_id)
        .filter_map(|t| {
            let key = t.storage_key.as_deref()?;
            Some((t.lang.clone(), links.signed(key)?))
        })
        .collect()
}

/// Enqueue caption jobs for the stream's just-finalised local recordings (none for an
/// encrypted stream, see [`CAPTIONABLE`]).
///
/// Runs in the end path after `mark_recordings_ready`, next to MP4 tracking.
/// One idempotent `(recording, en, source)` row per recording; re-runs (a
/// retried end, a restarted server) keep the existing row and only re-drive
/// it while it is still `pending`.
pub async fn enqueue_caption_jobs(pool: &PgPool, stream_id: &str) {
    let rows: Vec<(String, String)> = match sqlx::query_as(&format!(
        "SELECT r.id, r.storage_key FROM mm_recordings r WHERE r.stream_id = $1 AND {CAPTIONABLE}"
    ))
    .bind(stream_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(stream_id = %stream_id, error = %e,
                "end: failed to list recordings for caption enqueue");
            return;
        }
    };
    for (rec_id, storage_key) in rows {
        let key = vtt_storage_key(&storage_key, SOURCE_LANG);
        let inserted = sqlx::query(
            "INSERT INTO mm_recording_captions (recording_id, lang, kind, status, storage_key) \
             VALUES ($1, $2, 'source', 'pending', $3) \
             ON CONFLICT (recording_id, lang, kind) DO NOTHING",
        )
        .bind(&rec_id)
        .bind(SOURCE_LANG)
        .bind(&key)
        .execute(pool)
        .await;
        match inserted {
            Ok(r) => {
                // Fresh row, or a re-run over an existing one. The row is
                // the whole handoff: mm-caption-worker polls `pending` rows
                // and resolves them (ready + sidecar, or failed + error).
                // Nothing is spawned here — the worker owns the lifecycle,
                // so a duplicate resolve can never race it.
                if r.rows_affected() > 0 {
                    tracing::info!(recording_id = %rec_id, "caption job enqueued");
                }
            }
            Err(e) => {
                tracing::warn!(recording_id = %rec_id, error = %e,
                    "end: failed to enqueue caption job");
            }
        }
    }
}

/// Mark a live-captions VTT ready without worker STT (P2).
///
/// Called in the end path when the switch rendered `{recording}.en.vtt`
/// from tap finals and handed back its storage key. Inserts the
/// `(recording, en, source)` row as `ready` directly; the worker only polls
/// `pending` rows, so the VOD transcribe is skipped for this recording.
/// `ON CONFLICT DO NOTHING` never clobbers: whatever resolved first
/// (a retried end, a worker transcription in a crash window) stays served.
pub async fn mark_live_vtt_ready(pool: &PgPool, recording_id: &str, storage_key: &str) {
    if let Err(e) = sqlx::query(
        "INSERT INTO mm_recording_captions (recording_id, lang, kind, status, storage_key) \
         VALUES ($1, $2, 'source', 'ready', $3) \
         ON CONFLICT (recording_id, lang, kind) DO NOTHING",
    )
    .bind(recording_id)
    .bind(SOURCE_LANG)
    .bind(storage_key)
    .execute(pool)
    .await
    {
        tracing::warn!(recording_id = %recording_id, error = %e,
            "end: failed to mark live VTT ready");
    }
}

/// Job resolution lives in mm-caption-worker now (E1): it polls `pending`
/// rows with `SELECT ... FOR UPDATE SKIP LOCKED`, transcribes, publishes
/// the sidecar, and marks rows `ready` (or `failed` with the error). Crash
/// recovery is inherent — a dead worker leaves rows `pending` for the next
/// poll — so there is no in-process resolver and no boot sweep here.

/// How the caption job of a recording is doing.
#[derive(Debug, Clone)]
pub struct SourceJob {
    /// `pending`, `ready` or `failed`.
    pub status: String,
    pub error: Option<String>,
}

/// The source language's caption jobs of these recordings, by recording id. One without a job
/// is left out.
pub async fn source_jobs(
    pool: &PgPool,
    recording_ids: &[String],
) -> Result<HashMap<String, SourceJob>, sqlx::Error> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT recording_id, status, error FROM mm_recording_captions \
         WHERE recording_id = ANY($1) AND lang = $2 AND kind = 'source'",
    )
    .bind(recording_ids)
    .bind(SOURCE_LANG)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id, status, error)| (id, SourceJob { status, error })).collect())
}

/// Outcome of [`rerun_source_captions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerunOutcome {
    /// No recording with that id, or a deleted one — the caller answers 404.
    NoRecording,
    /// It is still being made.
    NotFinished,
    /// Captions cannot be made of it; the text says why.
    NotPossible(&'static str),
    /// The `(recording, en, source)` row is `pending` again (or was just
    /// inserted that way): mm-caption-worker picks it up on its next poll.
    ResetToPending,
}

/// Re-run the English source caption job for one recording.
///
/// Resets the `(recording, en, source)` row to `pending` with a clear error
/// so mm-caption-worker transcribes it again; a recording that never got a
/// row (it ended while captions were off) gets a fresh pending row with the
/// same precomputed storage key [`enqueue_caption_jobs`] would have written.
/// Only of a recording the worker can transcribe; every other one is left as it is.
/// English source only — translations and summaries are a later engine step.
pub async fn rerun_source_captions(
    pool: &PgPool,
    recording_id: &str,
) -> Result<RerunOutcome, sqlx::Error> {
    let row: Option<(String, String, String, bool)> = sqlx::query_as(
        "SELECT r.storage_key, r.status, r.storage_backend,
                EXISTS (SELECT 1 FROM mm_streams s WHERE s.id = r.stream_id AND s.e2ee_enabled)
           FROM mm_recordings r WHERE r.id = $1 AND r.status <> 'deleted'",
    )
    .bind(recording_id)
    .fetch_optional(pool)
    .await?;
    let Some((storage_key, status, storage_backend, encrypted)) = row else {
        return Ok(RerunOutcome::NoRecording);
    };
    match status.as_str() {
        "ready" => {}
        "failed" => {
            return Ok(RerunOutcome::NotPossible("This recording failed, so no captions can be made of it."));
        }
        _ => return Ok(RerunOutcome::NotFinished),
    }
    if storage_backend != "local" {
        return Ok(RerunOutcome::NotPossible(
            "Captions can only be made of recordings that are stored on this server.",
        ));
    }
    if encrypted {
        return Ok(RerunOutcome::NotPossible(
            "This recording is of an end-to-end encrypted stream, so no captions can be made of it.",
        ));
    }
    let key = vtt_storage_key(&storage_key, SOURCE_LANG);
    // The conditions again, with the row locked: a deletion comes before this, or after it and
    // then ends the job.
    let queued = sqlx::query(&format!(
        "INSERT INTO mm_recording_captions (recording_id, lang, kind, status, storage_key, error) \
         SELECT r.id, $2, 'source', 'pending', $3, NULL FROM mm_recordings r \
          WHERE r.id = $1 AND {CAPTIONABLE} FOR SHARE OF r \
         ON CONFLICT (recording_id, lang, kind) DO UPDATE \
            SET status = 'pending', error = NULL, updated_at = now()"
    ))
    .bind(recording_id)
    .bind(SOURCE_LANG)
    .bind(&key)
    .execute(pool)
    .await?;
    if queued.rows_affected() == 0 {
        return Ok(RerunOutcome::NoRecording);
    }
    Ok(RerunOutcome::ResetToPending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(recording_id: &str, lang: &str, storage_key: Option<&str>) -> CaptionTrack {
        CaptionTrack {
            recording_id: recording_id.to_string(),
            lang: lang.to_string(),
            kind: "source".to_string(),
            status: "ready".to_string(),
            storage_key: storage_key.map(|s| s.to_string()),
            summary_text: None,
        }
    }

    #[test]
    fn vtt_key_swaps_webm_and_mp4_stems() {
        assert_eq!(
            vtt_storage_key("/data/recordings/abc.webm", "en"),
            "/data/recordings/abc.en.vtt"
        );
        assert_eq!(
            vtt_storage_key("/data/recordings/abc.mp4", "de"),
            "/data/recordings/abc.de.vtt"
        );
    }

    #[test]
    fn vtt_key_keeps_bare_names_usable() {
        assert_eq!(vtt_storage_key("abc", "en"), "abc.en.vtt");
    }

    fn links() -> RecordingLinks {
        let mut config = mm_core::config::Config::default();
        config.jwt_signing_key = "k".repeat(32);
        RecordingLinks::from_config(&config)
    }

    /// The link without its query part.
    fn path(link: &str) -> &str {
        link.split_once("?exp=").expect("a signed link").0
    }

    #[test]
    fn caption_map_covers_ready_tracks_per_recording() {
        let tracks = vec![
            track("rec_a", "en", Some("/data/recordings/rec_a.en.vtt")),
            track("rec_a", "de", Some("/data/recordings/rec_a.de.vtt")),
            track("rec_b", "en", Some("/data/recordings/rec_b.en.vtt")),
        ];
        let urls = caption_urls_for(&links(), "rec_a", &tracks);
        assert_eq!(urls.len(), 2);
        assert_eq!(path(&urls["en"]), "/_mm/recordings/rec_a.en.vtt");
        assert_eq!(path(&urls["de"]), "/_mm/recordings/rec_a.de.vtt");
        assert!(caption_urls_for(&links(), "rec_missing", &tracks).is_empty());
    }

    #[test]
    fn caption_map_skips_tracks_without_a_key() {
        let tracks = vec![track("rec_a", "en", None)];
        assert!(caption_urls_for(&links(), "rec_a", &tracks).is_empty());
    }
}
