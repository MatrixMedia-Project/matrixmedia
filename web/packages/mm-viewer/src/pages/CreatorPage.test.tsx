import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { signOut } from '../api/creatorPage';
import { forWhom, span } from '../components/creator/words';
import { CreatorPage } from './CreatorPage';

const NOVA = {
  user_id: '@nova:mm.example',
  server: 'mm.example',
  name: 'Nova Lindqvist',
  about: 'Northern lights from my roof.',
  web_page: { url: 'https://nova.example/', site: 'nova.example' },
  picture: null,
  live: null,
  recording: null,
  support: null,
};
const item = {
  title: 'Clear sky until midnight',
  channel: 'Tromsø nights',
  started_at: Date.now() / 1000 - 40 * 60,
  duration_secs: null,
  tier_level: null,
  picture: null,
  watch: null,
};
const tier = (id: string, name: string, tier_level: number, more = {}) => ({
  id, name, description: null, tier_level, price_cents: 0, currency: 'usd', needs_approval: false, ...more,
});
const WATCH = tier('t1', 'Night watch', 1);
const FAMILY = tier('t5', 'Family', 5, { needs_approval: true });
const PAID = tier('t3', 'Rooftop', 3, { price_cents: 500 });
const member = (t: { id: string; tier_level: number; price_cents: number }, more = {}) => ({
  id: 's1', creator_user_id: NOVA.user_id, tier_id: t.id, tier_name: 'Its name', tier_level: t.tier_level,
  status: 'active', price_cents: t.price_cents, cancel_at_period_end: false, current_period_end: null, ...more,
});

type Answer = { status?: number; body?: unknown } | (() => { status?: number; body?: unknown });
/** What the server answers, and what it was asked. */
let answers: Record<string, Answer>;
let asked: { what: string; body: unknown; token: string | null }[];

const KEY = { mm_token: 'mm-1', refresh_token: 'r-1', user_id: '@tom:mm.example', expires_in: 900 };
const page = (more = {}) => ({ body: { ...NOVA, ...more } });

