import type { Membership, Tier } from '../../api/creatorPage';
import { Sheet } from './Sheet';
import { price } from './Tiers';

/** From one paid tier to another there is no payment page, so it is asked here. */
export function ChangeSheet({
  tier,
  member,
  onYes,
  onClose,
}: {
  tier: Tier;
  member: Membership;
  onYes: () => void;
  onClose: () => void;
}) {
  return (
    <Sheet title={`Change to “${tier.name}”?`} onClose={onClose}>
      <p className="cp-quiet">
        It costs {price(tier.price_cents, tier.currency)} a month instead of{' '}
        {price(member.price_cents ?? 0, tier.currency)}. Stripe works out the difference for the days that are
        left, and uses the card you pay with.
      </p>
      <button type="button" className="cp-button cp-button--wide" onClick={onYes}>
        Change for {price(tier.price_cents, tier.currency)} a month
      </button>
      <button type="button" className="cp-button cp-button--soft cp-button--wide" onClick={onClose}>
        Leave it as it is
      </button>
    </Sheet>
  );
}
