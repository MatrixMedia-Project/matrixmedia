//! An account's position and burn rate, read from the database (media path module 2).
//!
//! The credit rules (`mm_core::fleet::credit`) decide who is served and who is warned
//! from one number per account, the **position**:
//!
//! ```text
//! position = ledger balance
//!          - usage metered and not yet charged          (owed)
//!          - the account's share of open relay periods  (accruing)
//! ```
//!
//! **Why "accruing" exists.** The relay-hour meter ([`crate::lease_meter`]) writes a
//! `relay_hour` usage row only when a relay's billing period closes, an hour on some
//! providers. Until then that cost is in neither the ledger nor the usage table, so a
//! position without it would read an account as healthier than it is for up to an
//! hour. This module estimates it as if every open period closed now: the period
//! starts where the meter would start its next window (the later of the node's
//! billing start and its meter clock, as [`crate::lease_meter::relay_windows`] does),
//! and the account's share is its streams' viewer-samples since then over everyone's,
//! the ratio the meter's apportionment uses.
//!
//! **Burn** is what the account spends per hour at the current rate: its share of the
//! relays it is on (from the last [`EGRESS_RATE_WINDOW_SECS`] of samples), the egress
//! measured on its live streams over the same window, and an hour of every transcoder
//! the wallet pays for.
//!
//! **Which way the estimate errs.** An open period counts elapsed time times the
//! share so far. On a provider with an hourly billing clock the meter later charges
//! the whole period times the final share, so until a period closes the position can
//! read too high by up to one relay-hour share per relay. A gone relay's final window
//! is not counted until the meter sweeps it. Both lean toward the position reading
//! high.
//!
//! **Which usage is owed.** Usage metered while billing is off is never charged: when
//! billing is switched on, the meter (`PgMeteringDb::sync_charging`) records the switch
//! in `mm_billing_state` and writes that usage off. Billing is a start-up setting, so
//! the switch is a restart, and this quote can run before the meter's first tick has
//! recorded it. So owed counts only usage that will really be charged: with
//! `charging_since` set, every unrated wallet row; with it NULL (billing off, or on and
//! not yet recorded), only the rows from before the last switch-off (`occurred_at <=
//! stopped_at`), and none when billing was never switched off. The same cut as the
//! write-off's, so nothing is both owed and written off.
//!
//! This module only computes numbers. What they mean (served, warned, refused) is the
//! credit rules' business. A unit in use with no price is an error, never a zero: a
//! zero would read as "costs nothing" and keep an account healthy on money it does not
//! have.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use mm_core::fleet::credit::Account;
use mm_db::wallet_db::PgWalletDb;
use sqlx::PgPool;

use crate::ladder_billing::{owed_minor, EGRESS_RATE_WINDOW_SECS, UNRATED_USAGE_SQL};
use crate::rating::charge_minor;
use crate::wallet_billing::{read_rate_card, RateCard, WALLET_NODE_COUNTS_SQL};

/// One account's position and burn, with the parts they are made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountQuote {
    /// The wallet's flag, its own allowance and the position.
    pub account: Account,
    pub currency: String,
    /// The ledger balance.
    pub ledger_minor: i64,
    /// Usage metered and not yet charged, at the current card.
    pub owed_minor: i64,
    /// The account's share of relay periods still open, as if they closed now.
    pub accruing_minor: i64,
    pub burn_minor_per_hour: i64,
    /// The card's relay-hour price; `None` when the card has none above 0.
    pub relay_hour_price_minor: Option<i64>,
}

#[async_trait]
pub trait CreditSource: Send + Sync {
    /// Ok(None): the user has no account.
    async fn quote(&self, user_id: &str, now: DateTime<Utc>)
        -> Result<Option<AccountQuote>, String>;
}

/// One relay period still open, and the account's share of its samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenPeriod {
    pub elapsed_ms: i64,
    pub own_weight: i64,
    pub total_weight: i64,
}

