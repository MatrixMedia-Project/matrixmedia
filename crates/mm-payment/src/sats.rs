//! USD-cents to sats conversion for Lightning tips.

/// Convert USD cents to approximate sats at a fixed rate (1 USD = 1500 sats).
/// The tip amount is quoted in cents; the creator's wallet is asked for this many sats.
pub fn usd_cents_to_sats(cents: i64) -> i64 {
    (cents as f64 * 1500.0 / 100.0).round() as i64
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
}
