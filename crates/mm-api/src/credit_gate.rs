//! The go-live gate (media path module 2): may a new stream start, and may it use
//! rented relays?
//!
//! The rules are `mm_core::fleet::credit`'s; the account's numbers come from
//! [`PgCreditSource`]. This module only joins the two at the one place a stream is
//! created (`client::create_stream_record`). A stream that is already live never comes
//! through here, so it is never refused or ended for balance reasons.
//!
//! In `create_stream_record` the gate runs after the active-stream check, so a room
//! that is already live still answers 409 `MM_STREAM_ACTIVE` naming its stream (the
//! answer apps resume by), and before the E2EE checks and the SFU room creation.

use chrono::{DateTime, Utc};
use mm_core::config::Config;
use mm_core::fleet::credit::{may_start_stream, may_use_relays_at_start, CreditSettings};
use mm_core::fleet::ladder::LadderMode;
use mm_fleet::credit_source::{AccountQuote, CreditSource, PgCreditSource};
use sqlx::PgPool;

use crate::state::SharedState;

/// The answer to a go-live refused because the account is below zero.
pub const GO_LIVE_REFUSED: &str =
    "You cannot start a stream while your account balance is below zero. Add credits, then try again.";

/// What the gate decided for a stream about to be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    /// Start it. `relays: false` fixes it in media path state `core`.
    Go { relays: bool },
    /// Do not start it: the account is below zero.
    Refuse,
}

/// The gate's rule, from the account's quote.
///
/// Billing off, or the ladder only observing: every stream starts as today. An account
/// that cannot be read or priced, or a user with no account, starts on the core: a
/// start is never blocked by our own failure, and no relay is given on a balance
/// nobody could read. Otherwise the credit rules decide. `Full` decides as `Degrade`.
pub fn decide_start(
    billing_enabled: bool,
    mode: LadderMode,
    quote: &Result<Option<AccountQuote>, String>,
    settings: &CreditSettings,
) -> StartDecision {
    if !billing_enabled || mode == LadderMode::Observe {
        return StartDecision::Go { relays: true };
    }
    match quote {
        Err(_) | Ok(None) => StartDecision::Go { relays: false },
        Ok(Some(q)) if !may_start_stream(&q.account, settings) => StartDecision::Refuse,
        Ok(Some(q)) => StartDecision::Go {
            relays: may_use_relays_at_start(&q.account, settings, q.relay_hour_price_minor),
        },
    }
}

/// The gate for `host_user_id` starting a stream at `now`, reading the account from
/// `pool`. With no pool, or billing off, nothing is read and the stream starts as
/// today. A quote that fails is logged and the stream starts on the core. In `Observe`
/// the stream starts as today and one line says what `Degrade` would have decided.
pub async fn start_decision_with(
    pool: Option<&PgPool>,
    cfg: &Config,
    host_user_id: &str,
    now: DateTime<Utc>,
) -> StartDecision {
    let Some(pool) = pool else {
        return StartDecision::Go { relays: true };
    };
    if !cfg.fleet.billing_enabled {
        return StartDecision::Go { relays: true };
    }
    let settings = cfg.fleet.credit_settings();
    let quote = PgCreditSource::new(pool.clone(), cfg.fleet.wallet_currency.clone())
        .quote(host_user_id, now)
        .await;
    if let Err(e) = &quote {
        tracing::warn!(
            user_id = %host_user_id,
            error = %e,
            "go-live gate: the account could not be read or priced; the stream starts on the core"
        );
    }
    let mode = cfg.fleet.ladder_mode;
    if mode == LadderMode::Observe {
        let would = match decide_start(true, LadderMode::Degrade, &quote, &settings) {
            StartDecision::Refuse => "refuse the stream",
            StartDecision::Go { relays: false } => "start the stream on the core only",
            StartDecision::Go { relays: true } => "start the stream as today",
        };
        tracing::info!(
            user_id = %host_user_id,
            "go-live gate (observe): in degrade mode it would {would}"
        );
    }
    decide_start(true, mode, &quote, &settings)
}

/// [`start_decision_with`] on the state's database, now.
pub async fn start_decision(state: &SharedState, cfg: &Config, host_user_id: &str) -> StartDecision {
    start_decision_with(state.pg_pool.as_ref(), cfg, host_user_id, Utc::now()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::fleet::credit::Account;
    use StartDecision::{Go, Refuse};

    fn settings(allowance: i64) -> CreditSettings {
        CreditSettings {
            notify_before_minutes: 15,
            notify_at_minor: vec![],
            minus_allowance_minor: allowance,
            keep_active_threshold_minor: None,
        }
    }

    fn quote(position_minor: i64, keep_active: bool) -> Result<Option<AccountQuote>, String> {
        Ok(Some(AccountQuote {
            account: Account {
                position_minor,
                keep_active,
                allowance_minor: None,
            },
            currency: "eur".into(),
            ledger_minor: position_minor,
            owed_minor: 0,
            accruing_minor: 0,
            burn_minor_per_hour: 0,
            relay_hour_price_minor: Some(1200),
        }))
    }

    #[test]
    fn the_gate_follows_the_table() {
        let s = settings(0);
        for (position, keep_active, want) in [
            (5000, false, Go { relays: true }),
            (1199, false, Go { relays: false }),
            (0, false, Go { relays: false }),
            (-1, false, Refuse),
            (-1, true, Go { relays: true }),
        ] {
            assert_eq!(
                decide_start(true, LadderMode::Degrade, &quote(position, keep_active), &s),
                want,
                "position {position}, keep-active {keep_active}"
            );
        }
    }

    #[test]
    fn the_gate_is_open_when_billing_is_off_or_only_observing() {
        let s = settings(0);
        assert_eq!(
            decide_start(false, LadderMode::Degrade, &quote(-1, false), &s),
            Go { relays: true }
        );
        assert_eq!(
            decide_start(true, LadderMode::Observe, &quote(-1, false), &s),
            Go { relays: true }
        );
    }

    #[test]
    fn full_mode_decides_as_degrade() {
        let s = settings(0);
        assert_eq!(decide_start(true, LadderMode::Full, &quote(-1, false), &s), Refuse);
        assert_eq!(
            decide_start(true, LadderMode::Full, &quote(1199, false), &s),
            Go { relays: false }
        );
    }

    #[test]
    fn an_account_that_cannot_be_read_starts_on_the_core() {
        let s = settings(0);
        assert_eq!(
            decide_start(true, LadderMode::Degrade, &Err("reading the wallet failed".into()), &s),
            Go { relays: false }
        );
        assert_eq!(
            decide_start(true, LadderMode::Degrade, &Ok(None), &s),
            Go { relays: false }
        );
    }

    #[tokio::test]
    async fn without_a_database_every_stream_starts_as_today() {
        let mut cfg = Config::default();
        cfg.fleet.billing_enabled = true;
        cfg.fleet.ladder_mode = LadderMode::Degrade;
        assert_eq!(
            start_decision_with(None, &cfg, "@alice:example.org", Utc::now()).await,
            Go { relays: true }
        );
    }
}
