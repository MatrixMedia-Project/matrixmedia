import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { CreatorFrame } from './CreatorFrame';

const THERE = '/_mm/viewer/creator/nova';
const NOVA = {
  user_id: '@nova:mm.example', server: 'mm.example', name: 'Nova Lindqvist', about: 'Northern lights.',
  web_page: { url: 'https://nova.example/', site: 'nova.example' }, picture: '/p.png', live: null, recording: null, support: null,
};
const item = {
  title: 'Clear sky until midnight', channel: 'Tromsø nights', started_at: Date.now() / 1000 - 40 * 60,
  duration_secs: null, tier_level: null, picture: null, watch: null,
};
const tier = (id: string, name: string, tier_level: number, more = {}) => ({
  id, name, description: null, tier_level, price_cents: 0, currency: 'usd', needs_approval: false, ...more,
});

let answers: Record<string, { status: number; body: unknown }>;
let asked: { what: string; token: string | null }[];
const page = (change = {}) => (answers['GET /creators/nova/page'] = { status: 200, body: { ...NOVA, ...change } });
const tiers = (...all: unknown[]) =>
  (answers['GET /creators/%40nova%3Amm.example/tiers'] = { status: 200, body: { tiers: all } });

beforeEach(() => {
  answers = {};
  asked = [];
  page();
  tiers();
  vi.stubGlobal('fetch', async (url: string, init: RequestInit = {}) => {
    const what = `${init.method ?? 'GET'} ${url.replace('/_mm/client/v1', '')}`;
    asked.push({ what, token: (init.headers as Record<string, string>)?.['Authorization'] ?? null });
    const { status, body } = answers[what] ?? { status: 404, body: { message: 'not found' } };
    return new Response(JSON.stringify(body), { status });
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  delete document.documentElement.dataset.theme;
  window.history.replaceState(null, '', '/');
});

async function show() {
  render(<CreatorFrame name="nova" />);
  await waitFor(() => expect(screen.queryByText('Loading…')).toBeNull());
}
const link = (name: string) => screen.getByRole('link', { name });

describe('the frame of a creator', () => {
  it('shows what is live and who may see what, and every button opens the page', async () => {
    page({ live: item, recording: { ...item, title: 'An older one' }, support: { min_cents: 100, max_cents: 5000 } });
    tiers(
      tier('t1', 'Night watch', 1, { description: 'For people who stay up late.' }),
      tier('t2', 'Rooftop', 2, { price_cents: 500 }),
      tier('t5', 'Family', 5, { needs_approval: true }),
    );
    await show();
    expect(screen.getByText('Clear sky until midnight')).toBeTruthy();
    expect(screen.getByText(/^For everybody in “Tromsø nights”\. Began 40 minutes ago\./)).toBeTruthy();
    expect(screen.queryByText('An older one')).toBeNull();
    expect(screen.getByText('For people who stay up late.')).toBeTruthy();
    const all = screen.getAllByRole('link');
    expect(all.map((a) => a.getAttribute('aria-label') ?? a.textContent)).toEqual([
      'Join: Night watch', '$5 a month: Rooftop', 'Ask to join: Family', 'Support Nova Lindqvist',
    ]);
    for (const a of all) {
      expect([a.getAttribute('href'), a.getAttribute('target'), a.getAttribute('rel')]).toEqual([THERE, '_blank', 'noopener']);
    }
    expect(screen.queryByRole('button')).toBeNull();
    expect(screen.getByText(`Every button opens ${window.location.host}`)).toBeTruthy();
  });

  it('plays nothing itself: "Watch" opens what a stranger may watch', async () => {
    page({ live: { ...item, watch: '/_mm/viewer/watch/s1?grant=g1' } });
    await show();
    const watch = link('Watch Clear sky until midnight');
    expect([watch.getAttribute('href'), watch.getAttribute('target')]).toEqual(['/_mm/viewer/watch/s1?grant=g1', '_blank']);
    expect(screen.queryByText(/Watch it in the MatrixMedia app/)).toBeNull();
  });

  it('shows the last recording while nobody is live', async () => {
    page({ recording: { ...item, title: 'Green over the harbour', duration_secs: 72 * 60, tier_level: 1 } });
    tiers(tier('t1', 'Night watch', 1));
    await show();
    expect(screen.getByText('Nova Lindqvist is not live now.')).toBeTruthy();
    expect(screen.getByText('Green over the harbour')).toBeTruthy();
    expect(screen.getByText(/, 1 hour 12 minutes\. For “Night watch”\. Watch it in the MatrixMedia app\./)).toBeTruthy();
  });

  it('leads to the page also when there is nothing else', async () => {
    await show();
    expect(link('Open the page of Nova Lindqvist').getAttribute('href')).toBe(THERE);
  });

  it('says the same for a page that is off and for nobody', async () => {
    answers['GET /creators/nova/page'] = { status: 404, body: { message: 'x' } };
    await show();
    expect(document.body.textContent).toBe('There is nothing to see here at the moment.');
  });

  it('can try again', async () => {
    answers['GET /creators/nova/page'] = { status: 502, body: null };
    await show();
    page();
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(screen.getByText('Nova Lindqvist is not live now.')).toBeTruthy());
  });

  it('asks as a stranger, and never looks into the store of the browser', async () => {
    sessionStorage.setItem('mm.creator-page.key', JSON.stringify({ mm_token: 'x', refresh_token: 'y', user_id: '@tom:mm.example' }));
    const forbidden = () => {
      throw new DOMException('forbidden in a foreign page', 'SecurityError');
    };
    const looks = [vi.spyOn(window, 'sessionStorage', 'get'), vi.spyOn(window, 'localStorage', 'get')];
    looks.forEach((look) => look.mockImplementation(forbidden));
    tiers(tier('t1', 'Night watch', 1));
    await show();
    expect(link('Join: Night watch')).toBeTruthy();
    expect(looks.map((look) => look.mock.calls.length)).toEqual([0, 0]);
    expect(asked).toEqual([
      { what: 'GET /creators/nova/page', token: null },
      { what: 'GET /creators/%40nova%3Amm.example/tiers', token: null },
    ]);
  });

  it('is dark, or light when the site asks for it', async () => {
    await show();
    expect(document.documentElement.dataset.theme).toBeUndefined();
    cleanup();
    window.history.replaceState(null, '', '/_mm/viewer/frame/nova?light');
    await show();
    expect(document.documentElement.dataset.theme).toBe('light');
  });
});
