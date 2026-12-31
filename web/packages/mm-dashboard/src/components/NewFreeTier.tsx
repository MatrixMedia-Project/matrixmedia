import { useState, type FormEvent } from 'react';
import { createFreeTier, type CreatorTier } from '../api/CreatorApiClient';

const LEVELS = [1, 2, 3, 4, 5];

/**
 * Adds a tier that costs nothing. It needs no Stripe account, so it is here for every creator;
 * tiers for money are made in the apps.
 */
export function NewFreeTier({ tiers, onAdded }: { tiers: CreatorTier[]; onAdded: () => Promise<void> }) {
  const taken = new Set(tiers.filter((t) => !t.is_platform_default).map((t) => t.tier_level));
  const open = LEVELS.filter((level) => !taken.has(level));
  const [level, setLevel] = useState<number | null>(null);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  const chosen = level !== null && open.includes(level) ? level : open[0];

  async function onSubmit(e: FormEvent) {
    e.preventDefault();
    if (chosen === undefined) return;
    setSaving(true);
    setError('');
    setMessage('');
    try {
      await createFreeTier({ level: chosen, name: name.trim(), description: description.trim() });
      setMessage(`Added “${name.trim()}”. Everybody can take it, and it opens level ${chosen} and below.`);
      setName('');
      setDescription('');
      await onAdded();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Could not add the tier');
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="card cc-card form-card" aria-labelledby="free-tier-title">
      <h2 id="free-tier-title" className="section-title cc-card-title">
        Add a free tier
      </h2>
      <p className="cc-desc">
        Costs nothing, for you and for others, and needs no Stripe account. Whoever takes it sees everything you
        make for its level and the levels below. Anybody can take it, so it keeps nobody out.
      </p>
      {chosen === undefined ? (
        <div role="status">All five levels have a tier.</div>
      ) : (
        <form onSubmit={(e) => void onSubmit(e)}>
          <label htmlFor="free-tier-name">Name</label>
          <input
            id="free-tier-name"
            className="input"
            required
            maxLength={50}
            value={name}
            onChange={(e) => setName(e.target.value)}
            disabled={saving}
          />
          <label htmlFor="free-tier-description">What it is for</label>
          <input
            id="free-tier-description"
            className="input"
            maxLength={500}
            value={description}
            onChange={(e) => setDescription(e.target.value)}
            disabled={saving}
          />
          <label htmlFor="free-tier-level">Level</label>
          <select
            id="free-tier-level"
            className="input"
            value={chosen}
            onChange={(e) => setLevel(Number(e.target.value))}
            disabled={saving}
          >
            {open.map((l) => (
              <option key={l} value={l}>
                {l}
              </option>
            ))}
          </select>
          <div className="cc-row">
            <button className="btn btn-primary" type="submit" disabled={saving || name.trim() === ''}>
              {saving ? 'Adding…' : 'Add free tier'}
            </button>
          </div>
        </form>
      )}
      <div aria-live="polite" className="cc-status">
        {message && <span>{message}</span>}
        {error && (
          <span role="alert" className="cc-error">
            {error}
          </span>
        )}
      </div>
    </section>
  );
}
