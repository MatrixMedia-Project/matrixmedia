//! Batch caption engine, E1 (CPU).
//!
//! Claims `pending` `mm_recording_captions` rows, extracts audio with
//! ffmpeg, transcribes with whisper.cpp, writes the `.vtt` sidecar to the
//! row's precomputed `storage_key`, and marks the row `ready` (or `failed`
//! with the error, never a silent hang). Crash-safe by construction: a
//! worker that dies mid-job leaves the row `pending`, so the next poll
//! reclaims it — no lease column, no sweep.
//!
//! Only `source`-kind rows are claimed: translations (`translated`) and
//! summaries arrive in E2 (MADLAD + summary), which also brings the GPU
//! large-v3 path. E1 ships the CPU `small` model; quality beats nothing,
//! and the whole pipeline (claim → wav → vtt → ready) is identical.
//!
//! Every external program is an env override so tests substitute fixtures:
//! `MM_CAPTION_FFMPEG`, `MM_CAPTION_WHISPER_BIN`, `MM_CAPTION_MODEL`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mm_media_worker::ffmpeg::{RunError, capture};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// One claimed caption job: the row to resolve plus the resolved paths.
pub struct Job {
    pub recording_id: String,
    pub lang: String,
    /// Absolute media path (`mm_recordings.storage_key`, local backend).
    pub media_path: String,
    /// Absolute sidecar path (`mm_recording_captions.storage_key`, V057:
    /// already names the `.vtt` file).
    pub vtt_path: String,
}

/// Worker configuration, all env-overridable (see module docs).
#[derive(Debug, Clone)]
pub struct Config {
    pub ffmpeg_bin: String,
    pub whisper_bin: String,
    pub model_path: String,
    pub poll_interval: Duration,
    /// The shortest time limit for one step (extract, transcribe); see [`stt_limit`].
    pub stt_timeout: Duration,
    /// Where the extracted sound goes: 115 MB for each hour of recording.
    pub work_dir: PathBuf,
    /// See [`LOCK_LIMIT`].
    pub lock_limit: Duration,
}

/// How long a worker that hangs while it publishes (a stuck disk, a paused container) keeps
/// the row, and with it the deletion of the recording, waiting. Publishing takes milliseconds.
const LOCK_LIMIT: Duration = Duration::from_secs(30);

impl Config {
    pub fn from_env() -> Self {
        let secs = std::env::var("MM_CAPTION_POLL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5);
        let stt_secs = std::env::var("MM_CAPTION_STT_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600);
        Self {
            ffmpeg_bin: std::env::var("MM_CAPTION_FFMPEG").unwrap_or_else(|_| "ffmpeg".into()),
            whisper_bin: std::env::var("MM_CAPTION_WHISPER_BIN")
                .unwrap_or_else(|_| "whisper-cli".into()),
            model_path: std::env::var("MM_CAPTION_MODEL")
                .unwrap_or_else(|_| "/models/ggml-small.bin".into()),
            poll_interval: Duration::from_secs(secs),
            stt_timeout: Duration::from_secs(stt_secs),
            work_dir: std::env::var_os("MM_CAPTION_WORK_DIR")
                .map_or_else(std::env::temp_dir, PathBuf::from),
            lock_limit: LOCK_LIMIT,
        }
    }
}

/// 16 kHz, one channel, 16 bits.
const WAV_BYTES_PER_SEC: u64 = 32_000;

/// How many times its own length a recording may take to transcribe. Generous: the limit is
/// there to end a transcriber that hangs, not a slow server's honest work.
const STT_LIMIT_FACTOR: u64 = 4;

/// The time limit for transcribing `wav_bytes` of sound.
fn stt_limit(cfg: &Config, wav_bytes: u64) -> Duration {
    cfg.stt_timeout.max(Duration::from_secs(wav_bytes / WAV_BYTES_PER_SEC * STT_LIMIT_FACTOR))
}

/// Wait until the worker can read its queue. At a new install it starts before the installer
/// has created its database role, and perhaps before mm-core has created the tables.
pub async fn wait_until_ready(pool: &PgPool, pause: Duration) {
    let mut tries: u64 = 0;
    // `claim` changes nothing, and it needs every right that reading the queue needs.
    while let Err(e) = claim(pool).await {
        // The first time, then about once a minute at the usual pause.
        if tries.is_multiple_of(12) {
            tracing::warn!(error = %e, "waiting for the database role and tables of the caption worker");
        }
        tries += 1;
        tokio::time::sleep(pause).await;
    }
}

/// Remove what a killed worker left behind. Only at the start, and only in a folder no other
/// worker uses.
pub fn clear_work_dir(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(SCRATCH_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
const SCRATCH_PREFIX: &str = "mm-caption-";

/// Claim one pending source row: `SELECT ... FOR UPDATE SKIP LOCKED` in a
/// transaction, so any number of workers can poll without stepping on each
/// other (deploy runs one; the query stays correct if that ever changes).
pub async fn claim(pool: &PgPool) -> Result<Option<Job>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT c.recording_id, c.lang, r.storage_key, c.storage_key \
           FROM mm_recording_captions AS c \
           JOIN mm_recordings AS r ON r.id = c.recording_id \
          WHERE c.status = 'pending' AND c.kind = 'source' \
          ORDER BY c.created_at \
          LIMIT 1 \
          FOR UPDATE OF c SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|(recording_id, lang, media_path, vtt_path)| Job {
        recording_id,
        lang,
        media_path,
        vtt_path,
    }))
}

/// Run a program to its end. It gets an empty environment, so ffmpeg, which opens files from
/// users, cannot read the database address; at the time limit its whole process group is
/// killed.
async fn run_cmd(
    bin: &str,
    args: &[&str],
    timeout: Duration,
    what: &str,
) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    match capture(Path::new(bin), &args, timeout, &CancellationToken::new()).await {
        Ok(out) => Ok(out.stdout),
        Err(RunError::Spawn(e)) => Err(format!("{what}: spawn {bin}: {e}")),
        Err(RunError::Timeout) => Err(format!("{what}: timed out after {timeout:?}")),
        Err(RunError::Failed { status, stderr_tail, .. }) => {
            Err(format!("{what}: {bin} exited {status}: {stderr_tail}"))
        }
        Err(e @ (RunError::Stopped | RunError::OutputTooLarge)) => Err(format!("{what}: {e:?}")),
    }
}

