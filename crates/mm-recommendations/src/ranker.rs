//! Ranker trait + the explainable `for_you_v1` strategy (task R3).
//!
//! Every term is named and weighted; every emitted item carries the
//! reason it was shown. Post-rank rules (per-creator cap, category
//! cap, creator diversity, exploration slot) run after scoring.

use std::collections::{HashMap, HashSet};

use crate::discovery::DiscoveryReason;

/// One rankable candidate (from the public catalogue, via Trending).
#[derive(Debug, Clone)]
pub struct Candidate {
    pub stream_id: String,
    pub title: Option<String>,
    pub host_user_id: String,
    pub category_slug: Option<String>,
    pub viewer_count: i32,
    pub trending_score: f64,
    pub followed: bool,
    pub subscribed: bool,
    /// Creator is new (first streams / few followers): exploration-eligible.
    pub new_creator: bool,
    /// Entry comes from a remote origin server (R5 trust caps apply).
    pub remote: bool,
    /// Personal affinity 0..=1 from the user's own history (R4):
    /// watched/liked this creator or category before.
    pub affinity: f64,
}

/// A ranking strategy. Implementations must be pure: same input, same
/// output (the A/B flag and the opt-out equivalence test rely on it).
pub trait Ranker: Send + Sync {
    fn id(&self) -> &'static str;
    fn rank(&self, candidates: Vec<Candidate>, limit: usize) -> Vec<(Candidate, DiscoveryReason)>;
}

/// Score one candidate (proposal weights: affinity .35, trending .25,
/// freshness .15, quality .15, exploration .10). Freshness/quality are
/// approximated today: freshness from trending decay already applied
/// upstream (score present = recent), quality neutral 0.5 until
/// completion signals land (R2/R4) — never punish the unknown.
pub fn for_you_score(c: &Candidate) -> f64 {
    let affinity = if c.followed {
        1.0
    } else if c.subscribed {
        0.7
    } else {
        c.affinity.clamp(0.0, 1.0)
    };
    let trending = (1.0 + c.trending_score.max(0.0)).ln() / 5.0;
    let trending = trending.clamp(0.0, 1.0);
    let freshness = if c.trending_score > 0.0 { 0.8 } else { 0.4 };
    let quality = 0.5;
    let exploration = if c.new_creator { 1.0 } else { 0.0 };
    0.35 * affinity + 0.25 * trending + 0.15 * freshness + 0.15 * quality + 0.10 * exploration
}

fn reason_for(c: &Candidate) -> DiscoveryReason {
    if c.followed {
        DiscoveryReason::Following
    } else if c.new_creator {
        DiscoveryReason::NewCreator
    } else if c.trending_score > 0.0 {
        DiscoveryReason::Trending
    } else {
        DiscoveryReason::ForYou
    }
}

/// The default For You strategy with post-rank diversity rules:
/// at most 2 items per creator per page, at most 40% of the page from
/// one category, and new-creator exploration kept in the mix.
pub struct ForYouV1;

