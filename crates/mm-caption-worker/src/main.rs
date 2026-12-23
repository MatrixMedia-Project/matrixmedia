//! mm-caption-worker: batch caption engine (video-to-text E1, CPU).
//!
//! Polls `mm_recording_captions` for `pending` source rows and resolves
//! each through ffmpeg + whisper.cpp. Crash-safe: a dead worker leaves
//! rows `pending` for the next poll. Runs as the `mm-caption-worker`
//! compose service (always on); GPU large-v3 + MT/summary arrive in E2.

use mm_caption_worker::{clear_work_dir, run_once, wait_until_ready, Config};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .compact()
        .init();

    let database_url = std::env::var("MM_CAPTION_DATABASE_URL").map_err(|_| {
        anyhow::anyhow!("MM_CAPTION_DATABASE_URL must point at the mm-postgres database")
    })?;
    // Lazy: the database may not know this worker's role yet (wait_until_ready). The tables
    // are mm-core's: this worker has no right to change them.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy(&database_url)?;

    let cfg = Config::from_env();
    // The shared /tmp is left alone: only a folder set for this worker is its own.
    if std::env::var_os("MM_CAPTION_WORK_DIR").is_some() {
        clear_work_dir(&cfg.work_dir);
    }
    tracing::info!(
        whisper = %cfg.whisper_bin,
        model = %cfg.model_path,
        poll_secs = cfg.poll_interval.as_secs(),
        "caption worker started (E1: source-language CPU STT)"
    );
    wait_until_ready(&pool, cfg.poll_interval).await;
    loop {
        if !run_once(&pool, &cfg).await {
            tokio::time::sleep(cfg.poll_interval).await;
        }
    }
}