beforeEach(() => {
  sessionStorage.clear();
  signOut();
  asked = [];
  answers = {
    'GET /creators/nova/page': page(),
    'GET /creators/%40nova%3Amm.example/tiers': { body: { tiers: [] } },
    'GET /legal': { body: { creator_terms_url: null, subscriber_terms_url: 'https://mm.example/terms' } },
    'GET /subscriptions': { body: { subscriptions: [] } },
    'GET /me/tier-requests': { body: { requests: [] } },
    'POST /auth/password': { body: KEY },
  };
  vi.stubGlobal('fetch', async (url: string, init: RequestInit = {}) => {
    const what = `${init.method ?? 'GET'} ${url.replace('/_mm/client/v1', '')}`;
    const token = (init.headers as Record<string, string>)?.['Authorization'] ?? null;
    asked.push({ what, body: init.body ? JSON.parse(init.body as string) : null, token });
    const answer = answers[what] ?? { status: 404, body: { message: 'not found' } };
    const { status = 200, body = null } = typeof answer === 'function' ? answer() : answer;
    return new Response(status === 204 ? null : JSON.stringify(body), { status });
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const tiers = (...all: unknown[]) => (answers['GET /creators/%40nova%3Amm.example/tiers'] = { body: { tiers: all } });
const button = (name: string | RegExp) => screen.getByRole('button', { name });
const press = (name: string | RegExp) => fireEvent.click(button(name));
const type = (label: string | RegExp, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
const times = (what: string) => asked.filter((a) => a.what === what);

async function show() {
  render(
    <MemoryRouter initialEntries={['/creator/nova']}>
      <Routes>
        <Route path="/creator/:name" element={<CreatorPage />} />
      </Routes>
    </MemoryRouter>,
  );
  await waitFor(() => expect(screen.queryByText('Loading…')).toBeNull());
}

async function signInAsTom() {
  type('Matrix name', ' tom ');
  type('Password', 'secret');
  fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Sign in' }));
}

async function showSignedIn() {
  sessionStorage.setItem('mm.creator-page.key', JSON.stringify(KEY));
  await show();
  await waitFor(() => expect(screen.getByText('@tom:mm.example')).toBeTruthy());
}

describe('the page of a creator', () => {
  it('says who it is, without a sign-in', async () => {
    await show();
    expect(screen.getByRole('heading', { level: 1 }).textContent).toBe('Nova Lindqvist');
    expect(screen.getByRole('link', { name: 'nova.example' }).getAttribute('href')).toBe('https://nova.example/');
    expect(screen.getByRole('link', { name: 'Terms' }).getAttribute('href')).toBe('https://mm.example/terms');
    expect(screen.getByText('Nova Lindqvist is not live now.')).toBeTruthy();
    expect(screen.queryByText('Who may see what')).toBeNull();
    expect(screen.queryByText(/^Support/)).toBeNull();
    expect(asked.every((a) => a.token === null)).toBe(true);
    await waitFor(() => expect(document.title).toBe('Nova Lindqvist'));
  });

  it('has one answer for every page that is not there', async () => {
    answers['GET /creators/nova/page'] = { status: 404, body: { message: 'x' } };
    await show();
    expect(screen.getByText('There is no such page')).toBeTruthy();
  });

  it('offers to try again when it did not load', async () => {
    answers['GET /creators/nova/page'] = { status: 502, body: null };
    await show();
    answers['GET /creators/nova/page'] = page();
    press('Try again');
    await waitFor(() => expect(screen.getByRole('heading', { level: 1 }).textContent).toBe('Nova Lindqvist'));
  });

  it('plays only what a stranger may watch, and says for whom the rest is', async () => {
    tiers(WATCH, PAID);
    answers['GET /creators/nova/page'] = page({
      live: { ...item, watch: '/_mm/viewer/watch/s1?grant=g1' },
      recording: { ...item, title: 'Green over the harbour', tier_level: 2, duration_secs: 72 * 60 },
    });
    await show();
    expect(screen.getByRole('link', { name: 'Watch Clear sky until midnight' }).getAttribute('href')).toBe(
      '/_mm/viewer/watch/s1?grant=g1',
    );
    expect(screen.getByText('For everybody in “Tromsø nights”. Began 40 minutes ago.')).toBeTruthy();
    expect(screen.queryByRole('link', { name: /Green over/ })).toBeNull();
    expect(screen.getByText(/1 hour 12 minutes\. For “Rooftop”\./)).toBeTruthy();
  });

  it('says where to watch what has no link', async () => {
    answers['GET /creators/nova/page'] = page({ live: item });
    await show();
    expect(screen.getByText(/Watch it in the MatrixMedia app\./)).toBeTruthy();
  });
});

describe('joining', () => {
  it('asks who somebody is, and joins only when they tap again', async () => {
    tiers(WATCH, FAMILY);
    await show();
    press('Join: Night watch');
    expect(screen.getByRole('dialog', { name: 'Who are you?' })).toBeTruthy();
    await signInAsTom();
    await waitFor(() => expect(screen.getByText('You are signed in. Now you can join “Night watch”.')).toBeTruthy());
    expect(times('POST /auth/password')[0]?.body).toEqual({ name: 'tom', password: 'secret' });
    expect(times('POST /subscriptions')).toHaveLength(0);

    answers['POST /subscriptions'] = () => {
      answers['GET /subscriptions'] = { body: { subscriptions: [member(WATCH)] } };
      return { body: { subscription_id: 's1', checkout_url: null } };
    };
    press('Join: Night watch');
    await waitFor(() => expect(screen.getByText('You are in “Night watch”. In the app it is open now.')).toBeTruthy());
    expect(times('POST /subscriptions')).toEqual([
      { what: 'POST /subscriptions', body: { tier_id: 't1' }, token: 'Bearer mm-1' },
    ]);
    expect(screen.getByText('You are in.')).toBeTruthy();
    expect(button('Leave: Night watch')).toBeTruthy();
  });

  it('says what is wrong with a sign-in, and forgets the password', async () => {
    tiers(WATCH);
    answers['POST /auth/password'] = { status: 401, body: { message: 'Invalid username or password' } };
    await show();
    press('Sign in');
    await signInAsTom();
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('Invalid username or password'));
    expect((screen.getByLabelText('Password') as HTMLInputElement).value).toBe('');
    press('My account is on another server');
    expect(screen.getByText(/Do not type the password of another server here/)).toBeTruthy();
  });

  it('asks to be let in with a few words, and takes it back', async () => {
    tiers(WATCH, FAMILY);
    await showSignedIn();
    await waitFor(() => expect(button('Ask to join: Family')).toBeTruthy());
    press('Ask to join: Family');
    type('A few words, if you like', ' We met at the show ');
    answers['POST /tiers/t5/request'] = () => {
      answers['GET /me/tier-requests'] = { body: { requests: [{ tier_id: 't5' }] } };
      return { body: { waiting: true } };
    };
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Ask to join' }));
    await waitFor(() => expect(screen.getByText('Waiting for an answer.')).toBeTruthy());
    expect(times('POST /tiers/t5/request')[0]?.body).toEqual({ note: 'We met at the show' });

    answers['DELETE /tiers/t5/request'] = () => {
      answers['GET /me/tier-requests'] = { body: { requests: [] } };
      return { status: 204 };
    };
    press('Take back: Family');
    await waitFor(() => expect(button('Ask to join: Family')).toBeTruthy());
  });

  it('shows what somebody has, and lets them leave', async () => {
    tiers(WATCH, tier('t2', 'Neighbours', 2), FAMILY, PAID);
    answers['GET /subscriptions'] = {
      body: { subscriptions: [member(PAID, { id: 'old', status: 'cancelled' }), member(tier('t2', '', 2), { tier_name: 'Neighbours' })] },
    };
    answers['DELETE /subscriptions/s1'] = () => {
      answers['GET /subscriptions'] = { body: { subscriptions: [] } };
      return { status: 204 };
    };
    await showSignedIn();
    await waitFor(() => expect(button('Leave: Neighbours')).toBeTruthy());
    expect(screen.getByText('Open to you')).toBeTruthy();
    expect(screen.getByText('Leave the tier you have first.')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Rooftop/ })).toBeNull();
    press('Leave: Neighbours');
    await waitFor(() => expect(screen.getByText('You have left “Neighbours”.')).toBeTruthy());
    expect(button('Join: Neighbours')).toBeTruthy();
    expect(button('$5 a month: Rooftop')).toBeTruthy();
  });

  it('goes from one free tier to another without leaving', async () => {
    tiers(WATCH, tier('t2', 'Neighbours', 2));
    answers['GET /subscriptions'] = { body: { subscriptions: [member(WATCH)] } };
    answers['POST /subscriptions/s1/change-tier'] = { body: {} };
    await showSignedIn();
    await waitFor(() => expect(button('Leave: Night watch')).toBeTruthy());
    press('Join: Neighbours');
    await waitFor(() => expect(times('POST /subscriptions/s1/change-tier')[0]?.body).toEqual({ tier_id: 't2' }));
    expect(times('POST /subscriptions')).toHaveLength(0);
  });

  it('renews a key that has run out, and signs out when that is not possible', async () => {
    tiers(WATCH);
    let isOver = true;
    answers['GET /subscriptions'] = () =>
      isOver ? { status: 401, body: { message: 'expired' } } : { body: { subscriptions: [member(WATCH)] } };
    answers['POST /auth/refresh'] = () => {
      isOver = false;
      return { body: { ...KEY, mm_token: 'mm-2', refresh_token: 'r-2' } };
    };
    await showSignedIn();
    await waitFor(() => expect(screen.getByText('You are in.')).toBeTruthy());
    expect(times('GET /subscriptions').map((a) => a.token)).toEqual(['Bearer mm-1', 'Bearer mm-2']);

    answers['DELETE /subscriptions/s1'] = { status: 401, body: { message: 'expired' } };
    answers['POST /auth/refresh'] = { status: 401, body: { message: 'expired' } };
    press('Leave: Night watch');
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('You are signed out. Sign in again.'));
    expect(button('Sign in')).toBeTruthy();
    expect(sessionStorage.length).toBe(0);
  });

  it('forgets everything with "Sign out"', async () => {
    tiers(WATCH);
    answers['GET /subscriptions'] = { body: { subscriptions: [member(WATCH)] } };
    await showSignedIn();
    await waitFor(() => expect(screen.getByText('You are in.')).toBeTruthy());
    press('Sign out');
    await waitFor(() => expect(button('Join: Night watch')).toBeTruthy());
    expect(sessionStorage.length).toBe(0);
  });

  it('offers a creator nothing on their own page', async () => {
    tiers(WATCH, FAMILY);
    sessionStorage.setItem('mm.creator-page.key', JSON.stringify({ ...KEY, user_id: NOVA.user_id }));
    await show();
    expect(screen.getByText('Night watch')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Join|Ask|Report/ })).toBeNull();
  });

  it('offers nothing while it does not know what somebody has', async () => {
    tiers(WATCH, PAID);
    answers['GET /me/tier-requests'] = { status: 500, body: null };
    await showSignedIn();
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/^What you have here could not be read/));
    expect(screen.getByText('Night watch')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /: (Night watch|Rooftop)$/ })).toBeNull();
    answers['GET /me/tier-requests'] = { body: { requests: [] } };
    press('Try again');
    await waitFor(() => expect(button('Join: Night watch')).toBeTruthy());
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('says that a step worked also when nothing can be read after it', async () => {
    tiers(WATCH, FAMILY);
    await showSignedIn();
    await waitFor(() => expect(button('Join: Night watch')).toBeTruthy());
    const breaks = () => {
      answers['GET /subscriptions'] = { status: 500, body: null };
      return { body: { checkout_url: null } };
    };
    answers['POST /subscriptions'] = breaks;
    press('Join: Night watch');
    await waitFor(() => expect(screen.getByText('You are in “Night watch”. In the app it is open now.')).toBeTruthy());
    expect(screen.getByRole('alert').textContent).toMatch(/could not be read/);

    answers['GET /subscriptions'] = { body: { subscriptions: [] } };
    press('Try again');
    await waitFor(() => expect(button('Ask to join: Family')).toBeTruthy());
    answers['POST /tiers/t5/request'] = breaks;
    press('Ask to join: Family');
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Ask to join' }));
    await waitFor(() => expect(screen.getByText('Nova Lindqvist sees that you ask.')).toBeTruthy());
  });

  it('tells a member who signs in again that it is theirs already', async () => {
    tiers(WATCH, FAMILY);
    answers['GET /subscriptions'] = { body: { subscriptions: [member(FAMILY)] } };
    await show();
    press('Ask to join: Family');
    await signInAsTom();
    await waitFor(() =>
      expect(screen.getByText('You are signed in, and “Family” is open to you already.')).toBeTruthy(),
    );
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(button('Leave: Family')).toBeTruthy();
  });

  it('opens the sheet for asking after the sign-in', async () => {
    tiers(WATCH, FAMILY);
    await show();
    press('Ask to join: Family');
    await signInAsTom();
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'Ask to join “Family”' })).toBeTruthy());
  });

  it('lets somebody sign in again whose key ran out in a sheet', async () => {
    tiers(FAMILY);
    await showSignedIn();
    await waitFor(() => expect(button('Ask to join: Family')).toBeTruthy());
    press('Ask to join: Family');
    answers['POST /tiers/t5/request'] = { status: 401, body: { message: 'expired' } };
    answers['POST /auth/refresh'] = { status: 401, body: { message: 'expired' } };
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Ask to join' }));
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'Who are you?' })).toBeTruthy());
    expect(screen.queryByText('@tom:mm.example')).toBeNull();
    await signInAsTom();
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'Ask to join “Family”' })).toBeTruthy());
  });

  it('stays signed out when a key is renewed too late', async () => {
    tiers(WATCH);
    answers['GET /subscriptions'] = { status: 401, body: { message: 'expired' } };
    answers['GET /me/tier-requests'] = { status: 401, body: { message: 'expired' } };
    let answer: (r: Response) => void = () => undefined;
    const real = globalThis.fetch;
    vi.stubGlobal('fetch', (url: string, init?: RequestInit) =>
      url.endsWith('/auth/refresh') ? new Promise<Response>((done) => (answer = done)) : real(url, init),
    );
    await showSignedIn();
    await waitFor(() => expect(times('GET /subscriptions')).toHaveLength(1));
    press('Sign out');
    answer(new Response(JSON.stringify({ ...KEY, mm_token: 'mm-2' }), { status: 200 }));
    await waitFor(() => expect(button('Join: Night watch')).toBeTruthy());
    await new Promise((r) => setTimeout(r, 20));
    expect(sessionStorage.length).toBe(0);
    expect(button('Sign in')).toBeTruthy();
    expect(times('GET /subscriptions')).toHaveLength(1);
  });

  it('shows a tier that is not offered any more, and lets somebody leave it', async () => {
    tiers(WATCH);
    const old = member(PAID, { id: 'old', tier_id: 'gone', tier_name: 'Old\u202E friends' });
    const other = member(WATCH, { id: 'x', creator_user_id: '@else:mm.example' });
    answers['GET /subscriptions'] = { body: { subscriptions: [other, old] } };
    answers['DELETE /subscriptions/old'] = () => {
      answers['GET /subscriptions'] = {
        body: { subscriptions: [{ ...old, cancel_at_period_end: true, current_period_end: '2027-01-20T12:00:00Z' }] },
      };
      return { body: {} };
    };
    await showSignedIn();
    await waitFor(() => expect(button('Leave: Old friends')).toBeTruthy());
    press('Leave: Old friends');
    await waitFor(() => expect(screen.getByText('It ends with the time you have paid for.')).toBeTruthy());
    expect(screen.getByText(/^You are in until /)).toBeTruthy();
    expect(screen.queryByRole('button', { name: /^Leave/ })).toBeNull();
  });

  it('asks before the price changes for somebody who pays', async () => {
    tiers(PAID, tier('t4', 'Summit', 4, { price_cents: 2000 }));
    answers['GET /subscriptions'] = { body: { subscriptions: [member(PAID)] } };
    answers['POST /subscriptions/s1/change-tier'] = { body: {} };
    await showSignedIn();
    await waitFor(() => expect(button('$20 a month: Summit')).toBeTruthy());
    press('$20 a month: Summit');
    expect(screen.getByRole('dialog', { name: 'Change to “Summit”?' }).textContent).toMatch(/\$20 a month instead of \$5/);
    press('Leave it as it is');
    expect(times('POST /subscriptions/s1/change-tier')).toHaveLength(0);
    press('$20 a month: Summit');
    press('Change for $20 a month');
    await waitFor(() => expect(times('POST /subscriptions/s1/change-tier')).toHaveLength(1));
  });
});