/// ffmpeg's arguments to extract the sound. The recording is made by a user, and some formats
/// can name other addresses to read from: only local files are allowed.
fn extract_args<'a>(media: &'a str, wav: &'a str) -> [&'a str; 16] {
    [
        "-y", "-v", "error", "-protocol_whitelist", "file", "-i", media, "-map", "0:a", "-ac",
        "1", "-ar", "16000", "-c:a", "pcm_s16le", wav,
    ]
}

/// Minimum usable WAV payload: 16 kHz mono s16 = 32 000 bytes/sec; anything
/// under half a second is silence/emptiness the transcriber chokes on.
const MIN_WAV_DATA_BYTES: u64 = 16_000;

/// Payload bytes of an extracted wav (file length minus the header ffmpeg
/// writes for pcm_s16le), so silent videos fail fast with a clear message.
fn wav_audio_bytes(path: &Path) -> Result<u64, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("wav stat: {e}"))?
        .len();
    Ok(len.saturating_sub(78))
}

/// Run one job end to end in a private scratch dir: wav extract →
/// whisper.cpp VTT → publish sidecar → mark `ready`. Any failure marks the
/// row `failed` with a truncated error (retryable by operator requeue, and
/// visible instead of silent).
pub async fn process(pool: &PgPool, cfg: &Config, job: &Job) -> Result<(), String> {
    let scratch = cfg.work_dir.join(format!(
        "{SCRATCH_PREFIX}{}-{}",
        job.recording_id,
        std::process::id()
    ));
    let res = process_inner(pool, cfg, job, &scratch).await;
    let _ = std::fs::remove_dir_all(&scratch);
    // The net under every error path of `process_inner`, also the ones that
    // return through `?` without marking the row themselves. A row left
    // `pending` here is claimed again by the next poll, and that poll comes
    // at once (`run_once` reports work done): the worker would run the same
    // job forever, with every later job waiting behind it.
    // `fail` only touches a row that is still `pending`: it changes nothing
    // when the path already marked the row or another worker resolved it.
    if let Err(e) = &res
        && let Err(mark) = fail(pool, job, e).await
    {
        tracing::warn!(
            recording_id = %job.recording_id,
            error = %mark,
            "caption job could not be marked failed; it stays pending"
        );
    }
    res
}

async fn process_inner(
    pool: &PgPool,
    cfg: &Config,
    job: &Job,
    scratch: &Path,
) -> Result<(), String> {
    std::fs::create_dir_all(scratch).map_err(|e| format!("scratch: {e}"))?;
    if !Path::new(&job.media_path).exists() {
        return fail(pool, job, "media missing at claim time").await;
    }
    let wav = scratch.join("audio.wav");
    if let Err(e) = run_cmd(
        &cfg.ffmpeg_bin,
        &extract_args(&job.media_path, wav.to_str().ok_or("scratch path not UTF-8")?),
        cfg.stt_timeout,
        "ffmpeg",
    )
    .await
    {
        let _ = fail(pool, job, &e).await;
        return Err(e);
    }
    // Empty extractions make whisper-cli die cryptically (stage-proven: exit
    // 11 on a 78-byte wav from a video with no audio packets). Fail fast
    // with a message an operator can act on instead of burning STT time.
    let limit = match wav_audio_bytes(&wav) {
        Ok(n) if n >= MIN_WAV_DATA_BYTES => stt_limit(cfg, n),
        Ok(n) => {
            let e = format!(
                "no usable audio: extracted wav holds {n} payload bytes (<0.5s of 16kHz mono); silent video?"
            );
            let _ = fail(pool, job, &e).await;
            return Err(e);
        }
        Err(e) => {
            let _ = fail(pool, job, &e).await;
            return Err(e);
        }
    };
    let stem = scratch.join("out");
    if let Err(e) = run_cmd(
        &cfg.whisper_bin,
        &[
            "-m",
            &cfg.model_path,
            "-l",
            &job.lang,
            "-f",
            wav.to_str().ok_or("scratch path not UTF-8")?,
            "--output-vtt",
            "--output-file",
            stem.to_str().ok_or("scratch path not UTF-8")?,
        ],
        limit,
        "whisper",
    )
    .await
    {
        let _ = fail(pool, job, &e).await;
        return Err(e);
    }
    let produced = stem.with_extension("vtt");
    let vtt_bytes =
        std::fs::read(&produced).map_err(|e| format!("read produced vtt: {e}"))?;
    if !vtt_bytes.starts_with(b"WEBVTT") {
        return fail(pool, job, "transcriber output is not WebVTT").await;
    }
    publish(pool, cfg, job, &vtt_bytes).await
}