/// Thousandths of a relay-hour the account owes for `periods` if they all closed now:
/// per relay `elapsed_ms / 3600 * own / total`, in that order (integer division), and
/// nothing for a relay with no samples or no elapsed time.
pub fn accruing_milli_hours(periods: &[OpenPeriod]) -> i64 {
    periods.iter().fold(0i64, |sum, p| {
        if p.total_weight <= 0 || p.elapsed_ms <= 0 || p.own_weight <= 0 {
            return sum;
        }
        let milli = i128::from(p.elapsed_ms / 3600) * i128::from(p.own_weight)
            / i128::from(p.total_weight);
        sum.saturating_add(clamp_i64(milli))
    })
}

/// Thousandths of a relay-hour the account burns per hour, from each relay's recent
/// `(own, total)` sample weights: each relay adds `own * 1000 / total`, nothing when
/// its total is 0.
pub fn relay_burn_milli_per_hour(recent: &[(i64, i64)]) -> i64 {
    recent.iter().fold(0i64, |sum, &(own, total)| {
        if total <= 0 || own <= 0 {
            return sum;
        }
        sum.saturating_add(clamp_i64(i128::from(own) * 1000 / i128::from(total)))
    })
}

/// The ledger less what is owed and what is accruing.
pub fn position_minor(ledger_minor: i64, owed_minor: i64, accruing_minor: i64) -> i64 {
    ledger_minor
        .saturating_sub(owed_minor)
        .saturating_sub(accruing_minor)
}

/// The card's price for `unit`, or `None` for a unit the card does not price at all.
///
/// Mirrors the match in `ladder_billing::owed_minor` (left unchanged for its other
/// callers); `the_price_lookup_agrees_with_owed_minor` holds the two together.
fn unit_price_minor(card: &RateCard, unit: &str) -> Option<i64> {
    match unit {
        "egress_gb" => Some(card.egress_gb_minor),
        "gpu_minute" => Some(card.gpu_minute_minor),
        "node_minute" => Some(card.node_minute_minor),
        "relay_hour" => Some(card.relay_hour_minor),
        _ => None,
    }
}

/// Usage metered and not yet charged (rows of `UNRATED_USAGE_SQL`) must have a price
/// above 0 for its unit. `owed_minor` would count it at zero, and the rating pass cannot
/// charge it either, so the position would read high while the backlog grows.
fn check_owed_is_priced(card: &RateCard, unrated: &[(String, i64)]) -> Result<(), String> {
    for (unit, milli) in unrated {
        if *milli > 0 && unit_price_minor(card, unit).unwrap_or(0) <= 0 {
            return Err(format!(
                "rate card {} has no {unit} price, and {milli} milli of {unit} is metered \
                 and not yet charged",
                card.version
            ));
        }
    }
    Ok(())
}

fn clamp_i64(v: i128) -> i64 {
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

/// [`UNRATED_USAGE_SQL`] limited to rows metered at or before `$2`: what stays owed
/// while charging is not recorded as on, the rest being written off at the switch-on.
const UNRATED_USAGE_UNTIL_SQL: &str = "SELECT unit, SUM(quantity_milli)::BIGINT
   FROM mm_usage_events
  WHERE user_id = $1 AND rated_at IS NULL AND payer = 'wallet' AND occurred_at <= $2
  GROUP BY unit";

/// Per fan-out relay that is not gone and has a billing start: where its open period
/// began (the later of the billing start and the meter clock, as the meter's next
/// window would), and the viewer-sample weights of the user's streams and of all
/// streams, since that start (open) and over the last rate window (recent). Every
/// sample counts, as the meter counts it; a negative viewer count counts as 0, as in
/// the meter.
const RELAY_WEIGHTS_SQL: &str = "WITH relays AS (
    SELECT mm_node_id, GREATEST(billing_started_at, last_metered_at) AS period_start
      FROM mm_fleet_nodes
     WHERE flavor = 'fanout' AND state <> 'gone' AND billing_started_at IS NOT NULL
)
SELECT r.period_start,
       COALESCE(SUM(GREATEST(s.viewers, 0))
                FILTER (WHERE s.sampled_at >= r.period_start AND st.host_user_id = $1), 0)::BIGINT,
       COALESCE(SUM(GREATEST(s.viewers, 0))
                FILTER (WHERE s.sampled_at >= r.period_start), 0)::BIGINT,
       COALESCE(SUM(GREATEST(s.viewers, 0))
                FILTER (WHERE s.sampled_at > $2 AND st.host_user_id = $1), 0)::BIGINT,
       COALESCE(SUM(GREATEST(s.viewers, 0))
                FILTER (WHERE s.sampled_at > $2), 0)::BIGINT
  FROM relays r
  LEFT JOIN mm_relay_usage_samples s ON s.mm_node_id = r.mm_node_id AND s.sampled_at < $3
  LEFT JOIN mm_streams st ON st.id = s.broadcast_id
 GROUP BY r.mm_node_id, r.period_start
 ORDER BY r.mm_node_id";