describe('support', () => {
  // 10,200 sats: 102 micro-bitcoin.
  const INVOICE = 'lntb102u1qqqqqqq';
  beforeEach(() => {
    answers['GET /creators/nova/page'] = page({ support: { min_cents: 100, max_cents: 50000 } });
  });

  it('needs no account, and passes on the invoice of the wallet', async () => {
    answers['POST /creators/nova/support'] = {
      body: { invoice: INVOICE, amount_cents: 500, amount_sats: 10200 },
    };
    await show();
    press('Support Nova Lindqvist');
    type('A few words, if you like', 'Thank you!');
    press('Support with $5');
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'Pay with your Lightning wallet' })).toBeTruthy());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('dialog')));
    expect(times('POST /creators/nova/support')).toEqual([
      { what: 'POST /creators/nova/support', body: { amount_cents: 500, message: 'Thank you!' }, token: null },
    ]);
    expect(screen.getByRole('link', { name: 'Open my wallet' }).getAttribute('href')).toBe(`lightning:${INVOICE}`);
    expect(screen.getByText(/^\$5, 10,200 sats/)).toBeTruthy();
    expect(screen.getByRole('img', { name: /code for your wallet/ })).toBeTruthy();
  });

  it('does not show an invoice over another sum', async () => {
    answers['POST /creators/nova/support'] = {
      body: { invoice: INVOICE, amount_cents: 500, amount_sats: 1020 },
    };
    await show();
    press('Support Nova Lindqvist');
    press('$20');
    press('Support with $20');
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/invoice is wrong/));
    expect(screen.queryByRole('link', { name: 'Open my wallet' })).toBeNull();
  });

  it('says what the wallet says', async () => {
    answers['POST /creators/nova/support'] = { status: 402, body: { message: 'this Lightning Address did not answer correctly' } };
    await show();
    press('Support Nova Lindqvist');
    press('Support with $5');
    await waitFor(() =>
      expect(screen.getByRole('alert').textContent).toBe('this Lightning Address did not answer correctly'),
    );
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).toBeNull();
  });
});