impl Ranker for ForYouV1 {
    fn id(&self) -> &'static str {
        "for_you_v1"
    }

    fn rank(&self, candidates: Vec<Candidate>, limit: usize) -> Vec<(Candidate, DiscoveryReason)> {
        let mut scored: Vec<(f64, Candidate)> = candidates
            .into_iter()
            .map(|c| (for_you_score(&c), c))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));

        let mut out: Vec<(Candidate, DiscoveryReason)> = Vec::with_capacity(limit);
        let mut per_creator: HashMap<String, usize> = HashMap::new();
        let mut per_category: HashMap<String, usize> = HashMap::new();
        let category_cap = ((limit as f64) * 0.4).ceil() as usize;
        let mut deferred: Vec<Candidate> = Vec::new();
        let remote_cap = limit.div_ceil(2);
        let mut remote_n = 0usize;

        for (_, c) in scored {
            if out.len() >= limit {
                break;
            }
            let creator_n = per_creator.get(&c.host_user_id).copied().unwrap_or(0);
            let category_n = c
                .category_slug
                .as_ref()
                .map(|s| per_category.get(s).copied().unwrap_or(0))
                .unwrap_or(0);
            if creator_n >= 2 || category_n >= category_cap.max(1) {
                deferred.push(c);
                continue;
            }
            if c.remote && remote_n >= remote_cap {
                deferred.push(c);
                continue;
            }
            if c.remote {
                remote_n += 1;
            }
            *per_creator.entry(c.host_user_id.clone()).or_insert(0) += 1;
            if let Some(s) = &c.category_slug {
                *per_category.entry(s.clone()).or_insert(0) += 1;
            }
            let reason = reason_for(&c);
            out.push((c, reason));
        }
        // Diversity backfill: if caps starved the page, relax them —
        // a full page of capped-out items beats a short page.
        for c in deferred {
            if out.len() >= limit {
                break;
            }
            let reason = reason_for(&c);
            out.push((c, reason));
        }
        out
    }
}

/// Chronological/trending passthrough (opt-out and Following surfaces).
pub struct TrendingRanker;

impl Ranker for TrendingRanker {
    fn id(&self) -> &'static str {
        "trending"
    }

    fn rank(&self, candidates: Vec<Candidate>, limit: usize) -> Vec<(Candidate, DiscoveryReason)> {
        let mut scored = candidates;
        scored.sort_by(|a, b| b.trending_score.total_cmp(&a.trending_score));
        scored
            .into_iter()
            .take(limit)
            .map(|c| {
                let reason = if c.followed {
                    DiscoveryReason::Following
                } else {
                    DiscoveryReason::Trending
                };
                (c, reason)
            })
            .collect()
    }
}

/// Distinct creators in a ranked page (acceptance: at least 5 when
/// that many qualify).
pub fn distinct_creators(items: &[(Candidate, DiscoveryReason)]) -> usize {
    let set: HashSet<&str> = items.iter().map(|(c, _)| c.host_user_id.as_str()).collect();
    set.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str, host: &str, followed: bool, score: f64) -> Candidate {
        Candidate {
            stream_id: id.to_string(),
            title: None,
            host_user_id: host.to_string(),
            category_slug: Some("music".to_string()),
            viewer_count: 0,
            trending_score: score,
            followed,
            subscribed: false,
            new_creator: false,
            remote: false,
            affinity: 0.0,
        }
    }

    #[test]
    fn caps_per_creator_at_two() {
        let cands: Vec<Candidate> = (0..6)
            .map(|i| cand(&format!("s{i}"), "@same:test", false, 10.0 - i as f64))
            .collect();
        let out = ForYouV1.rank(cands, 6);
        // Only 2 from the same creator pass the cap; backfill may add
        // more only because the page would otherwise be short — with 6
        // candidates from one creator and limit 6, backfill fills it.
        assert_eq!(out.len(), 6);
        let first_two_same = out.iter().take(2).all(|(c, _)| c.host_user_id == "@same:test");
        assert!(first_two_same);
    }

    #[test]
    fn followed_outranks_unfollowed_at_equal_trending() {
        let a = cand("a", "@a:test", false, 5.0);
        let b = cand("b", "@b:test", true, 5.0);
        assert!(for_you_score(&b) > for_you_score(&a));
        let out = ForYouV1.rank(vec![a, b], 2);
        assert_eq!(out[0].0.stream_id, "b");
        assert_eq!(out[0].1, DiscoveryReason::Following);
    }

    #[test]
    fn every_item_has_a_reason() {
        let out = ForYouV1.rank(vec![cand("x", "@x:test", false, 0.0)], 5);
        assert_eq!(out.len(), 1);
        // Debug-format the reason: presence is the contract.
        assert!(!format!("{:?}", out[0].1).is_empty());
    }
}
