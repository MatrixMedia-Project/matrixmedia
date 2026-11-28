//! Pure credit rules for a streamer's prepaid account.
//!
//! Every rule about an account's balance lives here: who is still served, who
//! may start a stream, who may have relays from the first second, and which
//! warning is due. No I/O, no clock, no database: the charging loop and the
//! notice sender gather the facts and call these functions, so the rules are
//! testable without moving any money.
//!
//! Amounts are whole minor currency units. A position below zero is credit the
//! server has extended; the floor is how far below zero that credit may go.

/// The server-wide credit settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditSettings {
    /// How many minutes ahead of running out a time warning is sent, and how
    /// long a stop must have been announced before relays may be taken away.
    pub notify_before_minutes: u32,
    /// Balances that each get a one-off notice when the position drops below
    /// them. Descending, positive.
    pub notify_at_minor: Vec<i64>,
    /// How far below zero an ordinary account may go.
    pub minus_allowance_minor: i64,
    /// How far below zero a keep-active account may go; `None` is no limit.
    pub keep_active_threshold_minor: Option<i64>,
}

/// One streamer's account, as far as the rules need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Account {
    pub position_minor: i64,
    /// Kept streaming below zero, up to the keep-active threshold.
    pub keep_active: bool,
    /// This streamer's own allowance, replacing whichever server-wide limit
    /// would otherwise apply.
    pub allowance_minor: Option<i64>,
}

/// Where an account stands against its balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Fully served.
    Served,
    /// Below the paid balance, running on the allowance.
    InAllowance,
    /// The allowance is used up.
    AllowanceEnded,
}

/// How far below zero the account may go; `None` is no limit.
///
/// The streamer's own allowance wins over the server-wide one. Only a
/// keep-active account can be without a limit, and only when neither its own
/// allowance nor the server's keep-active threshold is set.
pub fn floor_minor(a: &Account, s: &CreditSettings) -> Option<i64> {
    if a.keep_active {
        a.allowance_minor.or(s.keep_active_threshold_minor)
    } else {
        Some(a.allowance_minor.unwrap_or(s.minus_allowance_minor))
    }
}

/// Is the position still above the floor? No floor is always above it.
fn above_floor(position_minor: i64, floor: Option<i64>) -> bool {
    floor.is_none_or(|f| position_minor > f.saturating_neg())
}

/// Where the account stands.
///
/// A keep-active account is served all the way down to its floor. An ordinary
/// one is served only while its position is positive, then runs on its
/// allowance until the floor.
pub fn standing(a: &Account, s: &CreditSettings) -> Standing {
    let floor = floor_minor(a, s);
    if a.keep_active {
        if above_floor(a.position_minor, floor) {
            Standing::Served
        } else {
            Standing::AllowanceEnded
        }
    } else if a.position_minor > 0 {
        Standing::Served
    } else if above_floor(a.position_minor, floor) {
        Standing::InAllowance
    } else {
        Standing::AllowanceEnded
    }
}

/// May the account start a new stream? An ordinary account needs a position
/// of at least zero: the allowance carries a stream that is already running,
/// it does not pay for a new one.
pub fn may_start_stream(a: &Account, s: &CreditSettings) -> bool {
    a.position_minor >= 0 || (a.keep_active && standing(a, s) == Standing::Served)
}

/// May a stream starting now have relays from the start?
///
/// An ordinary account needs at least one relay hour of credit at a known,
/// positive price; an unknown or free price never qualifies, because relays
/// are never free to run.
pub fn may_use_relays_at_start(
    a: &Account,
    s: &CreditSettings,
    relay_hour_price_minor: Option<i64>,
) -> bool {
    if a.keep_active && standing(a, s) == Standing::Served {
        return true;
    }
    matches!(relay_hour_price_minor, Some(p) if p > 0 && a.position_minor >= p)
}

/// Whole minutes until `amount_minor` is spent at `burn_minor_per_hour`,
/// rounded down. `None` when nothing is burning, so no time is known.
pub fn minutes_until(amount_minor: i64, burn_minor_per_hour: i64) -> Option<u32> {
    if burn_minor_per_hour <= 0 {
        return None;
    }
    if amount_minor <= 0 {
        return Some(0);
    }
    // Widened so a large balance cannot overflow on the way to minutes.
    let minutes = i128::from(amount_minor) * 60 / i128::from(burn_minor_per_hour);
    Some(u32::try_from(minutes).unwrap_or(u32::MAX))
}

