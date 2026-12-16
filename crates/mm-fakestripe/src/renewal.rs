//! Renewal for fake subscriptions: the pure rules (`now` is a parameter, no
//! I/O) and the sweeper task that applies them, which does I/O (store writes,
//! signed webhooks). A cancel goes through `subscriptions::cancel_at`, the
//! single cancel change.

use crate::store::{FakeStatus, FakeSubscription, PERIOD_SECS, RedeliveryState};
use crate::{AppState, build_event_in, send_signed_webhook, short_id, subscriptions, unix_now};
use std::{sync::Arc, time::Duration};
use tracing::{error, info, warn};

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

#[derive(Debug, PartialEq)]
pub enum Redelivery {
    At(i64),
    GiveUp,
}

/// When to re-send after a failed send, or `GiveUp`. `attempts` counts the
/// failed sends so far (including the one that just failed), `first_failed_at`
/// is when the first one failed.
pub fn next_redelivery(first_failed_at: i64, attempts: u32, now: i64) -> Redelivery {
    if now - first_failed_at >= GIVE_UP_AFTER_SECS {
        return Redelivery::GiveUp;
    }
    let exp = attempts.saturating_sub(1).min(16);
    let wait = (FIRST_RETRY_SECS << exp).min(MAX_RETRY_SECS);
    Redelivery::At(now + wait)
}

const FIRST_RETRY_SECS: i64 = 60;
const MAX_RETRY_SECS: i64 = 3600;
const GIVE_UP_AFTER_SECS: i64 = 3 * 86_400;

/// Sweep for due subscriptions every `every`, for the life of the process.
pub fn spawn_renewal_loop(state: Arc<AppState>, every: Duration) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            renew_due_once(&state, unix_now()).await;
        }
    });
}

/// One sweep: first re-send the webhooks of renewals that were saved but not
/// delivered, then renew what is due. A renewal is saved before its webhooks go
/// out, because mm-core reads the subscription back from this fake when it
/// gets them. The store lock is never held across a send.
async fn renew_due_once(state: &AppState, now: i64) {
    let (pending, due): (Vec<String>, Vec<String>) = {
        let store = state.store.lock().unwrap();
        (
            store
                .all()
                .filter(|s| {
                    s.pending_renewal_events && s.redelivery.next_try_at.is_none_or(|at| at <= now)
                })
                .map(|s| s.id.clone())
                .collect(),
            store
                .all()
                .filter(|s| renewal_due(s, now).is_some())
                .map(|s| s.id.clone())
                .collect(),
        )
    };
    for id in pending {
        let _order = state.webhook_order.lock().await;
        let Some(sub) = state.store.lock().unwrap().get(&id).cloned() else {
            continue;
        };
        if sub.pending_renewal_events && sub.redelivery.next_try_at.is_none_or(|at| at <= now) {
            deliver_renewal_events(state, &sub, now).await;
        }
    }
    for id in due {
        // Serialise with delayed update events, then decide from the row as it
        // is now (it may have changed while waiting for the lock).
        let _order = state.webhook_order.lock().await;
        let Some(snapshot) = state.store.lock().unwrap().get(&id).cloned() else {
            continue;
        };
        match renewal_due(&snapshot, now) {
            Some(Renewal::Renew {
                current_period_start,
                current_period_end,
            }) => {
                renew_one(
                    state,
                    snapshot,
                    current_period_start,
                    current_period_end,
                    now,
                )
                .await
            }
            Some(Renewal::Cancel { ended_at }) => end_one(state, snapshot, ended_at).await,
            None => {}
        }
    }
}

/// Save the rolled period, then send its webhooks. The row is stored flagged
/// `pending_renewal_events` and the flag is cleared only once both events were
/// delivered, so a failed send (or a crash) is re-sent by the next sweep.
async fn renew_one(
    state: &AppState,
    snapshot: FakeSubscription,
    new_start: i64,
    new_end: i64,
    now: i64,
) {
    let mut rolled = snapshot.clone();
    rolled.status = FakeStatus::Active;
    rolled.current_period_start = new_start;
    rolled.current_period_end = new_end;
    rolled.pending_renewal_events = true;
    rolled.redelivery = RedeliveryState::default();
    let committed = state.store.lock().unwrap().update(&snapshot.id, |sub| {
        // Any change since the snapshot (price, pending cancel, cancel, ...)
        // means the sweep decided from a stale row: decline, the next tick
        // renews from the fresh one.
        if *sub != snapshot {
            return None;
        }
        *sub = rolled.clone();
        Some(sub.clone())
    });
    let sub = match committed {
        Ok(Some(Some(sub))) => sub,
        Ok(_) => return,
        Err(e) => {
            error!(id = %snapshot.id, error = %e, "renewal not saved; will retry");
            return;
        }
    };
    info!(id = %sub.id, new_end, "subscription renewed");
    deliver_renewal_events(state, &sub, now).await;
}