/// Per live stream the user hosts: egress metered within the rate window and the
/// window actually covered, clipped to the stream's age (floor one minute), so a young
/// stream's rate is not diluted by the time before it started.
const LIVE_EGRESS_SQL: &str = "SELECT s.id,
       COALESCE((SELECT SUM(e.quantity_milli)::BIGINT
                   FROM mm_usage_events e
                  WHERE e.broadcast_id = s.id AND e.unit = 'egress_gb'
                    AND e.occurred_at > now() - make_interval(secs => $2)), 0),
       GREATEST(60, LEAST($2, EXTRACT(EPOCH FROM now() - s.started_at)))::BIGINT
  FROM mm_streams s
 WHERE s.host_user_id = $1 AND s.status = 'active'
 ORDER BY s.id";

pub struct PgCreditSource {
    pool: PgPool,
    wallet: PgWalletDb,
    /// The currency the rate card is read in; a wallet in another one is refused.
    currency: String,
}

impl PgCreditSource {
    pub fn new(pool: PgPool, currency: impl Into<String>) -> Self {
        Self {
            wallet: PgWalletDb::new(pool.clone()),
            pool,
            currency: currency.into(),
        }
    }
}

#[async_trait]
impl CreditSource for PgCreditSource {
    async fn quote(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<AccountQuote>, String> {
        let Some(wallet) = self
            .wallet
            .get(user_id)
            .await
            .map_err(|e| format!("reading the wallet failed: {e}"))?
        else {
            return Ok(None);
        };
        if wallet.currency != self.currency {
            return Err(format!(
                "wallet for {user_id} is in {} but the rate card is in {} — refusing to \
                 convert at a rate nobody agreed",
                wallet.currency, self.currency
            ));
        }
        let card = read_rate_card(&self.pool, &self.currency).await?;

        // Owed: metered, not yet charged, and not to be written off (see the module
        // docs). Waived rows are rated, so they are never here. No state row reads as
        // both columns NULL.
        let (charging_since, stopped_at): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT charging_since, stopped_at FROM mm_billing_state WHERE id")
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| format!("reading the billing state failed: {e}"))?
                .unwrap_or((None, None));
        let owed_query = match (charging_since, stopped_at) {
            (Some(_), _) => Some(sqlx::query_as(UNRATED_USAGE_SQL).bind(user_id)),
            (None, Some(stop)) => {
                Some(sqlx::query_as(UNRATED_USAGE_UNTIL_SQL).bind(user_id).bind(stop))
            }
            // Never switched off and not recorded as on: all of it will be written off.
            (None, None) => None,
        };
        let unrated: Vec<(String, i64)> = match owed_query {
            Some(q) => q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| format!("reading unrated usage failed: {e}"))?,
            None => Vec::new(),
        };
        // Only the rows counted: a row that will be written off is not in use.
        check_owed_is_priced(&card, &unrated)?;
        let owed = owed_minor(&card, &unrated);

