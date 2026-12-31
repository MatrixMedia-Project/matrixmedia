//! Rule-based trending engine with moka cache.
//!
//! Calculates trending scores based on recent interactions (views/hour)
//! with exponential time decay. Results are cached in moka for 5 minutes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use mm_db::MonetizationDb;
use mm_db::models::TrendingEntry;
use mm_db::monetization_db::PgMonetizationDb;

/// A trending stream with metadata for display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendingStream {
    pub stream_id: String,
    pub title: Option<String>,
    pub host_user_id: String,
    pub viewer_count: i32,
    pub trending_score: f64,
    /// Origin server for catalogue-sourced (remote) entries (R5);
    /// `None` for local interaction-scored streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_server: Option<String>,
}

/// Rule-based trending engine with moka-backed caching.
///
/// Calculates trending scores using the formula:
///   `score = interactions_per_hour * time_decay_factor`
///
/// where `time_decay_factor = 1 / (1 + hours_since_start)`.
pub struct TrendingEngine {
    pg: PgPool,
    /// This server's name (`config.matrix.server_name`): the visibility gates tell
    /// our own catalogue rows and channels from a peer's by it.
    local_origin: String,
    cache: Cache<String, Arc<Vec<TrendingStream>>>,
    /// Bumped by every invalidation, so a computation that spans one can tell.
    generation: AtomicU64,
    /// The last list computed across an invalidation (so not cached): the answer for
    /// the callers that waited on that computation.
    discarded: std::sync::Mutex<Option<Arc<Vec<TrendingStream>>>>,
}

impl TrendingEngine {
    /// Create a new trending engine backed by the given PgPool. `local_origin` is
    /// this server's name (`config.matrix.server_name`).
    ///
    /// Cache entries expire after 5 minutes and the cache holds at most
    /// 100 entries (one per period).
    pub fn new(pg: PgPool, local_origin: String) -> Self {
        let cache = Cache::builder()
            .max_capacity(100)
            .time_to_live(Duration::from_secs(300))
            .build();
        Self {
            pg,
            local_origin,
            cache,
            generation: AtomicU64::new(0),
            discarded: std::sync::Mutex::new(None),
        }
    }

    /// Calculate trending scores from raw interaction data and write them to the
    /// `mm_trending_cache` table ([`Self::compute_trending`], then the write).
    pub async fn calculate_trending(&self) -> Vec<TrendingStream> {
        let results = self.compute_trending().await;
        self.persist_trending(&results).await;
        results
    }

