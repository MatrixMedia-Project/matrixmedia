import { useState, type FormEvent } from 'react';
import { createFreeTier, type CreatorTier } from '../api/CreatorApiClient';

const LEVELS = [1, 2, 3, 4, 5];

/**
 * Adds a tier that costs nothing. It needs no Stripe account, so it is here for every creator;
 * tiers for money are made in the apps.
 */
export function NewFreeTier({ tiers, onAdded }: { tiers: CreatorTier[]; onAdded: () => Promise<void> }) {
  const own = tiers.filter((t) => !t.is_platform_default && t.tier_level > 0);
  const [letIn, setLetIn] = useState(false);
  // Whoever has a level has all below it, so tiers people are let into stand above all others.
  const fits = (level: number) =>
    own.every((t) =>
      letIn ? t.needs_approval || t.tier_level < level : !t.needs_approval || t.tier_level > level,
    );
  const taken = new Set(own.map((t) => t.tier_level));
  const open = LEVELS.filter((level) => !taken.has(level) && fits(level));
  const [level, setLevel] = useState<number | null>(null);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  // From the top for people let in, so that there is room for others below them.
  const chosen = level !== null && open.includes(level) ? level : letIn ? open[open.length - 1] : open[0];
  const givenAway = own.filter((t) => t.price_cents > 0 && chosen !== undefined && t.tier_level < chosen);

  async function onSubmit(e: FormEvent) {
    e.preventDefault();
    if (chosen === undefined) return;
    setSaving(true);
    setError('');
    setMessage('');
    try {
      await createFreeTier({
        level: chosen,
        name: name.trim(),
        description: description.trim(),
        needsApproval: letIn,
      });
      setMessage(
        letIn
          ? `Added “${name.trim()}”. Whoever wants in asks you, on this page.`
          : `Added “${name.trim()}”. Everybody can take it, and it opens level ${chosen} and below.`,
      );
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
        Costs nothing, for you and for others, and needs no Stripe account. Whoever has it sees everything you make
        for its level and the levels below.
      </p>
      {taken.size === LEVELS.length ? (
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
          <fieldset className="form-choices">
            <legend>Who can join</legend>
            <label>
              <input type="radio" name="free-tier-who" checked={!letIn} onChange={() => setLetIn(false)} disabled={saving} />
              Anybody, with one tap. It keeps nobody out.
            </label>
            <label>
              <input type="radio" name="free-tier-who" checked={letIn} onChange={() => setLetIn(true)} disabled={saving} />
              People I let in. They ask, and you say yes or no. Others do not see who is in.
            </label>
          </fieldset>
          <label htmlFor="free-tier-level">Level</label>
          <select
            id="free-tier-level"
            className="input"
            value={chosen ?? ''}
            onChange={(e) => setLevel(Number(e.target.value))}
            disabled={saving || chosen === undefined}
          >
            {open.map((l) => (
              <option key={l} value={l}>
                {l}
              </option>
            ))}
          </select>
          {chosen === undefined && (
            <p className="cc-desc" role="status">
              {letIn
                ? 'No level is left above your other tiers. Whoever has a level sees everything below it, so a tier you let people into has to be above all the others.'
                : 'No level is left below the tiers you let people into. Above them, everybody would see what is only for those people.'}
            </p>
          )}
          {givenAway.length > 0 && (
            <p className="cc-desc" role="status">
              Whoever has it gets “{givenAway.map((t) => t.name).join('”, “')}” for nothing, too.
            </p>
          )}
          <div className="cc-row">
            <button
              className="btn btn-primary"
              type="submit"
              disabled={saving || name.trim() === '' || chosen === undefined}
            >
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