describe('reporting', () => {
  it('needs a sign-in and a reason', async () => {
    await show();
    press('Report this page');
    await signInAsTom();
    await waitFor(() => expect(screen.getByRole('dialog', { name: 'Report this page' })).toBeTruthy());
    type('What is wrong here?', 'Not Nova');
    answers['POST /moderation/report'] = { body: { ok: true } };
    press('Send');
    await waitFor(() => expect(screen.getByText('Thank you. Your report is on its way.')).toBeTruthy());
    expect(times('POST /moderation/report')[0]?.body).toEqual({
      target_type: 'user', target_id: '@nova:mm.example', reason: 'Not Nova',
    });
  });
});

describe('words', () => {
  it('counts time as people say it', () => {
    expect([0, 60, 119, 3600, 4320, 7260].map(span)).toEqual([
      '1 minute', '1 minute', '2 minutes', '1 hour', '1 hour 12 minutes', '2 hours 1 minute',
    ]);
  });

  it('names the lowest tier that opens something', () => {
    const all = [FAMILY, PAID, WATCH];
    const of = (tier_level: number | null) => forWhom({ ...item, tier_level }, all);
    expect([of(null), of(1), of(2), of(5), of(9)]).toEqual([
      'For everybody in “Tromsø nights”.', 'For “Night watch”.', 'For “Rooftop”.', 'For “Family”.', 'For people with a tier.',
    ]);
  });
});
