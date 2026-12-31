import { useCallback, useEffect, useRef, useState } from 'react';
import { useParams } from 'react-router-dom';
import {
  ask,
  getCreatorPage,
  getMine,
  getTermsUrl,
  getTiers,
  join,
  leave,
  report,
  signedInAs,
  signOut,
  takeBack,
  type CreatorPageData,
  type Mine,
  type ShownItem,
  type Tier,
} from '../api/creatorPage';
import { ApiError } from '../api/ViewerApiClient';
import { AskSheet } from '../components/creator/AskSheet';
import { ChangeSheet } from '../components/creator/ChangeSheet';
import { said } from '../components/creator/Sheet';
import { SignInSheet } from '../components/creator/SignInSheet';
import { SupportSheet } from '../components/creator/SupportSheet';
import { isPaid, standing, Tiers } from '../components/creator/Tiers';
import '../styles/creator-page.css';

/** What a visitor wanted before signing in. Nothing happens by the sign-in alone. */
type Wish = { kind: 'join' | 'ask'; tier: Tier } | { kind: 'report' } | null;
type Open = 'sign-in' | 'support' | 'ask' | 'change' | 'report' | null;

const NOTHING: Mine = { member: null, elsewhere: [], asked: [] };
const isSignedOut = (e: unknown) => e instanceof ApiError && e.status === 401;

/** `40 minutes`, `1 hour 12 minutes`. */
export function span(secs: number): string {
  const minutes = Math.max(1, Math.round(secs / 60));
  const part = (n: number, word: string) => (n ? [`${n} ${word}${n === 1 ? '' : 's'}`] : []);
  return [...part(Math.floor(minutes / 60), 'hour'), ...part(minutes % 60, 'minute')].join(' ');
}

/** For whom something is, in the words of the page. */
export function forWhom(item: ShownItem, tiers: Tier[]): string {
  if (item.tier_level) {
    const level = item.tier_level;
    const lowest = tiers.filter((t) => t.tier_level >= level).sort((a, b) => a.tier_level - b.tier_level)[0];
    return lowest ? `For “${lowest.name}”.` : 'For people with a tier.';
  }
  return item.channel ? `For everybody in “${item.channel}”.` : 'For everybody in the channel.';
}

function day(secs: number): string {
  const then = new Date(secs * 1000);
  const isThisYear = then.getFullYear() === new Date().getFullYear();
  return then.toLocaleDateString('en-GB', { day: 'numeric', month: 'long', ...(isThisYear ? {} : { year: 'numeric' }) });
}