/// A warning a streamer can be sent about their balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// The position dropped below one of the listed balances.
    AtBalance(i64),
    /// The paid balance runs out within the lead.
    LowTime,
    /// The position is below zero, running on the allowance.
    BelowZero,
    /// The allowance runs out within the lead.
    AllowanceTime,
    /// The allowance is used up.
    AllowanceEnded,
}

impl NoticeKind {
    /// The stable key a notice is recorded under, so the same notice is not
    /// sent twice while it stays open.
    pub fn key(&self) -> String {
        match self {
            NoticeKind::AtBalance(x) => format!("at_balance:{x}"),
            NoticeKind::LowTime => "low_time".to_owned(),
            NoticeKind::BelowZero => "below_zero".to_owned(),
            NoticeKind::AllowanceTime => "allowance_time".to_owned(),
            NoticeKind::AllowanceEnded => "allowance_ended".to_owned(),
        }
    }

    /// The kind a stored key names: the exact inverse of [`NoticeKind::key`].
    /// `None` for anything `key` would never produce.
    pub fn parse(key: &str) -> Option<NoticeKind> {
        let kind = match key {
            "low_time" => NoticeKind::LowTime,
            "below_zero" => NoticeKind::BelowZero,
            "allowance_time" => NoticeKind::AllowanceTime,
            "allowance_ended" => NoticeKind::AllowanceEnded,
            _ => NoticeKind::AtBalance(key.strip_prefix("at_balance:")?.parse().ok()?),
        };
        // Only the spelling `key` writes: "at_balance:+5" or "at_balance:05" is not one.
        (kind.key() == key).then_some(kind)
    }
}

/// Is `minutes` within the lead? An unknown time never is, and a lead of 0
/// switches the time warnings off rather than firing them at the last minute.
fn within_lead(minutes: Option<u32>, notify_before_minutes: u32) -> bool {
    notify_before_minutes > 0 && matches!(minutes, Some(m) if m <= notify_before_minutes)
}

/// Are `minutes` far enough out (at least twice the lead) for a time warning to
/// clear? The gap between the lead and twice the lead stops a warning from
/// clearing and firing again as the burn rate wobbles.
fn past_twice_the_lead(minutes: Option<u32>, notify_before_minutes: u32) -> bool {
    minutes.is_none_or(|m| u64::from(m) >= 2 * u64::from(notify_before_minutes))
}

/// Minutes until the account reaches its floor; `None` without a floor.
fn minutes_to_floor(a: &Account, s: &CreditSettings, burn_minor_per_hour: i64) -> Option<u32> {
    let floor = floor_minor(a, s)?;
    minutes_until(a.position_minor.saturating_add(floor), burn_minor_per_hour)
}

/// Every notice kind whose condition holds now, mildest first.
pub fn notices_in_force(
    a: &Account,
    s: &CreditSettings,
    burn_minor_per_hour: i64,
) -> Vec<NoticeKind> {
    let position = a.position_minor;
    let lead = s.notify_before_minutes;
    let ended = standing(a, s) == Standing::AllowanceEnded;

    let mut kinds: Vec<NoticeKind> = s
        .notify_at_minor
        .iter()
        .filter(|&&x| position < x)
        .map(|&x| NoticeKind::AtBalance(x))
        .collect();
    if position > 0 && within_lead(minutes_until(position, burn_minor_per_hour), lead) {
        kinds.push(NoticeKind::LowTime);
    }
    if position < 0 && !ended {
        kinds.push(NoticeKind::BelowZero);
    }
    if position <= 0
        && matches!(floor_minor(a, s), Some(f) if f > 0)
        && !ended
        && within_lead(minutes_to_floor(a, s, burn_minor_per_hour), lead)
    {
        kinds.push(NoticeKind::AllowanceTime);
    }
    if ended {
        kinds.push(NoticeKind::AllowanceEnded);
    }
    kinds
}