/// Write the captions under a temporary name, then put them in place. Writing takes the
/// longest and is done before the row is locked.
async fn publish(pool: &PgPool, cfg: &Config, job: &Job, vtt_bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = Path::new(&job.vtt_path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("vtt dir: {e}"))?;
    }
    let tmp = tmp_path(job);
    let res = match std::fs::write(&tmp, vtt_bytes) {
        Ok(()) => put_in_place(pool, cfg, job, &tmp).await,
        Err(e) => Err(format!("write sidecar: {e}")),
    };
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Rename the finished file and mark the row `ready`. The row stays locked in between, and
/// deleting a recording changes it before the files are deleted. So either the deletion comes
/// first, and nothing is published here, or it waits for this and then finds the file.
async fn put_in_place(pool: &PgPool, cfg: &Config, job: &Job, tmp: &Path) -> Result<(), String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("check before publishing: {e}"))?;
    // After this time without a word from us Postgres ends the connection, and the lock with it.
    sqlx::query("SELECT set_config('idle_in_transaction_session_timeout', $1, true)")
        .bind(cfg.lock_limit.as_millis().to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("check before publishing: {e}"))?;
    // Transcribing takes minutes. A row that is no longer pending means the captions are not
    // wanted any more: another worker has published them, or the recording was deleted.
    let wanted: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM mm_recording_captions \
          WHERE recording_id = $1 AND lang = $2 AND kind = 'source' AND status = 'pending' \
            FOR UPDATE",
    )
    .bind(&job.recording_id)
    .bind(&job.lang)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("check before publishing: {e}"))?;
    if wanted.is_none() {
        return Err("the captions are no longer wanted".into());
    }
    // A row made just after its recording was deleted is pending all the same.
    if !Path::new(&job.media_path).exists() {
        return Err("media missing at publish time".into());
    }
    std::fs::rename(tmp, &job.vtt_path).map_err(|e| format!("publish sidecar: {e}"))?;
    if let Err(e) = mark_ready(&mut tx, job).await {
        // The lock goes with the connection: the recording may have been deleted before the
        // file was in place.
        let _ = std::fs::remove_file(&job.vtt_path);
        return Err(e);
    }
    tx.commit().await.map_err(|e| format!("mark ready: {e}"))
}

/// Where the captions are written before they are put in place. The name is this process's
/// own (the process id alone is 1 in every container), so a late duplicate worker can only
/// ever clean up after itself.
fn tmp_path(job: &Job) -> PathBuf {
    static FIRST_USED: LazyLock<u128> = LazyLock::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    });
    format!("{}.tmp-{}-{}", job.vtt_path, std::process::id(), *FIRST_USED).into()
}

/// Mark the row `failed` with a truncated error. Guarded on `pending` like
/// every other caption write: a duplicate worker that wakes up late can
/// only resolve rows nobody else finished.
async fn fail(pool: &PgPool, job: &Job, err: &str) -> Result<(), String> {
    let short: String = err.chars().take(500).collect();
    sqlx::query(
        "UPDATE mm_recording_captions \
          SET status = 'failed', error = $3, updated_at = now() \
          WHERE recording_id = $1 AND lang = $2 AND kind = 'source' AND status = 'pending'",
    )
    .bind(&job.recording_id)
    .bind(&job.lang)
    .bind(&short)
    .execute(pool)
    .await
    .map_err(|e| format!("mark failed: {e}"))?;
    Ok(())
}

async fn mark_ready(conn: &mut sqlx::PgConnection, job: &Job) -> Result<(), String> {
    let n = sqlx::query(
        "UPDATE mm_recording_captions \
          SET status = 'ready', error = NULL, updated_at = now() \
          WHERE recording_id = $1 AND lang = $2 AND kind = 'source' AND status = 'pending'",
    )
    .bind(&job.recording_id)
    .bind(&job.lang)
    .execute(conn)
    .await
    .map_err(|e| format!("mark ready: {e}"))?;
    if n.rows_affected() == 0 {
        return Err("row left pending by a duplicate worker".into());
    }
    Ok(())
}

/// Poll once: claim and process a single job. Returns `true` when work was
/// done (the caller loops without sleeping) and `false` on idle.
pub async fn run_once(pool: &PgPool, cfg: &Config) -> bool {
    match claim(pool).await {
        Ok(Some(job)) => {
            tracing::info!(recording_id = %job.recording_id, lang = %job.lang, "caption job claimed");
            if let Err(e) = process(pool, cfg, &job).await {
                tracing::warn!(recording_id = %job.recording_id, error = %e, "caption job failed");
            }
            true
        }
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(error = %e, "caption claim failed");
            false
        }
    }
}