    /// Calculate trending scores from raw interaction data, without writing them
    /// anywhere.
    ///
    /// Queries the last hour of interactions, groups by stream,
    /// applies time decay, and returns sorted results.
    pub async fn compute_trending(&self) -> Vec<TrendingStream> {
        let one_hour_ago = Utc::now() - chrono::Duration::hours(1);

        // One query for aggregates AND metadata. This used to be an aggregate query
        // followed by a per-row `SELECT ... FROM mm_streams WHERE id = $1` — 100 extra
        // round-trips per calculation, on an endpoint that is UNAUTHENTICATED.
        //
        // INNER JOIN, and only streams that pass the live-row rule: discoverable and not
        // E2EE (what `catalog_db::live_entry_for_stream` checks), in a room that is a
        // listed channel (its local `kind=room` row exists), host not suspended. Anyone
        // can read trending, so an interaction must never surface a stream that could
        // not be catalogued. An interaction whose stream row is gone cannot be
        // checked, so it is dropped (fail closed) instead of scoring with no metadata.
        let interactions_sql = format!(
            "SELECT i.stream_id,
                    COUNT(*) AS interaction_count,
                    MAX(i.created_at) AS last_interaction_at,
                    s.title,
                    s.host_user_id,
                    s.participant_count
             FROM mm_user_interactions i
             JOIN mm_streams s ON s.id = i.stream_id
             JOIN mm_rooms m ON m.id = s.room_id
             WHERE i.created_at > $1{rule}
             GROUP BY i.stream_id, s.title, s.host_user_id, s.participant_count
             ORDER BY interaction_count DESC
             LIMIT 100",
            rule = live_row_rule_sql("s", "m", "$2"),
        );
        let rows = sqlx::query_as::<_, InteractionAggregate>(&interactions_sql)
        .bind(one_hour_ago)
        .bind(&self.local_origin)
        .fetch_all(&self.pg)
        .await
        .unwrap_or_default();

        // One `now` for the whole batch. Calling Utc::now() per row meant two rows with
        // identical interaction data could score differently depending on how long the
        // loop took to reach them.
        let now = Utc::now();
        let mut results = Vec::with_capacity(rows.len());

        for row in &rows {
            // Time decay: more recent interactions score higher.
            let hours_old = (now - row.last_interaction_at).num_minutes().max(0) as f64 / 60.0;
            let decay = 1.0 / (1.0 + hours_old);
            let score = row.interaction_count as f64 * decay;

            results.push(TrendingStream {
                stream_id: row.stream_id.clone(),
                title: row.title.clone(),
                host_user_id: row.host_user_id.clone(),
                viewer_count: row.participant_count,
                trending_score: score,
                origin_server: None,
            });
        }

        results.sort_by(by_score_desc);

        // Candidate fix (R1): every public live catalogue stream is a
        // candidate, even with zero interactions in the window —
        // otherwise a quiet server's live streams are invisible
        // everywhere. They sort below interacted streams (score 0).
        // Only rows that pass the same visibility gates as search.
        let catalogue_live_sql = format!(
            "SELECT c.resource_id, c.title, c.host_user_id, c.viewer_count, c.origin_server
             FROM mm_public_catalogue c
             WHERE c.kind = 'live' AND c.status = 'live'{gate}",
            gate = mm_db::catalog_db::visibility_gate_sql("c", "$1"),
        );
        let catalogue_live: Vec<(String, Option<String>, Option<String>, i32, String)> =
            sqlx::query_as(&catalogue_live_sql)
                .bind(&self.local_origin)
                .fetch_all(&self.pg)
                .await
                .unwrap_or_default();
        {
            let seen: std::collections::HashSet<String> =
                results.iter().map(|r| r.stream_id.clone()).collect();
            for (id, title, host, viewers, origin) in catalogue_live {
                if !seen.contains(id.as_str()) {
                    results.push(TrendingStream {
                        stream_id: id,
                        title,
                        host_user_id: host.unwrap_or_default(),
                        // Trust cap (R5): an origin cannot buy rank
                        // with inflated self-reported viewer counts.
                        viewer_count: viewers.min(100),
                        trending_score: 0.0,
                        origin_server: Some(origin),
                    });
                }
            }
        }

        results
    }

    /// Write `results` to the `mm_trending_cache` table, so other services can read
    /// them. Best-effort: a failure is logged.
    async fn persist_trending(&self, results: &[TrendingStream]) {
        let db = PgMonetizationDb::new(self.pg.clone());
        let entries: Vec<TrendingEntry> = results
            .iter()
            .map(|r| TrendingEntry {
                id: Uuid::new_v4(),
                stream_id: r.stream_id.clone(),
                period: "hourly".to_string(),
                trending_score: r.trending_score,
                calculated_at: Utc::now(),
            })
            .collect();

        if let Err(e) = db.update_trending_cache("hourly", &entries).await {
            tracing::warn!(error = %e, "Failed to update trending cache in DB");
        }
    }

    /// Get cached trending streams. Recalculates if cache is empty or expired; only
    /// a recalculation that stays cached writes the `mm_trending_cache` table.
    pub async fn get_trending(&self, limit: usize) -> Vec<TrendingStream> {
        self.cached_or_compute(limit, self.compute_trending(), |list| async move {
            self.persist_trending(&list).await;
        })
        .await
    }

