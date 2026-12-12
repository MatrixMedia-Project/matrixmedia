//! Pure renewal rules for fake subscriptions. No I/O; `now` is a parameter.
//! The sweeper applies the result (a cancel goes through
//! `subscriptions::cancel_stored`, the single cancel block).

use crate::store::{FakeStatus, FakeSubscription, PERIOD_SECS};

#[derive(Debug, PartialEq)]
pub enum Renewal {
    Renew {
        current_period_start: i64,
        current_period_end: i64,
    },
    Cancel {
        ended_at: i64,
    },
}

/// What the sweeper should do with `sub` at `now`, if anything.
///
/// A subscription with `renew == false` (an adopted row whose period already
/// lapsed) is never touched, and only `Active`/`PastDue` rows renew or cancel.
pub fn renewal_due(sub: &FakeSubscription, now: i64) -> Option<Renewal> {
    if !sub.renew || !matches!(sub.status, FakeStatus::Active | FakeStatus::PastDue) {
        return None;
    }
    if sub.current_period_end > now {
        return None;
    }
    if sub.cancel_at_period_end {
        return Some(Renewal::Cancel {
            ended_at: sub.current_period_end,
        });
    }
    let mut start = sub.current_period_end;
    let mut end = start + PERIOD_SECS;
    while end <= now {
        start = end;
        end += PERIOD_SECS;
    }
    Some(Renewal::Renew {
        current_period_start: start,
        current_period_end: end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use FakeStatus::*;

    fn s(status: FakeStatus, end: i64, cancel_at_period_end: bool) -> FakeSubscription {
        FakeSubscription {
            id: "sub_fakeT".into(),
            customer: "cus_fakeT".into(),
            status,
            price_id: "price_t".into(),
            item_id: "si_fakeT".into(),
            created: end - PERIOD_SECS,
            current_period_start: end - PERIOD_SECS,
            current_period_end: end,
            cancel_at_period_end,
            canceled_at: None,
            ended_at: None,
            metadata: Default::default(),
            renew: true,
        }
    }

    #[test]
    fn renewal_rules() {
        assert_eq!(renewal_due(&s(Active, 1_000_000, false), 999_999), None);
        assert_eq!(
            renewal_due(&s(Active, 1_000_000, false), 1_000_000),
            Some(Renewal::Renew {
                current_period_start: 1_000_000,
                current_period_end: 3_592_000
            })
        );
        assert_eq!(
            renewal_due(&s(Active, 1_000_000, false), 8_776_005),
            Some(Renewal::Renew {
                current_period_start: 8_776_000,
                current_period_end: 11_368_000
            })
        );
        assert_eq!(
            renewal_due(&s(PastDue, 1_000_000, false), 2_000_000),
            Some(Renewal::Renew {
                current_period_start: 1_000_000,
                current_period_end: 3_592_000
            })
        );
        assert_eq!(
            renewal_due(&s(Active, 1_000_000, true), 2_000_000),
            Some(Renewal::Cancel {
                ended_at: 1_000_000
            })
        );
        assert_eq!(
            renewal_due(&s(Incomplete, 1_000_000, false), 2_000_000),
            None
        );
        assert_eq!(renewal_due(&s(Canceled, 1_000_000, false), 2_000_000), None);
        let adopted = FakeSubscription {
            renew: false,
            ..s(Active, 1_000_000, false)
        };
        assert_eq!(renewal_due(&adopted, 2_000_000), None);
        let adopted_pending = FakeSubscription {
            renew: false,
            ..s(Active, 1_000_000, true)
        };
        assert_eq!(renewal_due(&adopted_pending, 2_000_000), None);
    }

    #[test]
    fn adopted_lapsed_subscription_is_never_renewed_but_a_live_one_is() {
        let now = 50_000_000;
        let adopted = FakeSubscription {
            renew: false,
            ..s(Active, 1_000_000, false)
        };
        assert_eq!(renewal_due(&adopted, now), None);
        let live = s(Active, 1_000_000, false);
        match renewal_due(&live, now) {
            Some(Renewal::Renew {
                current_period_start,
                current_period_end,
            }) => {
                assert!(current_period_end > now);
                assert_eq!(current_period_end - current_period_start, PERIOD_SECS);
                assert!(current_period_start <= now);
            }
            other => panic!("expected Renew, got {other:?}"),
        }
    }

    #[test]
    fn canceled_seed_with_future_end_is_not_renewed() {
        // A canceled row defaults renew=true; the status check must stop it.
        assert_eq!(renewal_due(&s(Canceled, 1_000_000, false), 9_000_000), None);
    }
}