/// Send `customer.subscription.updated` then `invoice.paid` for `sub` as it is
/// stored, and clear its `pending_renewal_events` flag if both were delivered.
/// A failed send leaves the flag set (the next sweep tries again). Callers hold
/// `webhook_order`. A cancelled row has already announced its end: only the
/// flag is cleared.
async fn deliver_renewal_events(state: &AppState, sub: &FakeSubscription, now: i64) {
    if sub.status != FakeStatus::Canceled {
        let updated = build_event_in(
            sub.account.as_deref(),
            "customer.subscription.updated",
            subscriptions::subscription_json(sub),
        );
        let invoice = build_event_in(
            sub.account.as_deref(),
            "invoice.paid",
            subscriptions::invoice_json(sub, &format!("in_fake{}", short_id()), now),
        );
        for event in [updated, invoice] {
            if let Err(e) = send_signed_webhook(state, &event).await {
                warn!(id = %sub.id, event_type = %event["type"], error = %e,
                    "renewal event not delivered; will re-send");
                record_failed_send(state, &sub.id, now);
                return;
            }
        }
    }
    if let Err(e) = state.store.lock().unwrap().update(&sub.id, |s| {
        s.pending_renewal_events = false;
        s.redelivery = RedeliveryState::default();
    }) {
        error!(id = %sub.id, error = %e, "renewal flag not cleared; will re-send");
    }
}

/// Record a failed send: remember the first failure, count it, and schedule
/// the next try, or give up (clear the flag) once the schedule says so.
fn record_failed_send(state: &AppState, id: &str, now: i64) {
    let result = state.store.lock().unwrap().update(id, |s| {
        let first = *s.redelivery.first_failed_at.get_or_insert(now);
        s.redelivery.attempts = s.redelivery.attempts.saturating_add(1);
        match next_redelivery(first, s.redelivery.attempts, now) {
            Redelivery::At(at) => {
                // Test knob: retry on every sweep instead of backing off.
                let at =
                    if std::env::var("MM_FAKESTRIPE_REDELIVERY_BACKOFF").as_deref() == Ok("off") {
                        now
                    } else {
                        at
                    };
                s.redelivery.next_try_at = Some(at);
                false
            }
            Redelivery::GiveUp => {
                s.pending_renewal_events = false;
                s.redelivery = RedeliveryState::default();
                true
            }
        }
    });
    match result {
        Ok(Some(true)) => {
            error!(id = %id, "renewal events not delivered for 3 days; giving up")
        }
        Ok(_) => {}
        Err(e) => error!(id = %id, error = %e, "redelivery state not saved"),
    }
}

async fn end_one(state: &AppState, snapshot: FakeSubscription, ended_at: i64) {
    let mut ended = snapshot.clone();
    subscriptions::cancel_at(&mut ended, ended_at);
    let event = build_event_in(
        snapshot.account.as_deref(),
        "customer.subscription.deleted",
        subscriptions::subscription_json(&ended),
    );
    if let Err(e) = send_signed_webhook(state, &event).await {
        warn!(id = %snapshot.id, error = %e, "period-end cancel not delivered; will retry");
        return;
    }
    match subscriptions::cancel_stored(state, &snapshot.id, snapshot.account.as_deref(), ended_at) {
        Ok(Some(_)) => info!(id = %snapshot.id, "subscription ended at period end"),
        Ok(None) => {}
        Err(e) => error!(id = %snapshot.id, error = %e, "period-end cancel not saved; will retry"),
    }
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
            pending_renewal_events: false,
            redelivery: Default::default(),
            account: None,
        }
    }

    #[test]
    fn backoff_doubles_from_a_minute() {
        let now = 1_000_000;
        assert_eq!(next_redelivery(now, 1, now), Redelivery::At(now + 60));
        assert_eq!(next_redelivery(now, 2, now), Redelivery::At(now + 120));
        assert_eq!(next_redelivery(now, 3, now), Redelivery::At(now + 240));
    }

    #[test]
    fn backoff_caps_at_an_hour() {
        let now = 1_000_000;
        assert_eq!(next_redelivery(now, 10, now), Redelivery::At(now + 3600));
        assert_eq!(next_redelivery(now, 500, now), Redelivery::At(now + 3600));
    }

    #[test]
    fn gives_up_after_three_days() {
        let first = 1_000_000;
        let three_days = 3 * 86_400;
        assert_eq!(
            next_redelivery(first, 10, first + three_days - 1),
            Redelivery::At(first + three_days - 1 + 3600)
        );
        assert_eq!(
            next_redelivery(first, 10, first + three_days),
            Redelivery::GiveUp
        );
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
