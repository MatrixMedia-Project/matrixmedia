import type { Membership, Mine, Tier } from '../../api/creatorPage';

export function price(cents: number, currency: string): string {
  const digits = cents % 100 ? 2 : 0;
  const money = { style: 'currency', currency: currency.toUpperCase(), minimumFractionDigits: digits } as const;
  return (cents / 100).toLocaleString('en-US', money);
}

/** What a stranger has. */
export const NOTHING: Mine = { member: null, elsewhere: [], asked: [] };

/** What stands beside a tier for whoever looks at it. */
export type Standing =
  /** `unknown`: somebody is signed in, and what they have could not be read (yet). */
  | { kind: 'join' | 'ask' | 'waiting' | 'in' | 'below' | 'own' | 'unknown' }
  | { kind: 'buy'; label: string }
  /** Between free and paid one leaves the one first. */
  | { kind: 'other-kind' };

export function standing(tier: Tier, mine: Mine | null, isOwn: boolean): Standing {
  if (isOwn) return { kind: 'own' };
  if (!mine) return { kind: 'unknown' };
  const { member, asked } = mine;
  if (member?.tier_id === tier.id) return { kind: 'in' };
  // Whoever has a level has everything below it, too.
  if (member && (member.tier_level ?? 0) >= tier.tier_level) return { kind: 'below' };
  if (asked.includes(tier.id)) return { kind: 'waiting' };
  if (member && isPaid(member) !== tier.price_cents > 0) return { kind: 'other-kind' };
  if (tier.price_cents > 0) return { kind: 'buy', label: `${price(tier.price_cents, tier.currency)} a month` };
  return { kind: tier.needs_approval ? 'ask' : 'join' };
}

export const isPaid = (member: Membership) => (member.price_cents ?? 0) > 0;

/** Until when somebody has it who has left already. */
const until = (m: Membership) =>
  m.cancel_at_period_end && m.current_period_end ? new Date(m.current_period_end).toLocaleDateString() : null;

export interface TierActions {
  onJoin: (tier: Tier) => void;
  onAsk: (tier: Tier) => void;
  onTakeBack: (tier: Tier) => void;
  onLeave: (member: Membership) => void;
}

export function Tiers({
  tiers,
  mine,
  isOwn,
  busy,
  onJoin,
  onAsk,
  onTakeBack,
  onLeave,
}: { tiers: Tier[]; mine: Mine | null; isOwn: boolean; busy: boolean } & TierActions) {
  const button = (label: string, name: string, onClick: () => void, soft = false) => (
    <button
      type="button"
      className={soft ? 'cp-button cp-button--soft' : 'cp-button'}
      aria-label={`${label}: ${name}`}
      disabled={busy}
      onClick={onClick}
    >
      {label}
    </button>
  );
  const isIn = (m: Membership) => <p className="cp-in">{until(m) ? `You are in until ${until(m)}.` : 'You are in.'}</p>;

  return (
    <ul className="cp-tiers">
      {tiers.map((tier) => {
        const now = standing(tier, mine, isOwn);
        const member = now.kind === 'in' ? mine?.member : null;
        return (
          <li key={tier.id} className="cp-tier">
            <div>
              <h3>{tier.name}</h3>
              {tier.description && <p className="cp-quiet">{tier.description}</p>}
              {member && isIn(member)}
              {now.kind === 'waiting' && <p className="cp-in">Waiting for an answer.</p>}
              {now.kind === 'other-kind' && <p className="cp-quiet">Leave the tier you have first.</p>}
            </div>
            {now.kind === 'join' && button('Join', tier.name, () => onJoin(tier))}
            {now.kind === 'ask' && button('Ask to join', tier.name, () => onAsk(tier), true)}
            {now.kind === 'buy' && button(now.label, tier.name, () => onJoin(tier))}
            {now.kind === 'waiting' && button('Take back', tier.name, () => onTakeBack(tier), true)}
            {member && !until(member) && button('Leave', tier.name, () => onLeave(member), true)}
            {now.kind === 'below' && <span className="cp-quiet">Open to you</span>}
          </li>
        );
      })}
      {mine?.elsewhere.map((m) => (
        <li key={m.id} className="cp-tier">
          <div>
            <h3>{m.tier_name ?? 'A tier you have'}</h3>
            <p className="cp-quiet">Not offered on this page.</p>
            {isIn(m)}
          </div>
          {!until(m) && button('Leave', m.tier_name ?? 'A tier you have', () => onLeave(m), true)}
        </li>
      ))}
    </ul>
  );
}
