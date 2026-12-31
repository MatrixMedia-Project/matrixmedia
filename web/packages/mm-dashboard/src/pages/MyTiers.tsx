import { useEffect, useState } from 'react';
import {
  listMyTiers,
  adoptPlatformTier,
  updateMyTierBadge,
  getCreatorProfile,
  uploadMyTierBadgeImage,
  BADGE_IMAGE_MAX_BYTES,
  type CreatorTier,
} from '../api/CreatorApiClient';
import { PageHeader } from '../components/PageHeader';
import { DataTable } from '../components/studio/DataTable';
import { StatusPill } from '../components/studio/StatusPill';
import { TermsLinks } from '../components/TermsLinks';
import { NewFreeTier } from '../components/NewFreeTier';
import { PeopleWhoAsk } from '../components/PeopleWhoAsk';
import { WhoCanJoin } from '../components/WhoCanJoin';

function formatPrice(cents: number, currency: string): string {
  if (cents === 0) return 'Free';
  const symbol = currency.toLowerCase() === 'usd' ? '$' : currency;
  return `${symbol}${(cents / 100).toFixed(2)}/mo`;
}

export function platformFeeLabel(feePct: number): string {
  if (feePct <= 0) return 'No platform fee';
  return `Platform fee: ${Number((feePct * 100).toFixed(2))}%`;
}

export function MyTiers() {
  const [tiers, setTiers] = useState<CreatorTier[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [busyId, setBusyId] = useState<string | null>(null);
  const [message, setMessage] = useState('');
  const [feePct, setFeePct] = useState<number | null>(null);
  const [badgeDraft, setBadgeDraft] = useState<Record<string, string>>({});

  async function refresh() {
    try {
      setTiers(await listMyTiers());
      setError('');
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Failed to load tiers');
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    void refresh();
  }, []);

  useEffect(() => {
    let cancelled = false;
    getCreatorProfile()
      .then((p) => {
        if (!cancelled) setFeePct(p.platform_fee_pct);
      })
      .catch(() => {
        /* the fee line is optional (e.g. creator not onboarded yet) */
      });
    return () => {
      cancelled = true;
    };
  }, []);

  async function onAdopt(id: string) {
    setBusyId(id);
    setMessage('');
    try {
      await adoptPlatformTier(id);
      setMessage('Tier adopted. You can now edit it as your own.');
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Adopt failed');
    } finally {
      setBusyId(null);
    }
  }

  async function onUploadBadge(t: CreatorTier, file: File) {
    setMessage('');
    setError('');
    if (file.size > BADGE_IMAGE_MAX_BYTES) {
      setError('The image is larger than 256 KiB.');
      return;
    }
    setBusyId(t.id);
    try {
      await uploadMyTierBadgeImage(t.id, file);
      setMessage('Badge image uploaded.');
      setBadgeDraft((d) => {
        const next = { ...d };
        delete next[t.id];
        return next;
      });
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Badge upload failed');
    } finally {
      setBusyId(null);
    }
  }

  async function onSaveBadge(t: CreatorTier) {
    setBusyId(t.id);
    setMessage('');
    setError('');
    try {
      const url = (badgeDraft[t.id] ?? t.badge_url ?? '').trim();
      await updateMyTierBadge(t.id, url === '' ? '' : url);
      setMessage(url === '' ? 'Badge cleared.' : 'Badge saved.');
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Badge save failed');
    } finally {
      setBusyId(null);
    }
  }

  if (loading) return <div className="card">Loading…</div>;

  return (
    <div>
      <PageHeader
        title="My Tiers"
        description="Subscription tiers offered to your viewers. Platform defaults are shown for any tier level you haven't customized — adopt one to make it editable."
      />
      {feePct !== null && (
        <p className="cc-sub" data-testid="platform-fee">
          {platformFeeLabel(feePct)}
        </p>
      )}
      <TermsLinks show={['creator', 'subscriber']} />

      {error && (
        <div className="card" style={{ color: 'var(--mm-color-error)', marginBottom: 'var(--mm-space-md)' }}>
          {error}
        </div>
      )}
      {message && (
        <div className="card" style={{ marginBottom: 'var(--mm-space-md)' }}>
          {message}
        </div>
      )}

      <PeopleWhoAsk canBeAsked={tiers.some((t) => t.needs_approval)} />

      <DataTable
        columns={['Level', 'Name', 'Price', 'Who can join', 'Badge', 'Source', 'Action']}
        emptyTitle="No tiers"
      >
        {tiers.map((t) => (
          <tr key={t.id}>
            <td>{t.tier_level}</td>
            <td>
              <strong>{t.name}</strong>
              {t.description && (
                <div style={{ color: 'var(--mm-color-text-secondary)', fontSize: '0.85rem' }}>
                  {t.description}
                </div>
              )}
            </td>
            <td>{formatPrice(t.price_cents, t.currency)}</td>
            <td>
              <WhoCanJoin tier={t} onChanged={refresh} />
            </td>
            <td>
              {t.badge_url ? (
                <img src={t.badge_url} alt={`${t.name} badge`} className="tier-badge-img" />
              ) : (
                <span className="cc-sub">—</span>
              )}
              {!t.is_platform_default && (
                <div className="tier-badge-edit">
                  <input
                    type="file"
                    accept="image/png,image/jpeg,image/webp,image/gif"
                    aria-label={`Badge image for ${t.name}`}
                    disabled={busyId === t.id}
                    onChange={(e) => {
                      const f = e.target.files?.[0];
                      e.target.value = '';
                      if (f) void onUploadBadge(t, f);
                    }}
                  />
                  <div className="cc-sub">
                    PNG, JPEG, WebP or GIF, up to 256 KiB and 512×512 pixels.
                  </div>
                  <input
                    aria-label={`Badge URL for ${t.name}`}
                    placeholder="https://…/badge.png"
                    value={badgeDraft[t.id] ?? t.badge_url ?? ''}
                    onChange={(e) =>
                      setBadgeDraft((d) => ({ ...d, [t.id]: e.target.value }))
                    }
                    className="tier-badge-input"
                  />
                  <div className="cc-sub">Only images uploaded here show in the apps.</div>
                  <button
                    className="btn btn-sm"
                    onClick={() => onSaveBadge(t)}
                    disabled={busyId === t.id}
                  >
                    Save
                  </button>
                </div>
              )}
            </td>
            <td>
              {t.is_platform_default ? (
                <StatusPill status="idle" label="Platform default" />
              ) : (
                <StatusPill status="active" label="Yours" />
              )}
            </td>
            <td>
              {t.is_platform_default ? (
                <button
                  className="btn btn-sm btn-primary"
                  onClick={() => onAdopt(t.id)}
                  disabled={busyId === t.id}
                >
                  {busyId === t.id ? 'Adopting…' : 'Adopt'}
                </button>
              ) : (
                <span style={{ color: 'var(--mm-color-text-secondary)' }}>—</span>
              )}
            </td>
          </tr>
        ))}
      </DataTable>
      <NewFreeTier tiers={tiers} onAdded={refresh} />
    </div>
  );
}
