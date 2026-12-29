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

/// Whether the `sats` a donor saw are still what `cents` are worth at `sats_per_usd`.
pub fn still_worth(cents: i64, sats: i64, sats_per_usd: i64) -> bool {
    // Both in hundredths of a sat: no division, so nothing is rounded.
    let worth = i128::from(cents) * i128::from(sats_per_usd);
    let seen = i128::from(sats) * 100;
    let apart = (seen - worth).abs().checked_mul(100);
    apart
        .zip(worth.checked_mul(MAX_MOVED_PCT))
        .is_some_and(|(apart, most)| apart <= most)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A phone rounds to whole sats, or to whole cents where people choose sats.
    #[test]
    fn rounding_in_an_app_is_never_a_moved_rate() {
        for rate in [100, 1_000, 2_037, 9_999, 100_000] {
            for cents in 100..=10_000 {
                let worth = cents * rate;
                assert!(
                    still_worth(cents, worth / 100, rate),
                    "{cents} at {rate}, cut"
                );
                assert!(
                    still_worth(cents, (worth + 99) / 100, rate),
                    "{cents} at {rate}, up"
                );
            }
        }
        assert!(still_worth(245, 5_000, 2_037), "5,000 sats are $2.45");
    }
}
