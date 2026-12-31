import { useCallback, useEffect, useState, type FormEvent } from 'react';
import { CreatorApiError, getMyWebPage, putMyWebPage, type WebPage } from '../api/CreatorApiClient';

type Phase = 'loading' | 'unavailable' | 'failed' | 'ready';

export const WEB_PAGE_COPY = {
  title: 'Web page',
  loadFailed: 'Could not load your web page.',
  saveFailed: 'Could not save. Your web page has not changed.',
  unavailable: 'This server cannot show a web page yet.',
};

/**
 * The page a creator names for themselves, on Profile. A card of its own: it needs neither
 * payments nor a creator profile, and without them the rest of that page does not load.
 */
export function WebPageCard() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [page, setPage] = useState<WebPage | null>(null);
  const [typed, setTyped] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');

  const show = (saved: WebPage | null) => {
    setPage(saved);
    setTyped(saved?.url ?? '');
  };

  const load = useCallback(async () => {
    setPhase('loading');
    try {
      show(await getMyWebPage());
      setPhase('ready');
    } catch (e) {
      setPhase(e instanceof CreatorApiError && e.status === 404 ? 'unavailable' : 'failed');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function save(address: string) {
    setSaving(true);
    setError('');
    setMessage('');
    try {
      const saved = await putMyWebPage(address);
      show(saved);
      setMessage(saved ? `Saved. The link reads ${saved.site}.` : 'Removed.');
    } catch (e) {
      // What is wrong with an address, the server says in words for people.
      const why = e instanceof CreatorApiError && e.status === 400 && e.serverMessage ? e.message : '';
      setError(why ? `Not saved: ${why}.` : WEB_PAGE_COPY.saveFailed);
    } finally {
      setSaving(false);
    }
  }

  function onSave(e: FormEvent) {
    e.preventDefault();
    const address = typed.trim();
    void save(address === '' || address.includes('://') ? address : `https://${address}`);
  }

  return (
    <section className="card cc-card web-page-card" aria-labelledby="web-page-title">
      <h2 id="web-page-title" className="section-title cc-card-title">
        {WEB_PAGE_COPY.title}
      </h2>
      <p className="cc-desc">
        Your own page, on whatever site it is. Apps that know this field show the name of the site as a link in
        your profile.
      </p>

      {phase === 'loading' && <div className="loading">Loading…</div>}
      {phase === 'unavailable' && <div role="status">{WEB_PAGE_COPY.unavailable}</div>}
      {phase === 'failed' && (
        <div className="cc-row">
          <span role="alert" className="cc-error">
            {WEB_PAGE_COPY.loadFailed}
          </span>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {phase === 'ready' && (
        <form onSubmit={onSave}>
          <input
            className="input"
            type="text"
            inputMode="url"
            autoComplete="url"
            autoCapitalize="none"
            spellCheck={false}
            aria-labelledby="web-page-title"
            aria-describedby="web-page-status"
            placeholder="https://nova.example"
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
            disabled={saving}
          />
          <div className="cc-row">
            <button className="btn btn-primary" type="submit" disabled={saving}>
              {saving ? 'Saving…' : 'Save'}
            </button>
            {page && (
              <button type="button" className="btn btn-ghost" onClick={() => void save('')} disabled={saving}>
                Remove
              </button>
            )}
          </div>
          <div id="web-page-status" aria-live="polite" className="cc-status">
            {message && <span>{message}</span>}
            {error && (
              <span role="alert" className="cc-error">
                {error}
              </span>
            )}
          </div>
        </form>
      )}
    </section>
  );
}