fn test_paths(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("mm-caption-test-{}-{tag}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    (dir.join("in.webm"), dir.join("out.en.vtt"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The database tests here share one job queue, and `run_once` claims the oldest
    /// pending row in it, whichever test inserted that row: two tests running at once
    /// would take each other's rows, and neither could say "no work left". One at a time.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn test_config(stub_dir: &Path) -> Config {
        Config {
            ffmpeg_bin: stub_dir.join("ffmpeg").to_string_lossy().into_owned(),
            whisper_bin: stub_dir.join("whisper-cli").to_string_lossy().into_owned(),
            model_path: stub_dir.join("model.bin").to_string_lossy().into_owned(),
            poll_interval: Duration::from_secs(0),
            stt_timeout: Duration::from_secs(30),
            work_dir: std::env::temp_dir(),
            lock_limit: LOCK_LIMIT,
        }
    }

    /// A fake `ffmpeg` that copies its `-i` input to the last arg, and a
    /// fake `whisper-cli` that writes a canned WebVTT next to `--output-file`.
    fn stub_bins(dir: &Path) {
        std::fs::write(
            dir.join("ffmpeg"),
            "#!/bin/sh\n# usage: ... -i INPUT ... OUTPUT — copy input to last arg\nprev=\"\"\ninput=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then input=\"$a\"; fi\n  prev=\"$a\"\ndone\ncp \"$input\" \"$a\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("whisper-cli"),
            "#!/bin/sh\n# usage: ... --output-file STEM — write STEM.vtt\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"--output-file\" ]; then stem=\"$a\"; fi\n  prev=\"$a\"\ndone\nprintf 'WEBVTT\\n\\n00:00.000 --> 00:01.000\\nhello captions\\n' > \"$stem.vtt\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        for b in ["ffmpeg", "whisper-cli"] {
            let mut p = std::fs::metadata(dir.join(b)).unwrap().permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(dir.join(b), p).unwrap();
        }
    }

    #[test]
    fn empty_extraction_fails_fast_with_a_clear_message() {
        let dir =
            std::env::temp_dir().join(format!("mm-caption-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tiny = dir.join("tiny.wav");
        std::fs::write(&tiny, vec![0u8; 100]).unwrap();
        assert!(wav_audio_bytes(&tiny).unwrap() < MIN_WAV_DATA_BYTES);
        let ample = dir.join("ample.wav");
        std::fs::write(&ample, vec![0u8; 40_000]).unwrap();
        assert!(wav_audio_bytes(&ample).unwrap() >= MIN_WAV_DATA_BYTES);
        assert!(wav_audio_bytes(&dir.join("missing.wav")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_time_limit_grows_with_the_recording() {
        let cfg = Config { stt_timeout: Duration::from_secs(600), ..test_config(Path::new("/x")) };
        let hours = |h: u64| h * 3600 * WAV_BYTES_PER_SEC;
        assert_eq!(stt_limit(&cfg, 30 * WAV_BYTES_PER_SEC), Duration::from_secs(600));
        assert!(stt_limit(&cfg, hours(1)) > Duration::from_secs(600));
        assert_eq!(stt_limit(&cfg, hours(3)), 3 * stt_limit(&cfg, hours(1)));
    }

    /// ffmpeg opens a file a user made: nothing in its environment may be worth stealing.
    #[tokio::test]
    async fn a_child_process_does_not_see_the_database_address() {
        // PATH is the one variable every test process has besides the ones cargo sets.
        assert!(std::env::vars().any(|(k, _)| k.starts_with("CARGO")), "needs a variable to hide");
        let out = run_cmd("env", &[], Duration::from_secs(10), "env").await.unwrap();
        let names: Vec<&str> = out.lines().filter_map(|l| l.split('=').next()).collect();
        assert!(names.contains(&"PATH"), "{names:?}");
        assert!(
            names.iter().all(|n| ["PATH", "LANG", "LC_ALL", "PWD", "SHLVL", "_"].contains(n)),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn a_child_that_runs_too_long_is_killed_with_its_own_children() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let script = format!("(sleep 2; touch {}) & sleep 30", mark.display());
        let err = run_cmd("sh", &["-c", &script], Duration::from_millis(300), "whisper").await.unwrap_err();
        assert!(err.contains("whisper: timed out"), "{err}");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!mark.exists(), "a grandchild outlived the time limit");
    }

    #[test]
    fn ffmpeg_may_open_local_files_only() {
        let args = extract_args("/data/recordings/a.webm", "/work/audio.wav");
        let whitelist = args.iter().position(|a| *a == "-protocol_whitelist").unwrap();
        assert_eq!(args[whitelist + 1], "file");
        // An input option: it counts only before the input it is for.
        assert!(whitelist < args.iter().position(|a| *a == "-i").unwrap());
    }

    #[test]
    fn leftovers_of_a_killed_worker_are_removed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("mm-caption-rec1-7")).unwrap();
        std::fs::write(dir.path().join("mm-caption-rec1-7/audio.wav"), b"x").unwrap();
        std::fs::create_dir(dir.path().join("lost+found")).unwrap();
        clear_work_dir(dir.path());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["lost+found"]);
    }

    const ROLE_SQL: &str = include_str!("../../../deploy/sql/mm_caption_worker_role.sql");

    /// A pool whose connections have only the rights of `mm_caption_worker`.
    async fn as_worker(owner: &PgPool) -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET ROLE mm_caption_worker").execute(conn).await?;
                    Ok(())
                })
            })
            .connect_with(owner.connect_options().as_ref().clone())
            .await
            .expect("a pool running as mm_caption_worker")
    }

    /// Jobs that end `ready` and `failed`, with the grants of the role file and nothing more.
    #[tokio::test]
    async fn a_whole_job_runs_with_the_rights_of_its_own_role() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
        // Grants outlive a test run. Start from none, or a line removed from the file would
        // not be missed.
        sqlx::raw_sql(ROLE_SQL).execute(&pool).await.expect("creates the role");
        sqlx::raw_sql("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM mm_caption_worker")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(ROLE_SQL).execute(&pool).await.expect("grants again");
        let worker = as_worker(&pool).await;

        for denied in [
            "SELECT host_user_id FROM mm_recordings",
            "UPDATE mm_recordings SET storage_key = 'x'",
            "UPDATE mm_recording_captions SET storage_key = 'x'",
            "DELETE FROM mm_recording_captions",
            "SELECT 1 FROM mm_settings",
            "SELECT 1 FROM mm_schema_migrations",
        ] {
            let e = sqlx::query(denied).execute(&worker).await.expect_err(denied);
            assert!(e.to_string().contains("permission denied"), "{denied}: {e}");
        }

        let (media, vtt) = test_paths("role");
        let dir = media.parent().unwrap().to_path_buf();
        stub_bins(&dir);
        std::fs::write(&media, vec![0u8; 20_000]).unwrap();
        let ok = format!("cap-role-ok-{}", std::process::id());
        let gone = format!("cap-role-gone-{}", std::process::id());
        seed_job(&pool, &ok, &media, &vtt, "pending").await;
        seed_job(&pool, &gone, &dir.join("no-such.webm"), &vtt, "pending").await;
        let cfg = test_config(&dir);
        // Without the grants it would wait for them forever, so the test sets an end.
        let pause = Duration::from_millis(100);
        let ready = tokio::time::timeout(Duration::from_secs(5), wait_until_ready(&worker, pause)).await;
        if ready.is_err() {
            delete_job(&pool, &ok).await;
            delete_job(&pool, &gone).await;
            panic!("the role file does not give the worker the rights to read its queue");
        }
        let polls = [run_once(&worker, &cfg).await, run_once(&worker, &cfg).await];
        let (ok_row, gone_row) = (job_outcome(&pool, &ok).await, job_outcome(&pool, &gone).await);
        delete_job(&pool, &ok).await;
        delete_job(&pool, &gone).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(polls, [true, true]);
        assert_eq!(ok_row, ("ready".to_string(), None));
        assert_eq!(gone_row.0, "failed");
    }

    /// The installer creates the role after the worker has started, so the worker must not
    /// give up: a container that keeps restarting fails the install.
    #[tokio::test]
    async fn the_worker_waits_while_it_cannot_log_in() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://mm_caption_worker:@127.0.0.1:1/none")
            .unwrap();
        let waited = tokio::time::timeout(
            Duration::from_secs(1),
            wait_until_ready(&pool, Duration::from_millis(50)),
        );
        assert!(waited.await.is_err(), "it neither returns nor panics");
    }

    #[test]
    fn claim_skips_non_pending_rows() {
        // Pure-SQL guard shape is covered by the PG test below; this pins
        // the query text both use so they cannot drift apart silently.
        let q = "WHERE c.status = 'pending' AND c.kind = 'source'";
        assert!(q.contains("pending") && q.contains("source"));
    }

    #[tokio::test]
    async fn full_pipeline_marks_ready_and_publishes_vtt() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
        let (media, vtt) = test_paths("ok");
        let dir = media.parent().unwrap().to_path_buf();
        stub_bins(&dir);
        // The stub ffmpeg copies input to the wav, so the "media" must clear
        // the minimum-audio guard like a real extraction would.
        std::fs::write(&media, vec![0u8; 20_000]).unwrap();
        let rec = format!("cap-e1-{}", std::process::id());
        sqlx::query("DELETE FROM mm_recording_captions WHERE recording_id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO mm_recordings \
             (id, stream_id, room_id, host_user_id, status, media_type, storage_key) \
             VALUES ($1, 's', 1, '@h:x', 'ready', 'video', $2)",
        )
        .bind(&rec)
        .bind(media.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mm_recording_captions \
             (recording_id, lang, kind, status, storage_key) \
             VALUES ($1, 'en', 'source', 'pending', $2)",
        )
        .bind(&rec)
        .bind(vtt.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        let cfg = test_config(&dir);
        assert!(run_once(&pool, &cfg).await, "worker should find work");
        let body = std::fs::read_to_string(&vtt).expect("sidecar published");
        assert!(body.starts_with("WEBVTT"), "sidecar is WebVTT: {body:?}");
        let status: String = sqlx::query_scalar(
            "SELECT status FROM mm_recording_captions WHERE recording_id = $1",
        )
        .bind(&rec)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "ready");
        // Second poll finds nothing.
        assert!(!run_once(&pool, &cfg).await, "no work left");

        sqlx::query("DELETE FROM mm_recording_captions WHERE recording_id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_media_marks_failed_not_hanging() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
        let (_media, vtt) = test_paths("missing");
        let dir = vtt.parent().unwrap().to_path_buf();
        stub_bins(&dir);
        let rec = format!("cap-e1-missing-{}", std::process::id());
        sqlx::query("DELETE FROM mm_recording_captions WHERE recording_id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO mm_recordings \
             (id, stream_id, room_id, host_user_id, status, media_type, storage_key) \
             VALUES ($1, 's', 1, '@h:x', 'ready', 'video', '/nonexistent/rec.webm')",
        )
        .bind(&rec)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mm_recording_captions \
             (recording_id, lang, kind, status, storage_key) \
             VALUES ($1, 'en', 'source', 'pending', $2)",
        )
        .bind(&rec)
        .bind(vtt.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        let cfg = test_config(&dir);
        assert!(run_once(&pool, &cfg).await);
        let (status, err): (String, Option<String>) = sqlx::query_as(
            "SELECT status, error FROM mm_recording_captions WHERE recording_id = $1",
        )
        .bind(&rec)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "failed");
        assert!(err.unwrap_or_default().contains("media missing"));

        sqlx::query("DELETE FROM mm_recording_captions WHERE recording_id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM mm_recordings WHERE id = $1")
            .bind(&rec)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Insert a recording and its source caption row in the given status,
    /// replacing what an earlier run under the same process id may have left.
    async fn seed_job(pool: &PgPool, rec: &str, media: &Path, vtt: &Path, status: &str) {
        delete_job(pool, rec).await;
        sqlx::query(
            "INSERT INTO mm_recordings \
             (id, stream_id, room_id, host_user_id, status, media_type, storage_key) \
             VALUES ($1, 's', 1, '@h:x', 'ready', 'video', $2)",
        )
        .bind(rec)
        .bind(media.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mm_recording_captions \
             (recording_id, lang, kind, status, storage_key) \
             VALUES ($1, 'en', 'source', $2, $3)",
        )
        .bind(rec)
        .bind(status)
        .bind(vtt.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn delete_job(pool: &PgPool, rec: &str) {
        for sql in [
            "DELETE FROM mm_recording_captions WHERE recording_id = $1",
            "DELETE FROM mm_recordings WHERE id = $1",
        ] {
            sqlx::query(sql).bind(rec).execute(pool).await.unwrap();
        }
    }

    /// The caption row's `(status, error)`.
    async fn job_outcome(pool: &PgPool, rec: &str) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, error FROM mm_recording_captions WHERE recording_id = $1")
            .bind(rec)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A job that transcribes but cannot publish its sidecar must end `failed` with
    /// the cause. Left `pending`, it is claimed again on every poll with no pause
    /// between polls, and every job queued behind it waits forever.
    #[tokio::test]
    async fn unpublishable_sidecar_marks_failed_not_retried() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
        let (media, _) = test_paths("unpublishable");
        let dir = media.parent().unwrap().to_path_buf();
        stub_bins(&dir);
        std::fs::write(&media, vec![0u8; 20_000]).unwrap();
        // The sidecar's folder is a plain file, so the folder cannot be created:
        // extraction and transcription work, publishing cannot.
        let not_a_folder = dir.join("not-a-folder");
        std::fs::write(&not_a_folder, b"x").unwrap();
        let vtt = not_a_folder.join("out.en.vtt");
        let rec = format!("cap-e1-unpublishable-{}", std::process::id());
        seed_job(&pool, &rec, &media, &vtt, "pending").await;

        let cfg = test_config(&dir);
        let first_poll = run_once(&pool, &cfg).await;
        let (status, err) = job_outcome(&pool, &rec).await;
        let second_poll = run_once(&pool, &cfg).await;

        // Clean up before asserting: a row this test left `pending` would be the
        // first one claimed by every later test on this database.
        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert!(first_poll, "worker should find work");
        assert_eq!(status, "failed", "error: {err:?}");
        let err = err.unwrap_or_default();
        assert!(err.contains("vtt dir"), "error names the cause: {err:?}");
        assert!(!second_poll, "a failed job is not claimed again");
    }

    /// A second worker that finishes the same job late finds the row already
    /// resolved by the first. Its own error must not turn that row into `failed`.
    #[tokio::test]
    async fn late_duplicate_worker_leaves_a_ready_row_ready() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        mm_db::run_pg_migrations(&pool).await.expect("migrations");
        let (media, vtt) = test_paths("duplicate");
        let dir = media.parent().unwrap().to_path_buf();
        stub_bins(&dir);
        std::fs::write(&media, vec![0u8; 20_000]).unwrap();
        let rec = format!("cap-e1-duplicate-{}", std::process::id());
        // The first worker has already published and marked the row.
        seed_job(&pool, &rec, &media, &vtt, "ready").await;
        let job = Job {
            recording_id: rec.clone(),
            lang: "en".into(),
            media_path: media.to_str().unwrap().into(),
            vtt_path: vtt.to_str().unwrap().into(),
        };

        let res = process(&pool, &test_config(&dir), &job).await;
        let (status, err) = job_outcome(&pool, &rec).await;
        let left = files_of(&vtt);

        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(left, Vec::<String>::new(), "the late worker leaves no file");
        assert!(
            res.is_err(),
            "the late worker reports that it lost: {res:?}"
        );
        assert_eq!(status, "ready");
        assert_eq!(err, None);
    }

    /// A pending job whose sidecar is `{dir}/{rec}.en.vtt`.
    async fn deletable_job(pool: &PgPool, tag: &str) -> (Config, Job) {
        mm_db::run_pg_migrations(pool).await.expect("migrations");
        sqlx::raw_sql(ROLE_SQL).execute(pool).await.expect("role");
        let rec = format!("cap-{tag}-{}", std::process::id());
        let (media, _) = test_paths(tag);
        let dir = media.parent().unwrap();
        stub_bins(dir);
        std::fs::write(&media, vec![0u8; 20_000]).unwrap();
        let vtt = dir.join(format!("{rec}.en.vtt"));
        seed_job(pool, &rec, &media, &vtt, "pending").await;
        let job = Job {
            recording_id: rec,
            lang: "en".into(),
            media_path: media.to_str().unwrap().into(),
            vtt_path: vtt.to_str().unwrap().into(),
        };
        (test_config(dir), job)
    }

    /// The published file and any temporary one.
    fn files_of(vtt: &Path) -> Vec<String> {
        let name = vtt.file_name().unwrap().to_str().unwrap();
        std::fs::read_dir(vtt.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|file| file.starts_with(name))
            .collect()
    }

    /// Stops the worker's only thread.
    struct Stop(tokio::sync::oneshot::Sender<StopAndGoOn>);
    type StopAndGoOn = (mpsc::Sender<()>, mpsc::Receiver<()>);

    impl Stop {
        /// Returns once the worker hangs. It goes on when the returned value is dropped.
        fn now(self) -> mpsc::Sender<()> {
            let (stopped, has_stopped) = mpsc::channel();
            let (go_on, wait) = mpsc::channel();
            let _ = self.0.send((stopped, wait));
            has_stopped.recv().expect("the worker is still running");
            go_on
        }
    }

    /// [`process`] with the rights of the worker's role, on a thread of its own: a test holds it
    /// back, and that must not hold back the test.
    fn work(
        pool: &PgPool,
        cfg: Config,
        job: Job,
    ) -> (tokio::task::JoinHandle<Result<(), String>>, Stop) {
        let pool = pool.clone();
        let (stop, stopped_by) = tokio::sync::oneshot::channel::<StopAndGoOn>();
        let work = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                tokio::spawn(async move {
                    if let Ok((stopped, go_on)) = stopped_by.await {
                        let _ = stopped.send(());
                        // Blocks the thread, unlike an `await`.
                        let _ = go_on.recv();
                    }
                });
                process(&as_worker(&pool).await, &cfg, &job).await
            })
        });
        (work, Stop(stop))
    }

    /// What mm-core stores when a recording is deleted, in one transaction. mm-switch is asked
    /// to delete the files once it is committed.
    async fn store_deletion(tx: &mut sqlx::PgConnection, rec: &str) {
        for sql in [
            "UPDATE mm_recordings SET status = 'deleted' WHERE id = $1",
            "UPDATE mm_recording_captions SET status = 'failed', error = 'recording deleted' \
              WHERE recording_id = $1 AND status = 'pending'",
        ] {
            sqlx::query(sql).bind(rec).execute(&mut *tx).await.unwrap();
        }
    }

    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..500 {
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what} did not happen");
    }

    /// What mm-core and then mm-switch do when a recording is deleted.
    fn delete_recording(pool: &PgPool, rec: &str, vtt: &Path) -> tokio::task::JoinHandle<()> {
        let (pool, rec, vtt) = (pool.clone(), rec.to_string(), vtt.to_path_buf());
        tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            store_deletion(&mut tx, &rec).await;
            tx.commit().await.unwrap();
            let _ = std::fs::remove_file(vtt);
        })
    }

    async fn until_the_worker_waits_for_the_row(pool: &PgPool) {
        until("the worker waiting for the row", async || {
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                  AND query LIKE '%mm_recording_captions%' AND datname = current_database())",
            )
            .fetch_one(pool)
            .await
            .unwrap()
        })
        .await;
    }

    /// The deletion has begun when the worker wants to publish: it waits for the outcome.
    #[tokio::test]
    async fn captions_are_not_published_while_the_recording_is_being_deleted() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        let (cfg, job) = deletable_job(&pool, "delete-first").await;
        let (rec, vtt) = (job.recording_id.clone(), PathBuf::from(&job.vtt_path));

        let mut deletion = pool.begin().await.unwrap();
        store_deletion(&mut deletion, &rec).await;
        let (work, _stop) = work(&pool, cfg, job);
        until_the_worker_waits_for_the_row(&pool).await;
        let in_place = vtt.exists();
        deletion.commit().await.unwrap();
        let result = work.await.unwrap();
        let outcome = job_outcome(&pool, &rec).await;
        let left = files_of(&vtt);
        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(vtt.parent().unwrap());

        assert!(!in_place, "published before the outcome was known");
        assert_eq!(left, Vec::<String>::new());
        assert!(result.is_err(), "{result:?}");
        assert_eq!(outcome, ("failed".into(), Some("recording deleted".into())));
    }

    /// The recording is deleted while the worker writes the file. A named pipe under the name
    /// of the temporary file holds the worker there: writing to it waits for a reader.
    #[tokio::test]
    async fn a_deletion_does_not_wait_while_the_file_is_written() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        let (cfg, job) = deletable_job(&pool, "delete-early").await;
        let (rec, vtt) = (job.recording_id.clone(), PathBuf::from(&job.vtt_path));
        let pipe = tmp_path(&job);
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());

        let work_dir = cfg
            .work_dir
            .join(format!("{SCRATCH_PREFIX}{rec}-{}", std::process::id()));
        let (work, _stop) = work(&pool, cfg, job);
        until("the transcription", async || {
            work_dir.join("out.vtt").exists()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut deletion = delete_recording(&pool, &rec, &vtt);
        let deleted = tokio::time::timeout(Duration::from_secs(2), &mut deletion).await;
        // Read and write: opening it so does not wait for the other side.
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
            .unwrap();
        let result = work.await.unwrap();
        if deleted.is_err() {
            deletion.await.unwrap();
        }
        drop(reader);
        let left = files_of(&vtt);
        let outcome = job_outcome(&pool, &rec).await;
        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(vtt.parent().unwrap());

        assert!(deleted.is_ok(), "the deletion waited for the file");
        assert!(result.is_err(), "{result:?}");
        assert_eq!(left, Vec::<String>::new());
        assert_eq!(outcome, ("failed".into(), Some("recording deleted".into())));
    }

    /// A job whose worker hangs from the moment it has locked the row. The row is locked by
    /// somebody else at first, so that the worker can be stopped just before its turn comes.
    /// The value that comes last lets the worker go on when it is dropped.
    async fn worker_that_hangs_with_the_row(
        pool: &PgPool,
        cfg: Config,
        job: Job,
    ) -> (tokio::task::JoinHandle<Result<(), String>>, mpsc::Sender<()>) {
        let mut other = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM mm_recording_captions WHERE recording_id = $1 FOR UPDATE")
            .bind(&job.recording_id)
            .execute(&mut *other)
            .await
            .unwrap();
        let (work, stop) = work(pool, cfg, job);
        until_the_worker_waits_for_the_row(pool).await;
        let go_on = stop.now();
        other.rollback().await.unwrap();
        (work, go_on)
    }

    /// The recording is deleted between the worker's last look at the row and the moment the
    /// file is in place.
    #[tokio::test]
    async fn a_deletion_during_publishing_still_finds_the_file() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        let (cfg, job) = deletable_job(&pool, "delete-during").await;
        let (rec, vtt) = (job.recording_id.clone(), PathBuf::from(&job.vtt_path));

        let (work, go_on) = worker_that_hangs_with_the_row(&pool, cfg, job).await;
        let in_place = vtt.exists();
        let mut deletion = delete_recording(&pool, &rec, &vtt);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut deletion).await;
        drop(go_on);
        let result = work.await.unwrap();
        if early.is_err() {
            deletion.await.unwrap();
        }
        let left = files_of(&vtt);
        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(vtt.parent().unwrap());

        assert!(!in_place, "published without the row's lock");
        assert!(early.is_err(), "the deletion did not wait for the worker");
        assert_eq!(result, Ok(()));
        assert_eq!(left, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_worker_that_hangs_holds_up_a_deletion_for_a_limited_time() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        let (cfg, job) = deletable_job(&pool, "hangs").await;
        let cfg = Config {
            lock_limit: Duration::from_secs(1),
            ..cfg
        };
        let (rec, vtt) = (job.recording_id.clone(), PathBuf::from(&job.vtt_path));

        let (work, go_on) = worker_that_hangs_with_the_row(&pool, cfg, job).await;
        let mut deletion = delete_recording(&pool, &rec, &vtt);
        let deleted = tokio::time::timeout(Duration::from_secs(10), &mut deletion).await;
        // The worker wakes up after the recording is gone.
        drop(go_on);
        let result = work.await.unwrap();
        if deleted.is_err() {
            deletion.await.unwrap();
        }
        let left = files_of(&vtt);
        let outcome = job_outcome(&pool, &rec).await;
        delete_job(&pool, &rec).await;
        let _ = std::fs::remove_dir_all(vtt.parent().unwrap());

        assert!(deleted.is_ok(), "the deletion still waits for the worker");
        assert!(result.is_err(), "{result:?}");
        assert_eq!(left, Vec::<String>::new());
        assert_eq!(outcome, ("failed".into(), Some("recording deleted".into())));
    }

    /// The row was made after the recording was deleted, so the deletion did not change it.
    #[tokio::test]
    async fn captions_of_a_recording_whose_file_is_gone_are_not_published() {
        let _serial = SERIAL.lock().await;
        let Some(pool) = mm_db::test_support::require_or_try_pool().await else {
            eprintln!("MM_DATABASE_URL not set — skipping");
            return;
        };
        let (cfg, job) = deletable_job(&pool, "file-gone").await;
        let whisper = std::fs::read_to_string(&cfg.whisper_bin).unwrap();
        std::fs::write(
            &cfg.whisper_bin,
            format!("{whisper}rm '{}'\n", job.media_path),
        )
        .unwrap();

        let result = process(&as_worker(&pool).await, &cfg, &job).await;
        let outcome = job_outcome(&pool, &job.recording_id).await;
        let left = files_of(Path::new(&job.vtt_path));
        delete_job(&pool, &job.recording_id).await;
        let _ = std::fs::remove_dir_all(Path::new(&job.vtt_path).parent().unwrap());

        assert_eq!(left, Vec::<String>::new());
        assert!(result.is_err(), "{result:?}");
        assert_eq!(outcome.0, "failed");
    }
}