/// Has the condition behind an open notice of `kind` gone away?
pub fn notice_clears(
    kind: &NoticeKind,
    a: &Account,
    s: &CreditSettings,
    burn_minor_per_hour: i64,
) -> bool {
    let position = a.position_minor;
    let lead = s.notify_before_minutes;
    let ended = standing(a, s) == Standing::AllowanceEnded;
    match *kind {
        NoticeKind::AtBalance(x) => position >= x,
        NoticeKind::LowTime => {
            position > 0 && past_twice_the_lead(minutes_until(position, burn_minor_per_hour), lead)
        }
        NoticeKind::BelowZero => position > 0,
        NoticeKind::AllowanceTime => {
            position > 0
                || (!ended
                    && past_twice_the_lead(minutes_to_floor(a, s, burn_minor_per_hour), lead))
        }
        NoticeKind::AllowanceEnded => !ended,
    }
}

/// The notice to send now, if any: the most severe kind in force, unless it is
/// already open. A milder kind never fires while a more severe one is in force,
/// so a streamer who falls straight to the end hears that, not every step on
/// the way.
pub fn notice_due(in_force: &[NoticeKind], open_keys: &[String]) -> Option<NoticeKind> {
    let most_severe = in_force.last()?;
    let key = most_severe.key();
    if open_keys.contains(&key) {
        None
    } else {
        Some(*most_severe)
    }
}

/// Does sending this notice announce that the stream's relays will stop?
///
/// The allowance warnings always do. `LowTime` does only for an account with no
/// allowance, whose paid balance running out is the end of it.
pub fn announces_the_stop(kind: &NoticeKind, a: &Account, s: &CreditSettings) -> bool {
    match kind {
        NoticeKind::AllowanceTime | NoticeKind::AllowanceEnded => true,
        NoticeKind::LowTime => floor_minor(a, s) == Some(0),
        NoticeKind::AtBalance(_) | NoticeKind::BelowZero => false,
    }
}