/** The page of a creator, for everybody: who they are, what is on, who may see what. */
export function CreatorPage() {
  const { name = '' } = useParams<{ name: string }>();
  const [page, setPage] = useState<CreatorPageData | null>(null);
  const [phase, setPhase] = useState<'loading' | 'missing' | 'failed' | 'ready'>('loading');
  const [tiers, setTiers] = useState<Tier[]>([]);
  const [terms, setTerms] = useState<string | null>(null);
  const [me, setMe] = useState(signedInAs);
  /** `null`: not read yet, or it could not be read. */
  const [mine, setMine] = useState<Mine | null>(() => (signedInAs() ? null : NOTHING));
  const [isUnread, setUnread] = useState(false);
  const [open, setOpen] = useState<Open>(null);
  const [wish, setWish] = useState<Wish>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [problem, setProblem] = useState('');

  const load = useCallback(async () => {
    setPhase('loading');
    try {
      const found = await getCreatorPage(name);
      if (!found) return setPhase('missing');
      const [all, link] = await Promise.all([getTiers(found.user_id), getTermsUrl()]);
      setPage(found);
      setTiers(all);
      setTerms(link);
      setPhase('ready');
    } catch {
      setPhase('failed');
    }
  }, [name]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    if (page) document.title = page.name;
  }, [page]);

  /** Only the answer to the last question counts, and only for who is still signed in. */
  const question = useRef(0);
  const loadMine = useCallback(async (): Promise<Mine | null> => {
    const asked = ++question.current;
    const who = signedInAs();
    const settle = (now: Mine | null, unread = false) => {
      if (asked === question.current) {
        setMe(signedInAs());
        setMine(now);
        setUnread(unread);
      }
      return now;
    };
    if (!who || !page) return settle(who ? null : NOTHING);
    try {
      const now = await getMine(page.user_id, tiers);
      return settle(signedInAs() === who ? now : NOTHING);
    } catch (e) {
      return isSignedOut(e) ? settle(NOTHING) : settle(null, true);
    }
  }, [page, tiers]);

  useEffect(() => {
    void loadMine();
  }, [loadMine]);

  if (phase !== 'ready' || !page) {
    return (
      <main className="cp cp--empty">
        {phase === 'loading' && <p className="cp-quiet">Loading…</p>}
        {phase === 'missing' && (
          <>
            <h1>There is no such page</h1>
            <p className="cp-quiet">Look at the address again. Whoever has a page here can also switch it off.</p>
          </>
        )}
        {phase === 'failed' && (
          <>
            <h1>The page did not load</h1>
            <button type="button" className="cp-button" onClick={() => void load()}>
              Try again
            </button>
          </>
        )}
      </main>
    );
  }

  const isOwn = me === page.user_id;
  const say = (done: string, wrong = '') => {
    setMessage(done);
    setProblem(wrong);
  };
  const close = () => {
    setOpen(null);
    setWish(null);
  };

  /** Does something, says so, and then reads how things are: a step that worked stays one that worked. */
  async function change(what: () => Promise<string | null | void>, done: (now: Mine | null) => string) {
    setBusy(true);
    say('');
    try {
      const payAt = await what();
      if (payAt) return window.location.assign(payAt);
      say(done(await loadMine()));
    } catch (e) {
      await loadMine();
      say('', said(e));
    } finally {
      setBusy(false);
    }
  }

  /** For the sheets with words: whoever is signed out meanwhile signs in, and comes back to the same. */
  async function sendAs(next: NonNullable<Wish>, what: () => Promise<unknown>, done: string) {
    try {
      await what();
    } catch (e) {
      if (!isSignedOut(e)) throw e;
      void loadMine();
      setWish(next);
      return setOpen('sign-in');
    }
    close();
    say(done);
    if (next.kind !== 'report') void loadMine();
  }

  function want(next: NonNullable<Wish>) {
    setWish(next);
    setOpen(!me ? 'sign-in' : next.kind === 'join' ? null : next.kind);
  }

  /** After the sign-in: what somebody wanted may be theirs already, and nothing happens by itself. */
  async function onIn(userId: string) {
    const wanted = wish;
    setMe(userId);
    setMine(null);
    close();
    say('');
    const now = await loadMine();
    if (!wanted) return;
    if (wanted.kind === 'report') return setOpen('report');
    const { tier } = wanted;
    const { kind } = standing(tier, now, userId === page?.user_id);
    if (kind === 'ask') {
      setWish(wanted);
      setOpen('ask');
    } else if (kind === 'join' || kind === 'buy') say(`You are signed in. Now you can join “${tier.name}”.`);
    else if (kind === 'in' || kind === 'below') say(`You are signed in, and “${tier.name}” is open to you already.`);
    else if (kind === 'waiting') say(`You are signed in. You have asked for “${tier.name}” already.`);
  }

  const onJoin = (tier: Tier) => {
    if (!me) return want({ kind: 'join', tier });
    const member = mine?.member ?? null;
    // There is no payment page between two paid tiers.
    if (member && isPaid(member) && open !== 'change') {
      setWish({ kind: 'join', tier });
      return setOpen('change');
    }
    close();
    void change(() => join(tier, member), () => `You are in “${tier.name}”. In the app it is open now.`);
  };
  const allFree = tiers.every((t) => t.price_cents === 0);
  const { live, recording } = page;

  return (
    <main className="cp">
      <header className="cp-bar">
        <span className="cp-quiet">{page.server}</span>
        {me ? (
          <span className="cp-me">
            <span className="cp-quiet">{me}</span>
            <button
              type="button"
              className="cp-link"
              onClick={() => {
                signOut();
                say('');
                void loadMine();
              }}
            >
              Sign out
            </button>
          </span>
        ) : (
          <button type="button" className="cp-link" onClick={() => setOpen('sign-in')}>
            Sign in
          </button>
        )}
      </header>

      <div className="cp-main">
        <section className="cp-who">
          <Face page={page} />
          <div>
            <h1>{page.name}</h1>
            <p className="cp-quiet">{page.user_id}</p>
          </div>
          {(page.about || page.web_page) && (
            <p className="cp-about">
              {page.about}{' '}
              {page.web_page && (
                <a href={page.web_page.url} rel="noopener noreferrer nofollow">
                  {page.web_page.site}
                </a>
              )}
            </p>
          )}
        </section>

        <section>
          {live ? (
            <>
              <Screen page={page} item={live} isLive />
              <h2 className="cp-title">{live.title ?? 'Live now'}</h2>
              <p className="cp-quiet">
                {forWhom(live, tiers)} Began {span(Date.now() / 1000 - live.started_at)} ago.
                {!live.watch && ' Watch it in the MatrixMedia app.'}
              </p>
            </>
          ) : (
            <p className="cp-quiet cp-off">{page.name} is not live now.</p>
          )}
        </section>

        <section className="cp-side">
          {(tiers.length > 0 || !!mine?.elsewhere.length) && (
            <>
              <h2>Who may see what</h2>
              <Tiers
                tiers={tiers}
                mine={mine}
                isOwn={isOwn}
                busy={busy}
                onJoin={onJoin}
                onAsk={(tier) => want({ kind: 'ask', tier })}
                onTakeBack={(tier) => void change(() => takeBack(tier).then(() => null), () => 'You do not ask any more.')}
                onLeave={(member) =>
                  void change(
                    () => leave(member).then(() => null),
                    (now) => {
                      const still = now
                        ? [now.member, ...now.elsewhere].some((m) => m?.id === member.id)
                        : isPaid(member) && member.status === 'active';
                      return still ? 'It ends with the time you have paid for.' : `You have left “${member.tier_name ?? 'it'}”.`;
                    },
                  )
                }
              />
              {isUnread && (
                <p role="alert" className="cp-problem">
                  What you have here could not be read.{' '}
                  <button type="button" className="cp-link" onClick={() => void loadMine()}>
                    Try again
                  </button>
                </p>
              )}
              <p className="cp-quiet cp-note">
                {allFree
                  ? 'All of them are free. Leave whenever you like, here or in the app.'
                  : `What costs something is paid to ${page.name}. Leave whenever you like, here or in the app.`}
              </p>
            </>
          )}
          <p role="status" className="cp-done">
            {message}
          </p>
          {problem && (
            <p role="alert" className="cp-problem">
              {problem}
            </p>
          )}
          {page.support && (
            <>
              <h2>Support {page.name}</h2>
              <p className="cp-quiet cp-note">Your money goes straight to {page.name}. It is a gift and opens nothing.</p>
              <button type="button" className="cp-button cp-button--gift cp-button--wide" onClick={() => setOpen('support')}>
                Support {page.name}
              </button>
            </>
          )}
        </section>

        {recording && (
          <section>
            <h2>Last recording</h2>
            <div className="cp-recording">
              <Screen page={page} item={recording} />
              <div>
                <h3>{recording.title ?? 'A broadcast'}</h3>
                <p className="cp-quiet">
                  {day(recording.started_at)}
                  {recording.duration_secs ? `, ${span(recording.duration_secs)}` : ''}. {forWhom(recording, tiers)}
                </p>
              </div>
            </div>
          </section>
        )}
      </div>

      <footer className="cp-foot cp-quiet">
        <span>
          Page of {page.name} on {page.server}.
        </span>
        {terms && <a href={terms}>Terms</a>}
        {!isOwn && (
          <button type="button" className="cp-link" onClick={() => want({ kind: 'report' })}>
            Report this page
          </button>
        )}
      </footer>

      {open === 'sign-in' && (
        <SignInSheet
          creator={page.name}
          server={page.server}
          onClose={close}
          onIn={(userId) => void onIn(userId)}
        />
      )}
      {open === 'change' && wish?.kind === 'join' && mine?.member && (
        <ChangeSheet tier={wish.tier} member={mine.member} onClose={close} onYes={() => onJoin(wish.tier)} />
      )}
      {open === 'ask' && wish?.kind === 'ask' && (
        <AskSheet
          title={`Ask to join “${wish.tier.name}”`}
          text={`${page.name} decides whom to let in. You hear of it when the answer is yes.`}
          label="A few words, if you like"
          button="Ask to join"
          maxLength={200}
          onClose={close}
          onSend={(words) => sendAs(wish, () => ask(wish.tier, words), `${page.name} sees that you ask.`)}
        />
      )}
      {open === 'report' && (
        <AskSheet
          title="Report this page"
          text={`The people who run ${page.server} read it. ${page.name} is not told.`}
          label="What is wrong here?"
          button="Send"
          isRequired
          maxLength={500}
          onClose={close}
          onSend={(words) =>
            sendAs({ kind: 'report' }, () => report(page.user_id, words), 'Thank you. Your report is on its way.')
          }
        />
      )}
      {open === 'support' && page.support && (
        <SupportSheet name={name} creator={page.name} limits={page.support} onClose={close} />
      )}
    </main>
  );
}

