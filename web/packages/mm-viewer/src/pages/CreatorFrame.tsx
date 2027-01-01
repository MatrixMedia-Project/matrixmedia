import { useCallback, useEffect, useLayoutEffect, useState } from 'react';
import { getCreatorPage, getTiers, type CreatorPageData, type Tier } from '../api/creatorPage';
import { Screen } from '../components/creator/Screen';
import { NOTHING, standing } from '../components/creator/Tiers';
import { day, forWhom, span } from '../components/creator/words';
import '../styles/creator-page.css';

/** What a stranger is offered. The page says the rest. */
function offer(tier: Tier): string {
  const now = standing(tier, NOTHING, false);
  return now.kind === 'buy' ? now.label : now.kind === 'ask' ? 'Ask to join' : 'Join';
}

/**
 * What a creator puts into a website of their own. It only shows, and every button opens a page
 * of this server in a new tab. Nobody signs in here and no click does anything by itself, so a
 * site that hides the frame under something else gains nothing. It never looks into the store of
 * the browser: inside the page of somebody else, even looking can be forbidden.
 */
export function CreatorFrame({ name }: { name: string }) {
  const [page, setPage] = useState<CreatorPageData | null>(null);
  const [tiers, setTiers] = useState<Tier[]>([]);
  const [phase, setPhase] = useState<'loading' | 'missing' | 'failed' | 'ready'>('loading');

  const load = useCallback(async () => {
    setPhase('loading');
    try {
      const found = await getCreatorPage(name);
      if (!found) return setPhase('missing');
      setTiers(await getTiers(found.user_id));
      setPage(found);
      setPhase('ready');
    } catch {
      setPhase('failed');
    }
  }, [name]);

  // Dark, or light for sites that are.
  useLayoutEffect(() => {
    if (new URLSearchParams(window.location.search).has('light')) document.documentElement.dataset.theme = 'light';
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  if (phase !== 'ready' || !page) {
    return (
      <main className="cp cp-frame">
        {phase === 'loading' && <p className="cp-quiet">Loading…</p>}
        {phase === 'missing' && <p className="cp-quiet">There is nothing to see here at the moment.</p>}
        {phase === 'failed' && (
          <p className="cp-quiet">
            This did not load.{' '}
            <button type="button" className="cp-link" onClick={() => void load()}>
              Try again
            </button>
          </p>
        )}
      </main>
    );
  }

  const there = `/_mm/viewer/creator/${encodeURIComponent(name)}`;
  const { live, recording } = page;
  const item = live ?? recording;
  const opens = (label: string, className: string, about?: string) => (
    <a className={className} href={there} target="_blank" rel="noopener" aria-label={about && `${label}: ${about}`}>
      {label}
    </a>
  );

  return (
    <main className="cp cp-frame">
      <h1 className="cp-unseen">{page.name}</h1>
      {!live && <p className="cp-quiet">{page.name} is not live now.</p>}
      {item && (
        <section>
          <Screen page={page} item={item} isLive={!!live} inNewTab />
          <h2 className="cp-title">{item.title ?? (live ? 'Live now' : 'The last recording')}</h2>
          <p className="cp-quiet">
            {!live && `${day(item.started_at)}${item.duration_secs ? `, ${span(item.duration_secs)}` : ''}. `}
            {forWhom(item, tiers)}
            {live && ` Began ${span(Date.now() / 1000 - item.started_at)} ago.`}
            {!item.watch && ' Watch it in the MatrixMedia app.'}
          </p>
        </section>
      )}
      {tiers.length > 0 && (
        <ul className="cp-tiers">
          {tiers.map((tier) => (
            <li key={tier.id} className="cp-tier">
              <div>
                <h3>{tier.name}</h3>
                {tier.description && <p className="cp-quiet">{tier.description}</p>}
              </div>
              {opens(offer(tier), tier.needs_approval ? 'cp-button cp-button--soft' : 'cp-button', tier.name)}
            </li>
          ))}
        </ul>
      )}
      {page.support && opens(`Support ${page.name}`, 'cp-button cp-button--gift cp-button--wide')}
      {!tiers.length && !page.support && opens(`Open the page of ${page.name}`, 'cp-button cp-button--soft cp-button--wide')}
      <p className="cp-quiet">Every button opens {window.location.host}</p>
    </main>
  );
}