        // Relays: open periods and the recent window, per relay.
        let recent_since = now - Duration::seconds(EGRESS_RATE_WINDOW_SECS);
        let relays: Vec<(DateTime<Utc>, i64, i64, i64, i64)> = sqlx::query_as(RELAY_WEIGHTS_SQL)
            .bind(user_id)
            .bind(recent_since)
            .bind(now)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| format!("reading relay samples failed: {e}"))?;
        let mut open = Vec::with_capacity(relays.len());
        let mut recent = Vec::with_capacity(relays.len());
        let mut on_relays = false;
        for (period_start, own_open, total_open, own_recent, total_recent) in relays {
            on_relays |= own_open > 0 || own_recent > 0;
            open.push(OpenPeriod {
                elapsed_ms: (now - period_start).num_milliseconds(),
                own_weight: own_open,
                total_weight: total_open,
            });
            recent.push((own_recent, total_recent));
        }
        if on_relays && card.relay_hour_minor <= 0 {
            return Err(format!(
                "rate card {} has no relay_hour price, and relays are serving {user_id}",
                card.version
            ));
        }
        let accruing = charge_minor(accruing_milli_hours(&open), card.relay_hour_minor);
        let relay_burn = charge_minor(relay_burn_milli_per_hour(&recent), card.relay_hour_minor);

        // Egress and wallet-paid transcoders, per live stream she hosts.
        let streams: Vec<(String, i64, i64)> = sqlx::query_as(LIVE_EGRESS_SQL)
            .bind(user_id)
            .bind(EGRESS_RATE_WINDOW_SECS as f64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| format!("measuring egress failed: {e}"))?;
        let mut egress_milli_per_hour = 0i64;
        let mut transcoders = 0i64;
        for (stream_id, milli, window) in &streams {
            egress_milli_per_hour = egress_milli_per_hour
                .saturating_add(milli.saturating_mul(3600) / (*window).max(1));
            let counts: Vec<(String, i64)> = sqlx::query_as(WALLET_NODE_COUNTS_SQL)
                .bind(format!("bc-{stream_id}-%"))
                .fetch_all(&self.pool)
                .await
                .map_err(|e| format!("counting fleet nodes failed: {e}"))?;
            transcoders += counts
                .iter()
                .filter(|(flavor, _)| flavor == "transcode")
                .map(|(_, n)| *n)
                .sum::<i64>();
        }
        if egress_milli_per_hour > 0 && card.egress_gb_minor <= 0 {
            return Err(format!(
                "rate card {} has no egress_gb price, and {user_id}'s streams are delivering",
                card.version
            ));
        }
        if transcoders > 0 && card.gpu_minute_minor <= 0 {
            return Err(format!(
                "rate card {} has no gpu_minute price, and {user_id}'s wallet pays for \
                 {transcoders} transcode node(s)",
                card.version
            ));
        }
        let egress_burn = charge_minor(egress_milli_per_hour, card.egress_gb_minor);
        let gpu_burn = transcoders
            .saturating_mul(60)
            .saturating_mul(card.gpu_minute_minor);

        Ok(Some(AccountQuote {
            account: Account {
                position_minor: position_minor(wallet.balance_minor, owed, accruing),
                keep_active: wallet.keep_active,
                allowance_minor: wallet.minus_allowance_minor,
            },
            currency: wallet.currency,
            ledger_minor: wallet.balance_minor,
            owed_minor: owed,
            accruing_minor: accruing,
            burn_minor_per_hour: relay_burn.saturating_add(egress_burn).saturating_add(gpu_burn),
            relay_hour_price_minor: (card.relay_hour_minor > 0).then_some(card.relay_hour_minor),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_position_is_the_ledger_less_owed_less_accruing() {
        assert_eq!(position_minor(1000, 500, 450), 50);
        assert_eq!(position_minor(100, 500, 450), -850, "and goes below zero");
        assert_eq!(position_minor(i64::MIN, 1, 1), i64::MIN, "saturating, never wrapping");
    }

    #[test]
    fn an_open_period_accrues_by_share() {
        let half_hour = OpenPeriod { elapsed_ms: 1_800_000, own_weight: 3, total_weight: 4 };
        let hour = OpenPeriod { elapsed_ms: 3_600_000, own_weight: 1, total_weight: 2 };
        let nobody = OpenPeriod { elapsed_ms: 3_600_000, own_weight: 0, total_weight: 0 };
        assert_eq!(accruing_milli_hours(&[half_hour]), 375);
        assert_eq!(accruing_milli_hours(&[half_hour, hour]), 875);
        assert_eq!(accruing_milli_hours(&[nobody]), 0);
        assert_eq!(accruing_milli_hours(&[]), 0);
    }

    #[test]
    fn a_period_with_no_elapsed_time_accrues_nothing() {
        let future = OpenPeriod { elapsed_ms: -60_000, own_weight: 3, total_weight: 4 };
        let zero = OpenPeriod { elapsed_ms: 0, own_weight: 3, total_weight: 4 };
        assert_eq!(accruing_milli_hours(&[future, zero]), 0);
    }

    /// Divided first, then multiplied: a large elapsed time and a large weight do not
    /// overflow, and the sum saturates rather than wrapping.
    #[test]
    fn large_periods_do_not_overflow() {
        let huge = OpenPeriod { elapsed_ms: i64::MAX, own_weight: i64::MAX, total_weight: i64::MAX };
        assert_eq!(accruing_milli_hours(&[huge]), i64::MAX / 3600);
        let wide = OpenPeriod { elapsed_ms: i64::MAX, own_weight: i64::MAX, total_weight: 1 };
        assert_eq!(accruing_milli_hours(&[wide, wide]), i64::MAX);
    }

    #[test]
    fn relay_burn_is_each_relays_share_of_an_hour() {
        assert_eq!(relay_burn_milli_per_hour(&[(1, 2)]), 500);
        assert_eq!(relay_burn_milli_per_hour(&[(1, 2), (3, 4)]), 1250);
        assert_eq!(relay_burn_milli_per_hour(&[(0, 5), (0, 0)]), 0);
        assert_eq!(relay_burn_milli_per_hour(&[(i64::MAX, i64::MAX)]), 1000);
    }

    fn priced_card() -> RateCard {
        RateCard {
            version: 7,
            node_minute_minor: 2,
            gpu_minute_minor: 3,
            egress_gb_minor: 5,
            relay_hour_minor: 11,
        }
    }

    /// The check and the pricing must agree on which units the card knows: walking
    /// the five rate card units, a whole unit of each is owed at exactly the price
    /// the check reads, and `storage_gb_month` (not a live burn unit) is unknown to both.
    #[test]
    fn the_price_lookup_agrees_with_owed_minor() {
        let card = priced_card();
        for unit in ["node_minute", "gpu_minute", "egress_gb", "relay_hour", "storage_gb_month"] {
            let owed = owed_minor(&card, &[(unit.to_string(), 1000)]);
            assert_eq!(owed, unit_price_minor(&card, unit).unwrap_or(0), "{unit}");
        }
        assert_eq!(unit_price_minor(&card, "relay_hour"), Some(11));
        assert_eq!(unit_price_minor(&card, "storage_gb_month"), None);
    }

    #[test]
    fn owed_usage_with_no_price_is_refused() {
        let no_relay = RateCard { relay_hour_minor: 0, ..priced_card() };
        let err = check_owed_is_priced(&no_relay, &[("relay_hour".into(), 250)]).unwrap_err();
        assert!(err.contains("relay_hour") && err.contains('7'), "{err}");

        let err = check_owed_is_priced(&priced_card(), &[("storage_gb_month".into(), 1)])
            .unwrap_err();
        assert!(err.contains("storage_gb_month"), "{err}");

        assert_eq!(check_owed_is_priced(&no_relay, &[("relay_hour".into(), 0)]), Ok(()));
        assert_eq!(
            check_owed_is_priced(&priced_card(), &[("relay_hour".into(), 250), ("egress_gb".into(), 9)]),
            Ok(())
        );
    }
}