    /// The first `limit` of the cached list, or of `compute`'s when nothing is cached.
    /// Concurrent misses share one computation (moka coalesces them).
    ///
    /// A list computed while an invalidation landed may predate what the
    /// invalidation was for (an unlist, a moderation action): it is not cached, so
    /// the next read computes again. It is still the answer for the caller that
    /// computed it and for every caller that waited on it (they share it through
    /// `discarded`), so an invalidation never multiplies computations.
    ///
    /// `persist` (the `mm_trending_cache` table write) runs once per computation that
    /// stays cached, by the caller that computed it, and never for a discarded one.
    async fn cached_or_compute<P: std::future::Future<Output = ()>>(
        &self,
        limit: usize,
        compute: impl std::future::Future<Output = Vec<TrendingStream>>,
        persist: impl FnOnce(Arc<Vec<TrendingStream>>) -> P,
    ) -> Vec<TrendingStream> {
        let mut compute = Some(compute);
        // Set by our own `init` when its list is the one cached: the generation it ran in.
        let mut cached_here: Option<u64> = None;
        let cached = self
            .cache
            .optionally_get_with(CACHE_KEY.to_string(), async {
                let compute = compute.take()?;
                let generation = self.generation.load(Ordering::Acquire);
                let list = Arc::new(compute.await);
                if self.generation.load(Ordering::Acquire) == generation {
                    cached_here = Some(generation);
                    Some(list)
                } else {
                    // Shared with every caller that waited on this computation (moka
                    // hands them the `None`), so none of them computes again.
                    *self.discarded.lock().unwrap_or_else(|e| e.into_inner()) = Some(list);
                    None
                }
            })
            .await;
        let list = match cached {
            Some(list) => {
                if let Some(generation) = cached_here {
                    if self.generation.load(Ordering::Acquire) == generation {
                        persist(list.clone()).await;
                    } else {
                        // An invalidation landed between the check above and moka's
                        // insert: the list must not stay cached.
                        self.cache.invalidate(CACHE_KEY).await;
                    }
                }
                list
            }
            None => self
                .discarded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_default(),
        };
        list.iter().take(limit).cloned().collect()
    }

    /// Force-invalidate the cache (e.g. after a bulk signal import, an unlist, a
    /// moderation action). A computation already running when this lands does not
    /// cache its list (see `cached_or_compute`).
    pub async fn invalidate_cache(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.cache.invalidate(CACHE_KEY).await;
    }
}

/// The cache's one key.
const CACHE_KEY: &str = "hourly";

/// The live-row rule for a local stream, as `AND …` conditions: discoverable and not
/// E2EE (what `catalog_db::live_entry_for_stream` checks), its room a listed channel
/// (a local `kind=room` row for the room's matrix id), host not suspended, and not only
/// for people whom the host has let in. `stream`
/// aliases `mm_streams`, `room` its `mm_rooms` row, and `origin_param` is the
/// placeholder bound to this server's name. All three are pasted into the SQL as they
/// are: pass string literals only, never input. Trending and related use the one rule.
pub(crate) fn live_row_rule_sql(stream: &str, room: &str, origin_param: &str) -> String {
    let (s, m, o) = (stream, room, origin_param);
    let only_let_in = mm_db::monetization_db::stream_only_let_in_sql(s);
    format!(
        "
               AND {s}.discoverable AND NOT {s}.e2ee_enabled
               AND EXISTS (SELECT 1 FROM mm_public_catalogue lr_ch
                           WHERE lr_ch.origin_server = {o} AND lr_ch.kind = 'room'
                             AND lr_ch.resource_id = {m}.matrix_room_id)
               AND NOT EXISTS (SELECT 1 FROM mm_user_moderation lr_u
                               WHERE lr_u.user_id = {s}.host_user_id AND lr_u.suspended)
               AND NOT {only_let_in}"
    )
}

/// Internal row from the aggregate+metadata query (an inner join: every row has its
/// stream).
#[derive(Debug, sqlx::FromRow)]
struct InteractionAggregate {
    stream_id: String,
    interaction_count: i64,
    last_interaction_at: chrono::DateTime<Utc>,
    title: Option<String>,
    host_user_id: String,
    participant_count: i32,
}

/// Order two streams by score, highest first.
///
/// `total_cmp`, not `partial_cmp().unwrap()`. The scoring formula cannot produce a NaN
/// today (count >= 1, decay in (0, 1]), so the old unwrap was not a live panic — but it
/// was a panic armed and waiting for the first person to change the formula, and a total
/// order costs nothing.
fn by_score_desc(a: &TrendingStream, b: &TrendingStream) -> std::cmp::Ordering {
    b.trending_score.total_cmp(&a.trending_score)
}

