//! Shared pieces for pricing what an account owes (media path module 2).
//!
//! This file used to hold the demotion ladder's per-broadcast quote. The ladder now
//! judges an account by its position from [`crate::credit_source`], and what is left
//! here is what that quote and the planner's quote ([`crate::wallet_billing`]) both
//! use: the egress measurement window, the query for usage metered and not yet
//! charged, and its pricing.

use crate::rating::charge_minor;
use crate::wallet_billing::RateCard;

/// How far back egress is measured to estimate its rate.
///
/// Ten minutes: long enough that one quiet poll does not read as a stopped broadcast,
/// short enough that an audience that has just doubled shows up within a few ladder
/// ticks (§17.4 invariant 2 — the burn rate must be recomputed continuously, because
/// audience growth changes it mid-broadcast).
pub const EGRESS_RATE_WINDOW_SECS: i64 = 600;

/// The balance the planner judges against: spendable, minus usage already metered
/// and not yet charged.
pub fn available_after_owed(spendable_minor: i64, owed_minor: i64) -> i64 {
    spendable_minor.saturating_sub(owed_minor.max(0))
}

/// Usage metered and not yet charged, per unit, for one payer. Shared by the
/// account quote and the planner's quote, which both subtract it from the balance.
pub(crate) const UNRATED_USAGE_SQL: &str = "SELECT unit, SUM(quantity_milli)::BIGINT
   FROM mm_usage_events
  WHERE user_id = $1 AND rated_at IS NULL AND payer = 'wallet'
  GROUP BY unit";

/// What `unrated` (rows of [`UNRATED_USAGE_SQL`]) is owed at `card`'s prices, per
/// unit and rounded the way [`charge_minor`] rounds a real charge. A unit the card
/// does not know prices at zero.
pub fn owed_minor(card: &RateCard, unrated: &[(String, i64)]) -> i64 {
    let mut owed = 0i64;
    for (unit, milli) in unrated {
        let price = match unit.as_str() {
            "egress_gb" => card.egress_gb_minor,
            "gpu_minute" => card.gpu_minute_minor,
            "node_minute" => card.node_minute_minor,
            "relay_hour" => card.relay_hour_minor,
            _ => 0,
        };
        owed = owed.saturating_add(charge_minor(*milli, price));
    }
    owed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(node: i64, gpu: i64, egress: i64) -> RateCard {
        RateCard {
            version: 1,
            node_minute_minor: node,
            gpu_minute_minor: gpu,
            egress_gb_minor: egress,
            relay_hour_minor: 0,
        }
    }

    /// Usage metered and not yet charged is owed from the same balance. Ignoring it
    /// forecasts "healthy" on a balance that rating is about to reduce.
    #[test]
    fn unrated_usage_reduces_the_balance_judged() {
        assert_eq!(available_after_owed(1_000, 300), 700);
        assert_eq!(available_after_owed(100, 300), -200, "and can take it below zero");
        assert_eq!(available_after_owed(100, -5), 100, "a negative owed figure is ignored");
    }

    /// Relay-hours the meter wrote and rating has not charged yet are owed at the
    /// card's price, not at zero: a quarter relay-hour at 1200 is 300, beside 2 GB of
    /// egress at 100.
    #[test]
    fn unpaid_relay_hours_are_owed_at_the_card_price() {
        let card = RateCard { relay_hour_minor: 1200, ..card(0, 0, 100) };
        let owed = owed_minor(&card, &[("relay_hour".into(), 250), ("egress_gb".into(), 2000)]);
        assert_eq!(owed, 300 + 200);
    }
}
