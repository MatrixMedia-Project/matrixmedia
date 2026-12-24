//! How a tip was paid, told from its row, in one place.
//!
//! There is no column for it. What each way of paying leaves on `mm_donations`:
//!
//! | Paid with | `stripe_session_id` | `payment_hash` |
//! |---|---|---|
//! | Card (Stripe, fakestripe) | `cs_…` | none |
//! | Lightning, from the creator's wallet | the tip's own id | set |
//! | Lightning, before V018 | the tip's own id | none |
//! | Lightning, from the operator's wallet (removed in December 2026) | the invoice's hash | none |
//! | Payments sandbox, card; a server with a mock Stripe key | `mock_…` | none |
//! | Payments sandbox, Lightning | `mock_…` | set |
//! | Before there was Lightning | none, or `cs_…` | none |

use mm_db::models::Donation;

/// The tip was paid with Lightning; every other tip was paid by card.
pub(crate) fn is_lightning(tip: &Donation) -> bool {
    tip.payment_hash.is_some()
        || tip
            .stripe_session_id
            .as_deref()
            .is_some_and(|id| !id.starts_with("cs_") && !id.starts_with("mock_"))
}

/// [`is_lightning`] as a condition on an `mm_donations` row aliased `d`. Never NULL, so it can
/// be negated.
pub(crate) const LIGHTNING_SQL: &str = "(d.payment_hash IS NOT NULL
         OR (d.stripe_session_id IS NOT NULL
             AND NOT starts_with(d.stripe_session_id, 'cs_')
             AND NOT starts_with(d.stripe_session_id, 'mock_')))";
