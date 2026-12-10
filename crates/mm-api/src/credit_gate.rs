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
//!
//! [`credits_for`] reads the same numbers for the in-app banner
//! (`GET /_mm/client/v1/credits`): only the caller's own account, never written to.

use chrono::{DateTime, Utc};
use mm_core::config::Config;
use mm_core::fleet::credit::{
    floor_minor, may_start_stream, may_use_relays_at_start, minutes_until, notice_clears,
    standing, Account, CreditSettings, NoticeKind, Standing,
};
use mm_core::fleet::ladder::LadderMode;
use mm_fleet::credit_source::{AccountQuote, CreditSource, PgCreditSource};
use sqlx::PgPool;

use crate::account_notices::newest_delivered_notice;
use crate::client::{CreditNotice, CreditsResponse};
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

/// Are the credit rules in force: billing on, and a ladder mode that acts (not
/// `Observe`)? The one place this is decided, for the go-live gate, the credits route
/// and the admin account view.
pub(crate) fn rules_in_force(billing_enabled: bool, mode: LadderMode) -> bool {
    billing_enabled && mode != LadderMode::Observe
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
    if !rules_in_force(billing_enabled, mode) {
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
    let mode = cfg.fleet.ladder_mode;
    let quote = PgCreditSource::new(pool.clone(), cfg.fleet.wallet_currency.clone())
        .quote(host_user_id, now)
        .await;
    if let Err(e) = &quote {
        tracing::warn!(
            user_id = %host_user_id,
            error = %e,
            "go-live gate: the account could not be read or priced; {}",
            when_unpriced(mode)
        );
    }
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
    let decision = decide_start(true, mode, &quote, &settings);
    if decision == StartDecision::Refuse {
        note_refusal(host_user_id, mode);
    }
    decision
}

/// A refused go-live leaves a trace an operator can find: one log line and the counter.
/// `info`, not `warn`: refusing is the rule working, not a fault.
fn note_refusal(host_user_id: &str, mode: LadderMode) {
    tracing::info!(
        user_id = %host_user_id,
        ladder_mode = %mode,
        "go-live gate: refused, the account's balance is below zero (402 MM_BALANCE_TOO_LOW)"
    );
    mm_core::metrics_global::GO_LIVE_REFUSALS_TOTAL
        .with_label_values(&["balance"])
        .inc();
}

/// What becomes of a stream whose account could not be read or priced, for the log
/// line: on the core where the rules are in force, as today while only observing.
fn when_unpriced(mode: LadderMode) -> &'static str {
    if mode == LadderMode::Observe {
        "observe mode: the stream starts as today"
    } else {
        "the stream starts on the core"
    }
}

/// [`start_decision_with`] on the state's database, now.
pub async fn start_decision(state: &SharedState, cfg: &Config, host_user_id: &str) -> StartDecision {
    start_decision_with(state.pg_pool.as_ref(), cfg, host_user_id, Utc::now()).await
}

/// The credits route's answer while the rules are not in force for this caller.
fn not_enforced() -> CreditsResponse {
    CreditsResponse {
        enforced: false,
        balance_minor: None,
        currency: None,
        can_go_live: None,
        standing: None,
        minutes_left: None,
        notice: None,
    }
}

/// The wire name of a standing.
pub(crate) fn standing_name(s: Standing) -> &'static str {
    match s {
        Standing::Served => "served",
        Standing::InAllowance => "in_allowance",
        Standing::AllowanceEnded => "allowance_ended",
    }
}

/// Minutes until zero for a positive position, until the floor at or below zero.
/// `None` when nothing is burning, when there is no floor to reach below zero, or when
/// the allowance has already ended. The admin account view reports the same figure.
pub(crate) fn minutes_left(
    a: &Account,
    s: &CreditSettings,
    burn_minor_per_hour: i64,
) -> Option<u32> {
    if standing(a, s) == Standing::AllowanceEnded {
        return None;
    }
    if a.position_minor > 0 {
        return minutes_until(a.position_minor, burn_minor_per_hour);
    }
    let floor = floor_minor(a, s)?;
    minutes_until(a.position_minor.saturating_add(floor), burn_minor_per_hour)
}

/// The credits route's answer for an account the rules are in force for.
pub fn credits_answer(
    quote: &AccountQuote,
    settings: &CreditSettings,
    notice: Option<CreditNotice>,
) -> CreditsResponse {
    let a = &quote.account;
    CreditsResponse {
        enforced: true,
        balance_minor: Some(a.position_minor),
        currency: Some(quote.currency.clone()),
        can_go_live: Some(may_start_stream(a, settings)),
        standing: Some(standing_name(standing(a, settings)).to_owned()),
        minutes_left: minutes_left(a, settings, quote.burn_minor_per_hour),
        notice,
    }
}

