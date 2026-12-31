import { act, cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { EmbedPage } from './EmbedPage';
import { WatchPage } from './WatchPage';

/**
 * Whoever has paid gets in, with the real API clients and the answers as the server writes them;
 * only the network and the player are faked. (paidButOutside.test.tsx makes the errors by hand.)
 */

const { lk, network } = vi.hoisted(() => {
  // MMClient takes `fetch` when it is made, which is before any test runs.
  const network = vi.fn<(url: string, init?: RequestInit) => Promise<Response>>();
  globalThis.fetch = ((url: string, init?: RequestInit) => network(url, init)) as typeof fetch;
  const lk = {
    connected: false, reconnecting: false, lost: null, comeBack: vi.fn(), e2eeEnabled: false, analyserNode: null, room: null,
    videoElement: null as HTMLVideoElement | null, isScreenShare: false, captionSegments: [], error: null,
    connect: vi.fn(), disconnect: vi.fn(), setVolume: vi.fn(), setMuted: vi.fn(),
  };
  return { lk, network };
});
vi.mock('../hooks/useLiveKitViewer', () => ({ useLiveKitViewer: () => lk }));
vi.mock('../components/VideoPlayer', () => ({ VideoPlayer: () => <div data-testid="player" /> }));
vi.mock('../components/AudioVisualizer', () => ({ AudioVisualizer: () => null }));
vi.mock('../components/StreamHeader', () => ({ StreamHeader: () => null }));
vi.mock('../components/ShareButton', () => ({ ShareButton: () => null }));
vi.mock('../components/TipButton', () => ({ TipButton: () => null }));

const answer = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
const FULL = () => answer(409, { error: 'MM_ROOM_FULL', message: 'room has reached maximum capacity' });
const ENDED = () => answer(410, { error: 'MM_STREAM_ENDED', message: 'stream has ended' });
const IN = () =>
  answer(200, { sfu_url: 'wss://sfu.example', sfu_token: 't', room_name: 'r', participant_identity: 'guest-1' });
const NO_NETWORK = () => {
  throw new TypeError('Failed to fetch');
};

let joins: { access_token?: string }[];
/** What the join answers, one after the other; the last one for ever. */
function serve(...answers: (() => Response)[]) {
  joins = [];
  network.mockImplementation(async (url, init) => {
    if (url.includes('/public-join')) {
      joins.push(JSON.parse(String(init?.body)));
      return answers[Math.min(joins.length, answers.length) - 1]!();
    }
    if (url.includes('/public-view')) {
      return answer(200, {
        id: 's1', title: 'Live', host_user_id: '@host:example.org', status: 'active',
        started_at: '2026-12-30T10:00:00Z', participant_count: 1, paywall_price_sats: 100,
      });
    }
    return answer(200, {});
  });
}
async function pass(ms: number) {
  for (let left = ms; left > 0; left -= 1_000) {
    await act(async () => void (await vi.advanceTimersByTimeAsync(1_000)));
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  window.localStorage.setItem('mm-paywall-token:stream:s1:g1', 'paid');
  lk.connected = false;
  lk.connect.mockReset().mockImplementation(async () => void (lk.connected = true));
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  window.localStorage.clear();
});

describe.each([
  ['WatchPage', WatchPage, '/watch'],
  ['EmbedPage', EmbedPage, '/embed'],
])('%s, after paying', (_name, Page, base) => {
  const open = () =>
    render(
      <MemoryRouter initialEntries={[`${base}/s1?grant=g1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );

  it('joins with the secret', async () => {
    serve(IN);
    open();
    await pass(2_000);
    expect(joins).toHaveLength(1);
    expect(joins[0]?.access_token).toBe('paid');
    expect(lk.connect).toHaveBeenCalledTimes(1);
  });

  it('waits while every place is taken, also over a lost connection', async () => {
    serve(FULL, NO_NETWORK, FULL, IN);
    open();
    await pass(2_000);
    expect(screen.getByText(/you have paid. all places are taken/i)).toBeDefined();
    await pass(60_000);
    expect(lk.connect).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/you have paid/i)).toBeNull();
  });

  it('does not go on after a refusal that stays', async () => {
    serve(ENDED);
    open();
    await pass(60_000);
    expect(joins).toHaveLength(1);
    expect(screen.getByText(/the broadcast has ended/i)).toBeDefined();
  });

  it('stops waiting when the broadcast ends', async () => {
    serve(FULL, ENDED);
    open();
    await pass(2_000);
    expect(screen.getByText(/all places are taken/i)).toBeDefined();
    await pass(60_000);
    expect(joins).toHaveLength(2);
    expect(screen.getByText(/the broadcast has ended/i)).toBeDefined();
    expect(screen.queryByText(/all places are taken/i)).toBeNull();
  });

  it('goes back to the paywall when the payment does not count any more', async () => {
    serve(() => answer(402, { error: 'MM_PAYMENT_REQUIRED', message: 'payment required' }));
    open();
    await pass(60_000);
    expect(joins).toHaveLength(1);
    expect(screen.getByRole('button', { name: /pay 100 sats/i })).toBeDefined();
    expect(screen.queryByText(/you have paid/i)).toBeNull();
  });
});
