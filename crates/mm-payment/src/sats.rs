//! USD-cents to sats conversion for Lightning tips.

/// What a dollar is worth for a tip that does not say how many sats its donor saw.
///
/// The apps released before `amount_sats` (iPhone, and Android up to 0.2.0) let people
/// choose sats, count them into cents with this same number and send only the cents. With
/// any other number here, somebody who chose 5,000 sats would be asked for more or fewer.
/// So it stays, wrong as it is, for as long as those apps are in use, and nothing else may
/// use it: the real rate is [`crate::rate`].
pub const SATS_PER_USD_FOR_OLD_APPS: i64 = 1_500;

/// The sats of a tip that names only cents, at [`SATS_PER_USD_FOR_OLD_APPS`].
pub fn usd_cents_to_sats(cents: i64) -> i64 {
    (cents as f64 * SATS_PER_USD_FOR_OLD_APPS as f64 / 100.0).round() as i64
}

/// How far, in percent, the sats a donor saw may be from what the tip is worth now. The
/// rate moves while somebody writes a message.
const MAX_MOVED_PCT: i128 = 3;

/// One sat, in hundredths: this far apart is always fine. Apps show whole sats, and where a
/// dollar is few of them that alone can be more than [`MAX_MOVED_PCT`].
const ONE_SAT: i128 = 100;

/// The sats that `cents` are worth at `sats_per_usd`, rounded to a whole number, as the web pages
/// count them.
pub fn worth_now(cents: i64, sats_per_usd: i64) -> i64 {
    let hundredths = i128::from(cents) * i128::from(sats_per_usd);
    i64::try_from((hundredths + 50).div_euclid(100)).unwrap_or(i64::MAX)
}

/// Whether the `sats` a donor saw are still what `cents` are worth at `sats_per_usd`.
pub fn still_worth(cents: i64, sats: i64, sats_per_usd: i64) -> bool {
    if sats <= 0 {
        return false;
    }
    // Both in hundredths of a sat: no division, so nothing is rounded.
    let worth = i128::from(cents) * i128::from(sats_per_usd);
    let seen = i128::from(sats) * 100;
    let apart = (seen - worth).abs();
    let moved = apart.checked_mul(100).zip(worth.checked_mul(MAX_MOVED_PCT));
    apart <= ONE_SAT || moved.is_some_and(|(apart, most)| apart <= most)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_shown_is_what_is_asked_for() {
        assert_eq!(worth_now(500, 2_040), 10_200);
        assert_eq!([worth_now(1, 149), worth_now(1, 150), worth_now(0, 1_500)], [1, 2, 0]);
        assert_eq!(worth_now(i64::MAX, i64::MAX), i64::MAX);
        assert!(still_worth(137, worth_now(137, 1_061), 1_061));
    }

    #[test]
    fn one_dollar_is_1500_sats() {
        assert_eq!(usd_cents_to_sats(100), 1500);
        assert_eq!(usd_cents_to_sats(500), 7500);
    }

    #[test]
    fn zero_is_zero_and_the_conversion_is_monotonic() {
        assert_eq!(usd_cents_to_sats(0), 0);
        let mut last = 0;
        for cents in (0..=10_000).step_by(50) {
            let sats = usd_cents_to_sats(cents);
            assert!(sats >= last, "not monotonic at {cents}");
            last = sats;
        }
    }

    #[test]
    fn sats_up_to_three_percent_off_are_still_the_same_tip() {
        // $5.00 at 2,000 sats for a dollar is 10,000 sats.
        for (sats, fits) in [
            (10_000, true),
            (9_700, true),
            (10_300, true),
            (9_699, false),
            (10_301, false),
            // What the old number makes of $5.00.
            (7_500, false),
            (0, false),
            (-10_000, false),
            (i64::MAX, false),
            (i64::MIN, false),
        ] {
            assert_eq!(still_worth(500, sats, 2_000), fits, "{sats}");
        }
        assert!(!still_worth(i64::MAX, 1, i64::MAX));
    }

    /// An app rounds to whole sats, or to whole cents where people choose sats. Every amount
    /// the database takes, at both ends of the allowed rates and between them.
    #[test]
    fn rounding_in_an_app_is_never_a_moved_rate() {
        for rate in [10, 11, 33, 99, 100, 1_500, 2_037, 9_999, 99_999, 100_000] {
            for cents in 100..=100_000 {
                let worth = cents * rate;
                for (sats, how) in [
                    (worth / 100, "sats cut"),
                    ((worth + 50) / 100, "sats rounded"),
                    ((worth + 99) / 100, "sats up"),
                    // The most and the fewest sats that somebody can choose for these cents.
                    ((worth + rate - 1) / 100, "cents cut"),
                    ((worth - rate) / 100 + 1, "cents up"),
                ] {
                    assert!(
                        still_worth(cents, sats, rate),
                        "{cents} at {rate}, {how}: {sats}"
                    );
                }
            }
        }
        assert!(still_worth(245, 5_000, 2_037), "5,000 sats are $2.45");
    }

    /// Where a dollar is few sats, one sat is more than 3 %.
    #[test]
    fn one_sat_is_rounding_and_two_are_not() {
        // $1.05 at 10 sats for a dollar is ten and a half.
        for (sats, fits) in [(9, false), (10, true), (11, true), (12, false)] {
            assert_eq!(still_worth(105, sats, 10), fits, "{sats}");
        }
        for (sats, fits) in [(8, false), (9, true), (10, true), (11, true), (12, false)] {
            assert_eq!(still_worth(100, sats, 10), fits, "{sats}");
        }
        // Nothing is never what a tip is worth.
        assert!(!still_worth(5, 0, 10));
        assert!(!still_worth(1, -1, 10));
    }
}
