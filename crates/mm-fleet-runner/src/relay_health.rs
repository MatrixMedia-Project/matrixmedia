//! When a rented relay that used to answer counts as lost.
//!
//! A relay bills whether it answers or not, and while it counts as working nothing replaces
//! it. But destroying one that only this side cannot reach would take a good relay from its
//! viewers. So a relay is lost only after an unbroken run of silence in which, every time, the
//! provider's own API did answer: that is what shows the network on this side works. When the
//! provider does not answer either, nothing can be told apart and the run starts again.
//!
//! The runs live in memory. A restarted runner starts them again, which can only make it act
//! later.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};

/// How long a relay must have been silent. The same as the time after which mm-core stops
/// offering a silent relay to viewers, so by then nobody is sent to it any more.
pub const SILENCE_LIMIT: Duration = Duration::minutes(5);
/// How many times in a row it must have been asked by then. A tick that was held up can put
/// minutes between two questions, and two are no run.
pub const MIN_ASKS: u32 = 10;

/// What one look at a relay showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    /// It answered; what it said does not matter here.
    Answered,
    /// It was silent, and its provider answered.
    Silent,
    /// Neither answered: the fault may be on this side.
    CannotTell,
}

#[derive(Debug, Clone, Copy)]
struct Run {
    since: DateTime<Utc>,
    asks: u32,
}

/// The runs of silence of every relay looked at.
#[derive(Debug, Default)]
pub struct SilentRelays(Mutex<HashMap<String, Run>>);

impl SilentRelays {
    /// Takes one look into account. `Some` with the length of the silence when the relay is
    /// lost; it stays lost until it is looked at with another result, so a teardown that could
    /// not be ordered is ordered next time.
    pub fn note(&self, node_id: &str, look: Look, now: DateTime<Utc>) -> Option<Duration> {
        let mut runs = self.0.lock().expect("silent relays");
        if look != Look::Silent {
            runs.remove(node_id);
            return None;
        }
        let run = runs.entry(node_id.to_string()).or_insert(Run {
            since: now,
            asks: 0,
        });
        run.asks += 1;
        let silent = now - run.since;
        (silent >= SILENCE_LIMIT && run.asks >= MIN_ASKS).then_some(silent)
    }

    /// Forgets every relay not in `looked_at` (destroyed, released), and returns how many are
    /// silent now.
    pub fn keep_only(&self, looked_at: &HashSet<&str>) -> usize {
        let mut runs = self.0.lock().expect("silent relays");
        runs.retain(|id, _| looked_at.contains(id.as_str()));
        runs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }

    /// Looks every `step` seconds from 0 to `until`; the second at which it is first lost.
    fn lost_at(step: i64, until: i64, look: impl Fn(i64) -> Look) -> Option<i64> {
        let relays = SilentRelays::default();
        (0..=until / step)
            .map(|i| i * step)
            .find(|t| relays.note("r", look(*t), at(*t)).is_some())
    }

    #[test]
    fn an_unbroken_silence_is_lost_after_five_minutes() {
        assert_eq!(lost_at(10, 900, |_| Look::Silent), Some(300));
    }

    #[test]
    fn a_shorter_one_is_not() {
        let blip = |t| {
            if t < 290 {
                Look::Silent
            } else {
                Look::Answered
            }
        };
        assert_eq!(lost_at(10, 3600, blip), None);
    }

    #[test]
    fn one_answer_starts_the_run_again() {
        let once = |t| {
            if t == 200 {
                Look::Answered
            } else {
                Look::Silent
            }
        };
        assert_eq!(lost_at(10, 900, once), Some(510));
    }

    #[test]
    fn a_time_when_the_provider_was_silent_too_does_not_count() {
        // Our own network is down for an hour, and the relay really is dead.
        let down = |t| {
            if t < 3600 {
                Look::CannotTell
            } else {
                Look::Silent
            }
        };
        assert_eq!(lost_at(10, 7200, down), Some(3900));
        // Down for an hour, and the relay was fine all along.
        let back = |t| {
            if t < 3600 {
                Look::CannotTell
            } else {
                Look::Answered
            }
        };
        assert_eq!(lost_at(10, 7200, back), None);
    }

    #[test]
    fn a_few_questions_far_apart_are_no_run() {
        assert_eq!(lost_at(120, 3600, |_| Look::Silent), Some(9 * 120));
    }

    #[test]
    fn a_relay_that_is_no_longer_looked_at_is_forgotten() {
        let relays = SilentRelays::default();
        relays.note("a", Look::Silent, at(0));
        relays.note("b", Look::Silent, at(0));
        assert_eq!(relays.keep_only(&HashSet::from(["b", "c"])), 1);
        assert_eq!(relays.keep_only(&HashSet::new()), 0);
    }
}
