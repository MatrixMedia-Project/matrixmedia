//! Per-key rate-limit using `governor 0.8`.
//! Quota: N attempts per hour, sliding window, in-memory only.
//! No persistence — restart resets all counters (acceptable for the small
//! signup volume at pilot scale; revisit if abuse pattern appears).

use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter, clock::Clock, clock::DefaultClock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{num::NonZeroU32, sync::Arc};

/// How often (in calls) to sweep keys that have fully replenished.
///
/// A keyed governor allocates one entry per distinct key and NEVER evicts on its own, so
/// the map grew without bound — and the key here is a client IP taken from
/// `X-Forwarded-For`, i.e. entirely attacker-controlled. A spray from spoofed addresses
/// grew the map until the process died, which is a denial of service against the very
/// thing meant to prevent one.
///
/// `retain_recent()` drops keys whose quota has FULLY replenished — such a key is
/// indistinguishable from one never seen, so evicting it changes no behaviour. For a
/// per-hour quota a bucket refills completely one hour after its last use, so the map
/// goes from "every IP ever seen" to "IPs seen in the last hour": bounded by real
/// traffic instead of by uptime.
///
/// Sweeping every 1024 calls keeps the amortised cost negligible.
const RETAIN_EVERY: u64 = 1024;

/// Edits one stream's info accepts per minute (`PATCH /streams/{id}`), as a burst.
pub const STREAM_EDITS_PER_MINUTE: u32 = 10;

/// Ads one person may ask for per minute, over all streams
/// (`GET /streams/{id}/ad-decision`). An app asks once per join.
/// The same number may come with recordings (`GET /recordings/{id}`).
pub const AD_REQUESTS_PER_MINUTE: u32 = 6;

/// The window a quota of `n` calls is spread over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    Hour,
    Minute,
}

#[derive(Clone)]
pub struct SignupRateLimiter {
    inner: Arc<DefaultKeyedRateLimiter<String>>,
    calls: Arc<AtomicU64>,
}

impl SignupRateLimiter {
    pub fn new(per_ip_per_hour: u32) -> Self {
        Self::with_period(Period::Hour, per_ip_per_hour)
    }

    /// Same limiter, but a fixed `n` calls per minute: a burst of `n`, then one more
    /// call every `60 / n` seconds as the quota refills.
    pub fn per_minute(n: u32) -> Self {
        Self::with_period(Period::Minute, n)
    }

    fn with_period(period: Period, n: u32) -> Self {
        let q = NonZeroU32::new(n.max(1)).expect("max(1) ensures non-zero");
        let quota = match period {
            Period::Hour => Quota::per_hour(q),
            Period::Minute => Quota::per_minute(q),
        };
        Self {
            inner: Arc::new(RateLimiter::keyed(quota)),
            calls: Arc::new(AtomicU64::new(0)),
        }
    }

    /// `Ok(())` if allowed; `Err(retry_after_ms)` if rate-limited.
    pub fn allow(&self, ip: &str) -> Result<(), u64> {
        // Amortised eviction: no background task to own, and the sweep runs on whichever
        // request happens to land on the boundary.
        if self.calls.fetch_add(1, Ordering::Relaxed).is_multiple_of(RETAIN_EVERY) {
            self.inner.retain_recent();
        }

        match self.inner.check_key(&ip.to_string()) {
            Ok(()) => Ok(()),
            Err(notuntil) => {
                let wait = notuntil.wait_time_from(DefaultClock::default().now());
                Err(wait.as_millis() as u64)
            }
        }
    }

    /// Build from an explicit quota. Test-only: the production quota is per-hour, whose
    /// buckets take an hour to refill — far too long to observe eviction in a unit test.
    /// A short-period quota exercises the identical `allow()` / `retain_recent()` path.
    #[cfg(test)]
    fn with_quota(q: Quota) -> Self {
        Self {
            inner: Arc::new(RateLimiter::keyed(q)),
            calls: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of keys currently held. Test-only visibility into the map's growth.
    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        self.inner.len()
    }

    /// Force a sweep of fully-replenished keys.
    #[cfg(test)]
    fn sweep(&self) {
        self.inner.retain_recent();
    }
}

/// A [`SignupRateLimiter`] whose quota (per hour, or per minute for
/// [`LiveQuotaLimiter::per_minute`]) follows the live config. A quota change
/// swaps in a fresh limiter (existing counters reset) — acceptable: the quota only
/// changes when an operator saves a new value.
pub struct LiveQuotaLimiter {
    period: Period,
    current: arc_swap::ArcSwap<(u32, SignupRateLimiter)>,
}

impl LiveQuotaLimiter {
    pub fn new(per_hour: u32) -> Self {
        Self::with_period(Period::Hour, per_hour)
    }