/// May relays be taken away? Only once a stop has been announced and the
/// announcement is at least the lead old, so the streamer always got the
/// promised warning first. Never without an announcement.
pub fn relays_may_stop(
    secs_since_the_stop_was_announced: Option<u64>,
    notify_before_minutes: u32,
) -> bool {
    matches!(
        secs_since_the_stop_was_announced,
        Some(secs) if secs >= u64::from(notify_before_minutes) * 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use NoticeKind::{AllowanceTime, AtBalance, BelowZero, LowTime};
    use Standing::{InAllowance, Served};

    fn s(allowance: i64, keep_threshold: Option<i64>) -> CreditSettings {
        CreditSettings {
            notify_before_minutes: 15,
            notify_at_minor: vec![],
            minus_allowance_minor: allowance,
            keep_active_threshold_minor: keep_threshold,
        }
    }

    fn ordinary(position_minor: i64) -> Account {
        Account {
            position_minor,
            keep_active: false,
            allowance_minor: None,
        }
    }

    fn keep_active(position_minor: i64) -> Account {
        Account {
            keep_active: true,
            ..ordinary(position_minor)
        }
    }

    fn own_allowance(account: Account, allowance_minor: i64) -> Account {
        Account {
            allowance_minor: Some(allowance_minor),
            ..account
        }
    }

    fn assert_table(settings: &CreditSettings, rows: &[(Account, Standing, bool)]) {
        for &(account, want_standing, want_start) in rows {
            assert_eq!(
                standing(&account, settings),
                want_standing,
                "standing of {account:?}"
            );
            assert_eq!(
                may_start_stream(&account, settings),
                want_start,
                "may_start_stream of {account:?}"
            );
        }
    }

    #[test]
    fn an_ordinary_account_follows_the_design_table() {
        assert_table(
            &s(200, None),
            &[
                (ordinary(1), Served, true),
                (ordinary(0), InAllowance, true),
                (ordinary(-1), InAllowance, false),
                (ordinary(-199), InAllowance, false),
                (ordinary(-200), Standing::AllowanceEnded, false),
                (ordinary(-5000), Standing::AllowanceEnded, false),
            ],
        );
    }

    #[test]
    fn with_no_allowance_zero_is_the_end_of_it() {
        assert_table(
            &s(0, None),
            &[
                (ordinary(1), Served, true),
                (ordinary(0), Standing::AllowanceEnded, true),
                (ordinary(-1), Standing::AllowanceEnded, false),
            ],
        );
    }

    #[test]
    fn a_keep_active_account_is_served_until_its_threshold() {
        assert_table(&s(200, None), &[(keep_active(-1_000_000), Served, true)]);
        assert_table(
            &s(200, Some(1000)),
            &[
                (keep_active(-999), Served, true),
                (keep_active(-1000), Standing::AllowanceEnded, false),
            ],
        );
        assert_table(
            &s(200, None),
            &[(
                own_allowance(keep_active(-300), 300),
                Standing::AllowanceEnded,
                false,
            )],
        );
        assert_eq!(floor_minor(&keep_active(-5), &s(200, None)), None);
    }

    #[test]
    fn a_streamers_own_allowance_replaces_the_server_wide_one() {
        let server = s(200, None);
        assert_eq!(
            standing(&own_allowance(ordinary(-50), 50), &server),
            Standing::AllowanceEnded
        );
        assert_eq!(
            standing(&own_allowance(ordinary(-200), 500), &server),
            InAllowance
        );
        assert_eq!(
            floor_minor(&own_allowance(ordinary(0), 50), &server),
            Some(50)
        );
        assert_eq!(floor_minor(&ordinary(0), &server), Some(200));
    }

    #[test]
    fn relays_at_go_live_need_one_relay_hour_of_credit() {
        let server = s(200, None);
        for (position, price, want) in [
            (1199, Some(1200), false),
            (1200, Some(1200), true),
            (5000, None, false),
            (5000, Some(0), false),
        ] {
            assert_eq!(
                may_use_relays_at_start(&ordinary(position), &server, price),
                want,
                "ordinary at {position} with price {price:?}"
            );
        }
        for price in [None, Some(0), Some(1200)] {
            assert!(
                may_use_relays_at_start(&keep_active(-50), &server, price),
                "keep-active at -50 with no threshold, price {price:?}"
            );
        }
        for price in [None, Some(1200)] {
            assert!(
                !may_use_relays_at_start(&keep_active(-1000), &s(200, Some(1000)), price),
                "keep-active past its threshold, price {price:?}"
            );
        }
    }

    #[test]
    fn minutes_are_rounded_down_and_unknown_without_a_burn() {
        for (amount, burn, want) in [
            (300, 1200, Some(15)),
            (319, 1200, Some(15)),
            (320, 1200, Some(16)),
            (0, 1200, Some(0)),
            (-5, 100, Some(0)),
            (300, 0, None),
        ] {
            assert_eq!(
                minutes_until(amount, burn),
                want,
                "minutes_until({amount}, {burn})"
            );
        }
    }

    #[test]
    fn notices_come_mildest_first() {
        let settings = CreditSettings {
            notify_at_minor: vec![1000, 500],
            ..s(200, None)
        };
        let both = [AtBalance(1000), AtBalance(500)];
        for (position, burn, want) in [
            (700, 1200, vec![AtBalance(1000)]),
            (300, 1200, vec![both[0], both[1], LowTime]),
            (320, 1200, vec![both[0], both[1]]),
            (-50, 0, vec![both[0], both[1], BelowZero]),
            // 150 above the floor at 1200 an hour: 7 minutes to the floor.
            (-50, 1200, vec![both[0], both[1], BelowZero, AllowanceTime]),
            (
                -200,
                1200,
                vec![both[0], both[1], NoticeKind::AllowanceEnded],
            ),
        ] {
            assert_eq!(
                notices_in_force(&ordinary(position), &settings, burn),
                want,
                "position {position}, burn {burn}"
            );
        }
        // Zero is not below zero.
        assert_eq!(notices_in_force(&ordinary(0), &s(200, None), 0), vec![]);
    }

    #[test]
    fn with_no_lead_neither_time_warning_is_ever_in_force() {
        let settings = CreditSettings {
            notify_before_minutes: 0,
            ..s(200, None)
        };
        // Both amounts round down to 0 minutes at this burn.
        assert_eq!(notices_in_force(&ordinary(1), &settings, 1_000_000), vec![]);
        assert_eq!(
            notices_in_force(&ordinary(-199), &settings, 1_000_000),
            vec![BelowZero]
        );
    }

    #[test]
    fn notice_keys_are_stable() {
        for (kind, key) in [
            (AtBalance(500), "at_balance:500"),
            (LowTime, "low_time"),
            (BelowZero, "below_zero"),
            (AllowanceTime, "allowance_time"),
            (NoticeKind::AllowanceEnded, "allowance_ended"),
        ] {
            assert_eq!(kind.key(), key);
        }
    }

    #[test]
    fn a_key_parses_back_to_its_kind() {
        for kind in [
            AtBalance(500),
            AtBalance(-20),
            LowTime,
            BelowZero,
            AllowanceTime,
            NoticeKind::AllowanceEnded,
        ] {
            assert_eq!(NoticeKind::parse(&kind.key()), Some(kind), "{kind:?}");
        }
        for garbage in [
            "",
            "garbage",
            "at_balance:",
            "at_balance:abc",
            "at_balance:+500",
            "at_balance:0500",
            "restored",
            "LOW_TIME",
        ] {
            assert_eq!(NoticeKind::parse(garbage), None, "{garbage:?}");
        }
    }

    #[test]
    fn only_the_most_severe_new_kind_is_due() {
        let open = |keys: &[&str]| keys.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            notice_due(&[AtBalance(500), NoticeKind::AllowanceEnded], &open(&[])),
            Some(NoticeKind::AllowanceEnded)
        );
        assert_eq!(
            notice_due(&[AtBalance(500), LowTime], &open(&["low_time"])),
            None
        );
        assert_eq!(
            notice_due(&[BelowZero, AllowanceTime], &open(&["below_zero"])),
            Some(AllowanceTime)
        );
        assert_eq!(notice_due(&[], &open(&[])), None);
    }

    #[test]
    fn a_time_warning_clears_only_at_twice_the_lead() {
        let settings = s(200, None);
        for (position, burn, want) in [
            (300, 1200, false), // 15 minutes
            (320, 1200, false), // 16 minutes
            (600, 1200, true),  // 30 minutes
            (300, 0, true),     // no burn: no known time to zero
            (-1, 1200, false),
        ] {
            assert_eq!(
                notice_clears(&LowTime, &ordinary(position), &settings, burn),
                want,
                "LowTime at {position}, burn {burn}"
            );
        }
    }

    #[test]
    fn each_notice_clears_on_its_own_condition() {
        let settings = s(200, None);
        let clears = |kind: NoticeKind, position: i64, burn: i64| {
            notice_clears(&kind, &ordinary(position), &settings, burn)
        };
        assert!(!clears(AtBalance(500), 499, 1200));
        assert!(clears(AtBalance(500), 500, 1200));
        assert!(!clears(BelowZero, 0, 1200));
        assert!(clears(BelowZero, 1, 1200));
        // AllowanceTime: 150 above the floor is 7 minutes at 1200 an hour, 30 at 300.
        assert!(!clears(AllowanceTime, -50, 1200));
        assert!(clears(AllowanceTime, -50, 300));
        assert!(clears(AllowanceTime, 1, 1200));
        assert!(clears(AllowanceTime, -50, 0));
        assert!(!clears(AllowanceTime, -200, 0));
        assert!(!clears(NoticeKind::AllowanceEnded, -200, 1200));
        assert!(clears(NoticeKind::AllowanceEnded, -199, 1200));
    }

    #[test]
    fn only_some_notices_announce_the_stop() {
        let account = ordinary(-50);
        let settings = s(200, None);
        for (kind, want) in [
            (AllowanceTime, true),
            (NoticeKind::AllowanceEnded, true),
            (LowTime, false),
            (BelowZero, false),
            (AtBalance(500), false),
        ] {
            assert_eq!(
                announces_the_stop(&kind, &account, &settings),
                want,
                "{kind:?} with allowance 200"
            );
        }
        assert!(announces_the_stop(&LowTime, &ordinary(100), &s(0, None)));
    }

    #[test]
    fn relays_stop_only_after_the_announcement_has_aged() {
        for (secs, lead, want) in [
            (None, 15, false),
            (Some(899), 15, false),
            (Some(900), 15, true),
            (Some(0), 0, true),
            (None, 0, false),
        ] {
            assert_eq!(
                relays_may_stop(secs, lead),
                want,
                "relays_may_stop({secs:?}, {lead})"
            );
        }
    }
}