/// `GET /_mm/client/v1/credits` for `user_id` at `now`: the caller's own account only.
///
/// `{"enforced": false}` and nothing else when billing is off, the ladder only
/// observes, there is no database, the user has no account, or the account cannot be
/// read or priced (logged once, without the balance). The same on/off rule as
/// [`start_decision_with`], except that this route never reads anything in `Observe`.
/// A notice that cannot be read is logged and left out; the numbers still answer.
///
/// The stored notice is left out too when it no longer applies to the current quote
/// (its kind clears, as the notice pass would judge it) or its kind does not parse:
/// notice passes run only for hosts with a live stream, so after a top-up while not
/// live the row stays open until the next stream.
pub async fn credits_for(
    pool: Option<&PgPool>,
    cfg: &Config,
    user_id: &str,
    now: DateTime<Utc>,
) -> CreditsResponse {
    let Some(pool) = pool else {
        return not_enforced();
    };
    if !rules_in_force(cfg.fleet.billing_enabled, cfg.fleet.ladder_mode) {
        return not_enforced();
    }
    let quote = match PgCreditSource::new(pool.clone(), cfg.fleet.wallet_currency.clone())
        .quote(user_id, now)
        .await
    {
        Ok(Some(q)) => q,
        Ok(None) => return not_enforced(),
        Err(e) => {
            tracing::warn!(
                user_id = %user_id,
                error = %e,
                "credits route: the account could not be read or priced; answering not enforced"
            );
            return not_enforced();
        }
    };
    let settings = cfg.fleet.credit_settings();
    let notice = match newest_delivered_notice(pool, user_id).await {
        Ok(n) => n.filter(|n| notice_still_applies(&n.kind, &quote, &settings)),
        Err(e) => {
            tracing::warn!(
                user_id = %user_id,
                error = %e,
                "credits route: the newest notice could not be read; answering without it"
            );
            None
        }
    };
    credits_answer(&quote, &settings, notice)
}

/// Does a stored notice of `kind` still hold for `quote`? No for a kind that clears
/// now, and no for a kind this version does not know.
fn notice_still_applies(kind: &str, quote: &AccountQuote, settings: &CreditSettings) -> bool {
    NoticeKind::parse(kind).is_some_and(|k| {
        !notice_clears(&k, &quote.account, settings, quote.burn_minor_per_hour)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn the_rules_are_in_force_only_with_billing_on_and_a_mode_that_acts() {
        for (billing, mode, want) in [
            (false, LadderMode::Observe, false),
            (false, LadderMode::Degrade, false),
            (false, LadderMode::Full, false),
            (true, LadderMode::Observe, false),
            (true, LadderMode::Degrade, true),
            (true, LadderMode::Full, true),
        ] {
            assert_eq!(rules_in_force(billing, mode), want, "billing {billing}, {mode}");
        }
    }

    /// The log line for an unpriced account says what the gate then does.
    #[test]
    fn the_unpriced_log_line_matches_the_decision() {
        let s = settings(0);
        let unpriced: Result<Option<AccountQuote>, String> = Err("no rate card".into());
        assert_eq!(decide_start(true, LadderMode::Observe, &unpriced, &s), Go { relays: true });
        assert!(when_unpriced(LadderMode::Observe).contains("starts as today"));
        for mode in [LadderMode::Degrade, LadderMode::Full] {
            assert_eq!(decide_start(true, mode, &unpriced, &s), Go { relays: false });
            assert_eq!(when_unpriced(mode), "the stream starts on the core");
        }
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

    fn burning(
        position_minor: i64,
        keep_active: bool,
        allowance: Option<i64>,
        burn: i64,
    ) -> AccountQuote {
        AccountQuote {
            account: Account {
                position_minor,
                keep_active,
                allowance_minor: allowance,
            },
            currency: "eur".into(),
            ledger_minor: position_minor,
            owed_minor: 0,
            accruing_minor: 0,
            burn_minor_per_hour: burn,
            relay_hour_price_minor: Some(1200),
        }
    }

    #[test]
    fn the_credits_answer_counts_minutes_to_zero_then_to_the_floor() {
        let s = settings(0);
        // 1200 at 600 an hour: 120 minutes to zero.
        let a = credits_answer(&burning(1200, false, None, 600), &s, None);
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::json!({
                "enforced": true,
                "balance_minor": 1200,
                "currency": "eur",
                "can_go_live": true,
                "standing": "served",
                "minutes_left": 120
            })
        );
        // -50 with an allowance of 200 at 600 an hour: 150 left, 15 minutes.
        let a = credits_answer(&burning(-50, false, Some(200), 600), &s, None);
        assert_eq!(a.standing.as_deref(), Some("in_allowance"));
        assert_eq!(a.can_go_live, Some(false));
        assert_eq!(a.minutes_left, Some(15));
        // Nothing burning: no minutes.
        assert_eq!(credits_answer(&burning(1200, false, None, 0), &s, None).minutes_left, None);
        // At the end of the allowance: no minutes, even while burning.
        let a = credits_answer(&burning(-300, false, Some(200), 600), &s, None);
        assert_eq!(a.standing.as_deref(), Some("allowance_ended"));
        assert_eq!(a.can_go_live, Some(false));
        assert_eq!(a.minutes_left, None);
        // A keep-active account below zero with no limit has no floor to reach.
        let a = credits_answer(&burning(-500, true, None, 600), &s, None);
        assert_eq!(a.standing.as_deref(), Some("served"));
        assert_eq!(a.can_go_live, Some(true));
        assert_eq!(a.minutes_left, None);
    }

    #[test]
    fn the_credits_answer_carries_the_notice() {
        let notice = CreditNotice {
            kind: "below_zero".into(),
            message: "Your balance is below zero.".into(),
            sent_at: "2026-11-28T10:00:00+00:00".into(),
        };
        let a = credits_answer(&burning(-50, false, Some(200), 0), &settings(0), Some(notice));
        assert_eq!(
            serde_json::to_value(&a).unwrap()["notice"],
            serde_json::json!({
                "kind": "below_zero",
                "message": "Your balance is below zero.",
                "sent_at": "2026-11-28T10:00:00+00:00"
            })
        );
    }

    #[tokio::test]
    async fn without_a_database_the_credits_route_is_not_enforced() {
        let mut cfg = Config::default();
        cfg.fleet.billing_enabled = true;
        cfg.fleet.ladder_mode = LadderMode::Degrade;
        let a = credits_for(None, &cfg, "@alice:example.org", Utc::now()).await;
        assert_eq!(serde_json::to_string(&a).unwrap(), r#"{"enforced":false}"#);
    }
}
