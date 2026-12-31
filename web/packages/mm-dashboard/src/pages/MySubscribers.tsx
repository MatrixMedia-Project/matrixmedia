import { useCallback, useEffect, useState } from 'react';
import { listMySubscribers, removeFreeSubscriber, type CreatorSubscriber } from '../api/CreatorApiClient';
import { PageHeader } from '../components/PageHeader';
import { DataTable } from '../components/studio/DataTable';
import { StatusPill } from '../components/studio/StatusPill';
import { ConfirmDialog } from '../ui/ConfirmDialog';

function formatPrice(cents: number, currency: string): string {
  if (cents === 0) return 'Free';
  const symbol = currency.toLowerCase() === 'usd' ? '$' : currency;
  return `${symbol}${(cents / 100).toFixed(2)}/mo`;
}

function fmtTime(iso: string): string {
  return iso ? new Date(iso).toLocaleString() : '—';
}

export function MySubscribers() {
  const [subs, setSubs] = useState<CreatorSubscriber[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');

  const [leaving, setLeaving] = useState<CreatorSubscriber | null>(null);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState('');

  const load = useCallback(async () => {
    try {
      setSubs(await listMySubscribers());
      setError('');
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Failed to load');
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function takeOut(s: CreatorSubscriber) {
    setBusy(true);
    setRefused('');
    try {
      await removeFreeSubscriber(s.id);
      setLeaving(null);
      await load();
    } catch (e) {
      setRefused(e instanceof Error ? e.message : 'Could not take them out');
    } finally {
      setBusy(false);
    }
  }

  if (loading) return <div className="card">Loading…</div>;

  return (
    <div>
      <PageHeader
        title="My Subscribers"
        description="People currently or formerly subscribed to one of your tiers."
      />

      {error && (
        <div className="card" style={{ color: 'var(--mm-color-error)', marginBottom: 'var(--mm-space-md)' }}>
          {error}
        </div>
      )}

      <DataTable
        columns={['Subscriber', 'Tier', 'Price', 'Status', 'Period end', 'Started', 'Action']}
        emptyTitle="No subscribers yet"
      >
        {subs.map((s) => (
          <tr key={s.id}>
            <td title={s.subscriber_user_id} className="truncate">
              {s.subscriber_user_id}
            </td>
            <td>
              {s.tier_name} (L{s.tier_level})
            </td>
            <td>{formatPrice(s.price_cents, s.currency)}</td>
            <td><StatusPill status={s.status} /></td>
            <td>{s.price_cents === 0 ? '—' : fmtTime(s.current_period_end)}</td>
            <td>{fmtTime(s.created_at)}</td>
            <td>
              {s.price_cents === 0 && s.status === 'active' ? (
                <button
                  className="btn btn-sm btn-ghost"
                  aria-label={`Take ${s.subscriber_user_id} out`}
                  onClick={() => setLeaving(s)}
                >
                  Take out
                </button>
              ) : (
                <span className="cc-sub">—</span>
              )}
            </td>
          </tr>
        ))}
      </DataTable>
      <ConfirmDialog
        open={leaving !== null}
        title={leaving ? `Take ${leaving.subscriber_user_id} out of “${leaving.tier_name}”?` : ''}
        body="They no longer see what is only for this tier. A tier that is open to anybody they can join again; to keep them out of it, block them."
        confirmLabel="Take out"
        tone="danger"
        busy={busy}
        error={refused || null}
        onConfirm={() => {
          if (leaving) void takeOut(leaving);
        }}
        onCancel={() => {
          setLeaving(null);
          setRefused('');
        }}
      />
    </div>
  );
}
