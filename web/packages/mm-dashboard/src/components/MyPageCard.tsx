import { useCallback, useEffect, useState, type FormEvent } from 'react';
import { CreatorApiError, getMyPage, putMyPage, type MyPage } from '../api/CreatorApiClient';

type Phase = 'loading' | 'unavailable' | 'failed' | 'ready';

export const MY_PAGE_COPY = {
  title: 'My page',
  shown: 'Show my page to everybody',
  watch: 'Let people watch there without an account',
  about: 'A few words about you',
  loadFailed: 'Could not load your page.',
  saveFailed: 'Could not save. Nothing has changed.',
  unavailable: 'This server has no pages for creators yet.',
};
const MAX_ABOUT = 300;

/** A creator's own page on this server, on Profile: whether it is there, and what it says. */
export function MyPageCard() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [page, setPage] = useState<MyPage | null>(null);
  const [about, setAbout] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');

  const load = useCallback(async () => {
    setPhase('loading');
    try {
      const got = await getMyPage();
      setPage(got);
      setAbout(got.about);
      setPhase('ready');
    } catch (e) {
      setPhase(e instanceof CreatorApiError && e.status === 404 ? 'unavailable' : 'failed');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function save(change: Parameters<typeof putMyPage>[0], done: string) {
    setSaving(true);
    setError('');
    setMessage('');
    try {
      const saved = await putMyPage(change);
      setPage(saved);
      if (change.about !== undefined) setAbout(saved.about);
      setMessage(done);
    } catch (e) {
      const why = e instanceof CreatorApiError && [400, 403].includes(e.status) && e.serverMessage ? e.message : '';
      setError(why ? `Not saved: ${why}.` : MY_PAGE_COPY.saveFailed);
    } finally {
      setSaving(false);
    }
  }

  async function copy(address: string) {
    setError('');
    try {
      await navigator.clipboard.writeText(address);
      setMessage('Copied.');
    } catch {
      setMessage('Your browser does not allow copying here.');
    }
  }

  return (
    <section className="card cc-card my-page-card" aria-labelledby="my-page-title">
      <h2 id="my-page-title" className="section-title cc-card-title">
        {MY_PAGE_COPY.title}
      </h2>

      {phase === 'loading' && <div className="loading">Loading…</div>}
      {phase === 'unavailable' && <div role="status">{MY_PAGE_COPY.unavailable}</div>}
      {phase === 'failed' && (
        <div className="cc-row">
          <span role="alert" className="cc-error">
            {MY_PAGE_COPY.loadFailed}
          </span>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {phase === 'ready' && page && (
        <form
          onSubmit={(e: FormEvent) => {
            e.preventDefault();
            void save({ about: about.trim() }, 'Saved.');
          }}
        >
          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={page.shown}
              disabled={saving}
              onChange={(e) =>
                void save(
                  { shown: e.target.checked },
                  e.target.checked ? 'Everybody can open your page now.' : 'Nobody can open your page any more.',
                )
              }
            />
            <span>{MY_PAGE_COPY.shown}</span>
          </label>
          <p className="cc-desc">
            It has your name, picture and tiers, what is live, and your last recording. Broadcasts and recordings are
            only from public channels and only when they are in search. With a Lightning address, people can support
            you there.
          </p>
          {page.address && (
            <div className="cc-row my-page-address">
              <code>{page.address.replace(/^https?:\/\//, '')}</code>
              <button type="button" className="btn btn-ghost btn-sm" onClick={() => void copy(page.address ?? '')}>
                Copy
              </button>
              {page.shown && (
                <a className="btn btn-ghost btn-sm" href={page.address} target="_blank" rel="noopener noreferrer">
                  Open
                </a>
              )}
            </div>
          )}

          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={page.watch_links}
              disabled={saving || !page.shown}
              onChange={(e) =>
                void save(
                  { watch_links: e.target.checked },
                  e.target.checked
                    ? 'Whoever opens your page can watch what you have shared.'
                    : 'Your page says what is live, and people watch it in the app.',
                )
              }
            />
            <span>{MY_PAGE_COPY.watch}</span>
          </label>
          <p className="cc-desc">
            Only what you have shared with a link for everybody, for as long as that link is good. Mind that such a
            link is then open to everybody, not only to those you have sent it to.
          </p>

          <label htmlFor="my-page-about">{MY_PAGE_COPY.about}</label>
          <textarea
            id="my-page-about"
            className="input"
            rows={3}
            maxLength={MAX_ABOUT}
            value={about}
            onChange={(e) => setAbout(e.target.value)}
            disabled={saving}
          />
          <div className="cc-row">
            <button className="btn btn-primary" type="submit" disabled={saving || about.trim() === page.about}>
              {saving ? 'Saving…' : 'Save'}
            </button>
          </div>
          <div aria-live="polite" className="cc-status">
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
