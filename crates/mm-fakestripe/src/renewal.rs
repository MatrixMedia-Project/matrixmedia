//! Pure renewal rules for fake subscriptions. No I/O; `now` is a parameter.
//! The sweeper applies the result (a cancel goes through
//! `subscriptions::cancel_stored`, the single cancel block).

use crate::store::{FakeStatus, FakeSubscription, PERIOD_SECS};
use crate::{AppState, build_event, send_signed_webhook, short_id, subscriptions, unix_now};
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

/// One sweep. A change is committed only after mm-core answered the webhook
/// with 2xx; otherwise the row is untouched and the next tick tries again.
/// The store lock is never held across a send.
async fn renew_due_once(state: &AppState, now: i64) {
    let due: Vec<String> = {
        let store = state.store.lock().unwrap();
        store
            .all()
            .filter(|s| renewal_due(s, now).is_some())
            .map(|s| s.id.clone())
            .collect()
    };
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
    let event = build_event(
        "customer.subscription.updated",
        subscriptions::subscription_json(&rolled),
    );
    if let Err(e) = send_signed_webhook(state, &event).await {
        warn!(id = %snapshot.id, error = %e, "renewal not delivered; will retry");
        return;
    }
    let committed = state.store.lock().unwrap().update(&snapshot.id, |sub| {
        // Any change since the snapshot (price, pending cancel, cancel, ...)
        // means the webhook carried a stale row: decline, the next tick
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
    let invoice = build_event(
        "invoice.paid",
        subscriptions::invoice_json(&sub, &format!("in_fake{}", short_id()), now),
    );
    if let Err(e) = send_signed_webhook(state, &invoice).await {
        error!(id = %sub.id, error = %e, "failed to send invoice.paid");
    }
}

async fn end_one(state: &AppState, snapshot: FakeSubscription, ended_at: i64) {
    let mut ended = snapshot.clone();
    ended.status = FakeStatus::Canceled;
    ended.cancel_at_period_end = false;
    ended.canceled_at = Some(ended_at);
    ended.ended_at = Some(ended_at);
    let event = build_event(
        "customer.subscription.deleted",
        subscriptions::subscription_json(&ended),
    );
    if let Err(e) = send_signed_webhook(state, &event).await {
        warn!(id = %snapshot.id, error = %e, "period-end cancel not delivered; will retry");
        return;
    }
    match subscriptions::cancel_stored(state, &snapshot.id, ended_at) {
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