    /// Same limiter, but `n` calls per minute instead of per hour.
    pub fn per_minute(per_minute: u32) -> Self {
        Self::with_period(Period::Minute, per_minute)
    }

    fn with_period(period: Period, n: u32) -> Self {
        Self {
            period,
            current: arc_swap::ArcSwap::from_pointee((n, SignupRateLimiter::with_period(period, n))),
        }
    }

    /// `Ok(())` if allowed under `n` calls per the limiter's period (hour for `new`,
    /// minute for `per_minute`); `Err(retry_after_ms)` if limited.
    ///
    /// The swap to a fresh limiter on a quota change goes through `rcu`
    /// (compare-and-swap, retried on contention) rather than a plain
    /// load-then-store: two concurrent calls that both observe a stale quota could
    /// otherwise each build their own fresh limiter and race to `store` it, and
    /// whichever wins silently discards the other's counter — in the worst case
    /// clobbering a fresh limiter built for a NEWER quota with one built for a
    /// STALE one. `rcu` recomputes against the latest value on every retry, so the
    /// value it leaves in place is always consistent with a quota it actually saw,
    /// never a lost update.
    pub fn allow(&self, key: &str, n: u32) -> Result<(), u64> {
        self.current.rcu(|cur| {
            if cur.0 == n {
                cur.clone()
            } else {
                Arc::new((n, SignupRateLimiter::with_period(self.period, n)))
            }
        });
        self.current.load().1.allow(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_within_quota() {
        let rl = SignupRateLimiter::new(3);
        for _ in 0..3 {
            assert!(rl.allow("1.2.3.4").is_ok(), "should allow within quota");
        }
    }

    #[test]
    fn blocks_when_quota_exceeded() {
        let rl = SignupRateLimiter::new(2);
        assert!(rl.allow("9.9.9.9").is_ok());
        assert!(rl.allow("9.9.9.9").is_ok());
        let r = rl.allow("9.9.9.9");
        assert!(r.is_err(), "third call should be blocked");
        let ms = r.unwrap_err();
        assert!(ms > 0 && ms <= 3_600_000, "retry_after_ms should be in (0, 1h]");
    }

    #[test]
    fn different_ips_independent() {
        let rl = SignupRateLimiter::new(1);
        assert!(rl.allow("1.1.1.1").is_ok());
        assert!(rl.allow("2.2.2.2").is_ok(), "different IPs should be independent");
    }

    #[test]
    fn fixed_per_minute_quota_is_a_burst_per_key() {
        let rl = SignupRateLimiter::per_minute(STREAM_EDITS_PER_MINUTE);
        for _ in 0..STREAM_EDITS_PER_MINUTE {
            assert!(rl.allow("stream-a").is_ok(), "within the burst");
        }
        let ms = rl
            .allow("stream-a")
            .expect_err("one past the burst is blocked");
        assert!(
            ms > 0 && ms <= 60_000,
            "retry_after_ms {ms} must be in (0, 60s]"
        );
        assert!(
            rl.allow("stream-b").is_ok(),
            "another key has its own bucket"
        );
    }

    #[test]
    fn live_quota_follows_the_configured_value() {
        let l = LiveQuotaLimiter::new(1);
        assert!(l.allow("1.2.3.4", 1).is_ok());
        assert!(l.allow("1.2.3.4", 1).is_err(), "quota of 1 exhausted");
        // The operator raises the quota: a fresh limiter, so the same key proceeds.
        for _ in 0..3 {
            assert!(l.allow("1.2.3.4", 3).is_ok());
        }
        assert!(l.allow("1.2.3.4", 3).is_err());
    }

    #[test]
    fn per_minute_quota_allows_n_then_blocks() {
        let l = LiveQuotaLimiter::per_minute(3);
        for _ in 0..3 {
            assert!(l.allow("A", 3).is_ok(), "within the per-minute quota");
        }
        let ms = l.allow("A", 3).expect_err("4th call in the minute is blocked");
        assert!(ms > 0 && ms <= 60_000, "retry_after_ms {ms} must be in (0, 60s]");
    }

    #[test]
    fn per_minute_keys_are_independent() {
        let l = LiveQuotaLimiter::per_minute(1);
        assert!(l.allow("A", 1).is_ok());
        assert!(l.allow("A", 1).is_err());
        assert!(l.allow("B", 1).is_ok(), "another key has its own bucket");
    }

    #[test]
    fn per_minute_change_keeps_the_period() {
        let l = LiveQuotaLimiter::per_minute(1);
        assert!(l.allow("A", 1).is_ok());
        // Raising the quota rebuilds the limiter but must stay per-minute.
        assert!(l.allow("A", 2).is_ok());
        assert!(l.allow("A", 2).is_ok());
        let ms = l.allow("A", 2).expect_err("quota of 2 exhausted");
        assert!(ms <= 60_000, "still a per-minute window, got {ms} ms");
    }

    #[test]
    fn live_quota_lowering_applies() {
        let l = LiveQuotaLimiter::new(3);
        for _ in 0..3 {
            assert!(l.allow("A", 3).is_ok());
        }
        assert!(l.allow("A", 3).is_err(), "quota of 3 exhausted for A");

        // The operator lowers the quota: a fresh key must see the new, lower quota
        // rather than whatever the load-then-store race happened to leave in place.
        assert!(l.allow("B", 1).is_ok());
        assert!(l.allow("B", 1).is_err(), "quota of 1 exhausted for B");
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::*;

    /// The regression: a keyed governor never evicts, and the key is a client IP read
    /// from `X-Forwarded-For` — attacker-controlled. Without a sweep, spraying distinct
    /// addresses grows the map until the process dies.
    #[test]
    fn replenished_keys_are_evicted() {
        // A 50ms-period quota behaves exactly like the production per-hour one, just on a
        // timescale a test can wait out.
        let q = Quota::with_period(std::time::Duration::from_millis(50))
            .expect("50ms is a valid period");
        let rl = SignupRateLimiter::with_quota(q);

        for i in 0..500 {
            let _ = rl.allow(&format!("10.0.0.{i}"));
        }
        assert!(
            rl.tracked_keys() > 0,
            "keys must be tracked while they hold state"
        );

        // Let every bucket refill, then sweep.
        std::thread::sleep(std::time::Duration::from_millis(250));
        rl.sweep();

        assert_eq!(
            rl.tracked_keys(),
            0,
            "fully-replenished keys must be evicted; otherwise the map grows without bound"
        );
    }

    /// The sweep must actually be reachable from `allow()` — a `retain_recent` that no
    /// call site ever triggers leaves the map just as unbounded as before.
    #[test]
    fn allow_triggers_a_sweep_on_the_boundary() {
        let q = Quota::with_period(std::time::Duration::from_millis(20))
            .expect("20ms is a valid period");
        let rl = SignupRateLimiter::with_quota(q);

        // `fetch_add` returns the PREVIOUS count, so the sweep fires on calls
        // 1, 1025, 2049, ... — i.e. after exactly RETAIN_EVERY calls have been made.
        for i in 0..(RETAIN_EVERY as usize) {
            let _ = rl.allow(&format!("10.1.{}.{}", i / 256, i % 256));
        }
        let before = rl.tracked_keys();
        assert!(before > 0, "keys accumulated");

        // Everything above has long since replenished; the next call lands on the
        // boundary and must sweep them.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let _ = rl.allow("10.9.9.9");

        assert_eq!(
            rl.tracked_keys(),
            1,
            "allow() must trigger the sweep: {before} stale keys should be gone, leaving \
             only the key from the sweeping call itself"
        );
    }

    /// Eviction must not hand out free quota: a key still inside its window keeps its
    /// state through a sweep.
    #[test]
    fn sweeping_does_not_reset_an_active_limit() {
        let rl = SignupRateLimiter::new(2);
        assert!(rl.allow("7.7.7.7").is_ok());
        assert!(rl.allow("7.7.7.7").is_ok());
        assert!(rl.allow("7.7.7.7").is_err(), "quota exhausted");

        rl.sweep();

        assert!(
            rl.allow("7.7.7.7").is_err(),
            "a sweep must never reset a limit that is still in force"
        );
    }
}
