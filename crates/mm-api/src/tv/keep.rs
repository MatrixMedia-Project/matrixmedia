//! What the pool sync does about TVs, every ten seconds.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mm_core::metrics_global::TVS_PLAYING;
use mm_core::switch_client::switch_viewer_id;
use mm_db::tvs_db;

use super::{SILENT_AFTER, Tvs, hang_up, tvs};
use crate::seats::Look;
use crate::state::SharedState;
use crate::switch_pool::SwitchPool;

/// A TV that has been silent for so long is forgotten. Until then one that lost its network finds
/// its way back.
const GONE_AFTER: Duration = Duration::from_secs(10 * 60);

/// So long a TV can hear that its broadcast is over.
const OVER_FOR: Duration = Duration::from_secs(60 * 60);

/// After the start, and after a gap in which nobody looked, TVs get so long to be heard of again
/// before any is forgotten.
const SETTLE: Duration = Duration::from_secs(2 * 60);

/// A longer time between two steps is such a gap.
const GAP: Duration = Duration::from_secs(60);

/// How long somebody has looked without a gap.
#[derive(Debug, Default)]
struct Looking(Option<(Instant, Instant)>);

impl Looking {
    /// Somebody looks now.
    fn at(&mut self, now: Instant) -> Duration {
        let since = match self.0 {
            Some((since, last)) if now - last <= GAP => since,
            _ => now,
        };
        self.0 = Some((since, now));
        now - since
    }
}

/// The step, as the pool sync holds it.
#[derive(Clone)]
pub struct TvKeeper {
    state: SharedState,
    settle: Duration,
    looking: Arc<Mutex<Looking>>,
}

impl TvKeeper {
    pub fn new(state: SharedState) -> Self {
        Self { state, settle: SETTLE, looking: Arc::default() }
    }

    /// For tests: forget TVs that are gone without waiting first.
    pub fn with_settle(mut self, settle: Duration) -> Self {
        self.settle = settle;
        self
    }

    /// Forget the TVs that are gone, and all of them while TVs are switched off. Whoever is on the
    /// list of a media server is there, whether the TV asks or not.
    ///
    /// Returns `look` with the person of every TV that is there: the two sit on one seat. `None`
    /// when that could not be found out. Then nobody can be said to be gone.
    pub(crate) async fn run_once(&self, pool: &Arc<SwitchPool>, look: Look) -> Option<Look> {
        let step = async {
            self.tidy(pool, &look).await?;
            self.with_people(&look).await
        };
        step.await
            .inspect_err(|e| {
                tracing::warn!(error = %e, "tv: the TVs could not be read; no viewer's seat is freed this tick");
            })
            .ok()
    }

    async fn with_people(&self, look: &Look) -> sqlx::Result<Look> {
        let mut listed = look.listed.clone();
        let ids: Vec<&str> = look.listed.keys().map(String::as_str).collect();
        for tv in tvs_db::there(&self.state.db_pool, &ids, SILENT_AFTER).await? {
            let node = look.listed.get(&tv.viewer_id).cloned().flatten();
            listed.entry(switch_viewer_id(&tv.stream_id, &tv.user_id)).or_insert(node);
        }
        Ok(Look { listed, ..*look })
    }

    async fn tidy(&self, pool: &Arc<SwitchPool>, look: &Look) -> sqlx::Result<()> {
        let db = &self.state.db_pool;
        match tvs(&self.state, &self.state.config()) {
            Tvs::NotKnown => return Ok(()),
            Tvs::Off => {
                let stopped = tvs_db::forget_all(db).await?;
                if !stopped.is_empty() {
                    tracing::info!(stopped = stopped.len(), "tv: switched off, every TV is stopped");
                }
                stopped.into_iter().for_each(|viewer| hang_up(Some(pool), viewer));
            }
            Tvs::On => {
                let listed: Vec<&str> = look.listed.keys().map(String::as_str).collect();
                tvs_db::seen(db, &listed).await?;
                // Silence is only what was really heard: every media server has answered, now and
                // for some time.
                let looked = self.looking.lock().unwrap_or_else(PoisonError::into_inner).at(Instant::now());
                let heard = looked >= self.settle && look.origin_answered && look.relays_answered;
                let forgotten = tvs_db::tidy(db, heard.then_some(GONE_AFTER), OVER_FOR).await?;
                if forgotten > 0 {
                    tracing::info!(forgotten, "tv: gone, or of a broadcast that is long over");
                }
            }
        }
        TVS_PLAYING.set(tvs_db::count(db, SILENT_AFTER).await?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_starts_the_time_again() {
        let start = Instant::now();
        let secs = |n| Duration::from_secs(n);
        let mut looking = Looking::default();
        assert_eq!(looking.at(start), secs(0));
        assert_eq!(looking.at(start + secs(10)), secs(10));
        assert_eq!(looking.at(start + secs(70)), secs(70), "a slow step is no gap");
        assert_eq!(looking.at(start + secs(131)), secs(0), "nobody looked for 61 seconds");
        assert_eq!(looking.at(start + secs(141)), secs(10));
    }
}