/** The picture of the creator, or the first letter of the name. */
function Face({ page }: { page: CreatorPageData }) {
  const [isBroken, setBroken] = useState(false);
  return page.picture && !isBroken ? (
    <img className="cp-face" src={page.picture} alt="" onError={() => setBroken(true)} />
  ) : (
    <span className="cp-face" aria-hidden="true">
      {[...page.name][0]?.toUpperCase()}
    </span>
  );
}

/** Where a broadcast would play: a picture from it, or else the creator's own, out of focus. */
function Screen({ page, item, isLive = false }: { page: CreatorPageData; item: ShownItem; isLive?: boolean }) {
  const [broken, setBroken] = useState<string[]>([]);
  const own = [item.picture].find((src) => src && !broken.includes(src));
  const src = own ?? (page.picture && !broken.includes(page.picture) ? page.picture : null);
  const inside = (
    <>
      {src && (
        <img
          className={own ? undefined : 'cp-screen__far'}
          src={src}
          alt=""
          onError={() => setBroken((all) => [...all, src])}
        />
      )}
      {isLive && <span className="cp-live">Live</span>}
      {item.watch && <span className="cp-watch">Watch</span>}
    </>
  );
  const className = isLive ? 'cp-screen' : 'cp-screen cp-screen--small';
  return item.watch ? (
    <a className={className} href={item.watch} aria-label={`Watch ${item.title ?? 'it'}`}>
      {inside}
    </a>
  ) : (
    <div className={className}>{inside}</div>
  );
}
