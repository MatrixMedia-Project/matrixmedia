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
//! measured on its live streams exactly as the ladder's quote measures it, and an hour
//! of every transcoder the wallet pays for.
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
use crate::wallet_billing::{read_rate_card, WALLET_NODE_COUNTS_SQL};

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

fn clamp_i64(v: i128) -> i64 {
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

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
/// window actually covered, clipped to the stream's age (floor one minute). The same
/// measurement as `LadderBillingSource::quote`.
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

        // Owed: metered, not yet charged. Waived rows are rated, so they are not here.
        let unrated: Vec<(String, i64)> = sqlx::query_as(UNRATED_USAGE_SQL)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| format!("reading unrated usage failed: {e}"))?;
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
}
