import { useState } from 'react';
import { setTierNeedsApproval, type CreatorTier } from '../api/CreatorApiClient';
import { ConfirmDialog } from '../ui/ConfirmDialog';

/** Who gets into a tier, in the list on My Tiers. For a free one the creator can change it. */
export function WhoCanJoin({ tier, onChanged }: { tier: CreatorTier; onChanged: () => Promise<void> }) {
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  if (tier.is_platform_default) return <span className="cc-sub">—</span>;
  if (tier.price_cents > 0) return <>Whoever pays</>;

  const closed = tier.needs_approval === true;
  async function change() {
    setBusy(true);
    setError('');
    try {
      await setTierNeedsApproval(tier.id, !closed);
      setAsking(false);
      await onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Could not change it');
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <div>{closed ? 'People I let in' : 'Anybody'}</div>
      <button className="btn btn-sm" aria-label={`Change who can join ${tier.name}`} onClick={() => setAsking(true)}>
        Change
      </button>
      <ConfirmDialog
        open={asking}
        title={closed ? `Open “${tier.name}” to anybody?` : `Let people into “${tier.name}” yourself?`}
        body={
          closed
            ? 'Whoever joins then sees everything you have made for it so far, recordings too. It shows up in search, and members have a badge in the chat.'
            : 'New people ask first, and you say yes or no. Others do not see who is in, and what you make for it is not in search. Whoever has it now keeps it; you can take people out under My Subscribers.'
        }
        confirmLabel={closed ? 'Open to anybody' : 'Let people in myself'}
        tone={closed ? 'danger' : 'default'}
        busy={busy}
        error={error || null}
        onConfirm={() => void change()}
        onCancel={() => {
          setAsking(false);
          setError('');
        }}
      />
    </>
  );
}