/// Calculate a trending score from interaction count and age.
///
/// Public utility for testing and external use.
///
/// Formula: `interactions * (1 / (1 + hours_since_last))`
pub fn calculate_score(interaction_count: i64, hours_since_last: f64) -> f64 {
    let decay = 1.0 / (1.0 + hours_since_last);
    interaction_count as f64 * decay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_score_recent_interaction() {
        // 100 interactions, 0 hours old -> score = 100.0
        let score = calculate_score(100, 0.0);
        assert!((score - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_score_decays_with_time() {
        // 100 interactions, 1 hour old -> score = 50.0
        let score = calculate_score(100, 1.0);
        assert!((score - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_score_zero_interactions() {
        let score = calculate_score(0, 0.5);
        assert!((score - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_score_heavy_decay() {
        // 100 interactions, 9 hours old -> score = 10.0
        let score = calculate_score(100, 9.0);
        assert!((score - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_score_monotonic_decay() {
        // Score should decrease as time increases.
        let s1 = calculate_score(100, 0.0);
        let s2 = calculate_score(100, 0.5);
        let s3 = calculate_score(100, 1.0);
        let s4 = calculate_score(100, 5.0);
        assert!(s1 > s2);
        assert!(s2 > s3);
        assert!(s3 > s4);
    }

    #[test]
    fn test_trending_stream_serialization() {
        let ts = TrendingStream {
            stream_id: "s_abc123".to_string(),
            title: Some("My Stream".to_string()),
            host_user_id: "@alice:example.com".to_string(),
            viewer_count: 42,
            trending_score: 85.5,
            origin_server: None,
        };
        let json = serde_json::to_string(&ts).unwrap();
        assert!(json.contains("s_abc123"));
        assert!(json.contains("85.5"));

        let decoded: TrendingStream = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.stream_id, "s_abc123");
        assert!((decoded.trending_score - 85.5).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn stream(id: &str) -> TrendingStream {
        TrendingStream {
            stream_id: id.to_string(),
            title: None,
            host_user_id: String::new(),
            viewer_count: 0,
            trending_score: 0.0,
            origin_server: None,
        }
    }

    /// An engine whose pool never connects: these tests feed the list directly.
    fn engine() -> TrendingEngine {
        let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:9/none").expect("lazy pool");
        TrendingEngine::new(pool, "test.local".to_string())
    }

    fn ids(list: Vec<TrendingStream>) -> Vec<String> {
        list.into_iter().map(|s| s.stream_id).collect()
    }

    /// Counts the computations and the table writes the tests' `compute`/`persist` make.
    #[derive(Default)]
    struct Counts {
        computed: AtomicUsize,
        persisted: AtomicUsize,
    }

    impl Counts {
        fn get(&self) -> (usize, usize) {
            (
                self.computed.load(Ordering::SeqCst),
                self.persisted.load(Ordering::SeqCst),
            )
        }
    }

    /// `cached_or_compute` with a list that counts its computation and a persist step
    /// that counts table writes.
    async fn read(engine: &TrendingEngine, counts: &Counts, id: &str) -> Vec<String> {
        let list = engine
            .cached_or_compute(
                10,
                async {
                    counts.computed.fetch_add(1, Ordering::SeqCst);
                    vec![stream(id)]
                },
                |_| {
                    counts.persisted.fetch_add(1, Ordering::SeqCst);
                    async {}
                },
            )
            .await;
        ids(list)
    }

    #[tokio::test]
    async fn a_list_computed_across_an_invalidation_is_returned_but_neither_cached_nor_written() {
        let engine = engine();
        let counts = Counts::default();
        let first = engine
            .cached_or_compute(
                10,
                async {
                    counts.computed.fetch_add(1, Ordering::SeqCst);
                    // An unlist lands while the list is being computed.
                    engine.invalidate_cache().await;
                    vec![stream("stale")]
                },
                |_| {
                    counts.persisted.fetch_add(1, Ordering::SeqCst);
                    async {}
                },
            )
            .await;
        assert_eq!(ids(first), ["stale"], "this caller still gets its list");
        assert_eq!(counts.get(), (1, 0), "computed once, table not written");
        assert_eq!(
            read(&engine, &counts, "fresh").await,
            ["fresh"],
            "the stale list was not cached"
        );
        assert_eq!(
            counts.get(),
            (2, 1),
            "the cached computation writes the table once"
        );
    }

    /// N callers that arrive while a computation runs and is then invalidated share its
    /// list: one computation in all, no table write, nobody gets an empty list.
    #[tokio::test]
    async fn callers_waiting_on_a_discarded_computation_share_its_list() {
        const WAITERS: usize = 16;
        let engine = Arc::new(engine());
        let counts = Arc::new(Counts::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let first = {
            let (engine, counts) = (engine.clone(), counts.clone());
            tokio::spawn(async move {
                let compute = async {
                    counts.computed.fetch_add(1, Ordering::SeqCst);
                    started_tx.send(()).ok();
                    go_rx.await.ok();
                    engine.invalidate_cache().await;
                    vec![stream("shared")]
                };
                let persist = |_| {
                    counts.persisted.fetch_add(1, Ordering::SeqCst);
                    async {}
                };
                ids(engine.cached_or_compute(10, compute, persist).await)
            })
        };
        started_rx.await.ok();
        let mut waiters = tokio::task::JoinSet::new();
        for n in 0..WAITERS {
            let (engine, counts) = (engine.clone(), counts.clone());
            waiters.spawn(async move { read(&engine, &counts, &format!("own-{n}")).await });
        }
        // Let every waiter queue up on the running computation, then let it finish.
        tokio::time::sleep(Duration::from_millis(100)).await;
        go_tx.send(()).ok();

        assert_eq!(first.await.unwrap(), ["shared"]);
        while let Some(got) = waiters.join_next().await {
            assert_eq!(
                got.unwrap(),
                ["shared"],
                "a waiter shares the computation's list"
            );
        }
        let (computed, persisted) = counts.get();
        assert!(
            computed <= 2,
            "{computed} computations for {} callers",
            WAITERS + 1
        );
        assert_eq!(persisted, 0, "a discarded computation writes no table rows");
    }

    #[tokio::test]
    async fn an_undisturbed_list_is_cached_and_written_once() {
        let engine = engine();
        let counts = Counts::default();
        assert_eq!(read(&engine, &counts, "a").await, ["a"]);
        assert_eq!(
            read(&engine, &counts, "b").await,
            ["a"],
            "served from the cache"
        );
        assert_eq!(counts.get(), (1, 1), "one computation, one table write");
        engine.invalidate_cache().await;
        assert_eq!(
            read(&engine, &counts, "c").await,
            ["c"],
            "recomputed after an invalidation"
        );
        assert_eq!(counts.get(), (2, 2));
    }
}

#[cfg(test)]
mod sort_tests {
    use super::*;

    fn stream(id: &str, score: f64) -> TrendingStream {
        TrendingStream {
            stream_id: id.to_string(),
            title: None,
            host_user_id: String::new(),
            viewer_count: 0,
            trending_score: score,
            origin_server: None,
        }
    }

    #[test]
    fn sorts_highest_score_first() {
        let mut v = vec![stream("low", 1.0), stream("high", 9.0), stream("mid", 5.0)];
        v.sort_by(by_score_desc);
        let order: Vec<&str> = v.iter().map(|s| s.stream_id.as_str()).collect();
        assert_eq!(order, ["high", "mid", "low"]);
    }

    #[test]
    fn a_nan_score_does_not_panic() {
        // The regression: `partial_cmp().unwrap()` panics the moment any score is NaN,
        // which would take down an UNAUTHENTICATED endpoint. `total_cmp` orders NaN
        // rather than exploding.
        let mut v = vec![
            stream("nan", f64::NAN),
            stream("high", 9.0),
            stream("low", 1.0),
        ];
        v.sort_by(by_score_desc);
        assert_eq!(v.len(), 3, "sort must complete without panicking");

        // The real scores must still be ordered correctly relative to each other; where
        // the NaN lands is unspecified and not worth pinning.
        let high = v.iter().position(|s| s.stream_id == "high").unwrap();
        let low = v.iter().position(|s| s.stream_id == "low").unwrap();
        assert!(high < low, "finite scores keep their descending order");
    }
}
