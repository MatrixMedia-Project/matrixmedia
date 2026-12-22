/// <reference types="vite/client" />
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, waitFor, fireEvent } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import contract from '../../../../../contracts/api/generated/mm_api_gen.yaml?raw';
import { RecordingPage } from './RecordingPage';

/**
 * The recording page against the answers mm-core really sends.
 *
 * The page, its hook and `ViewerApiClient` are real; only `fetch` is faked.
 * The contract file holds schemas but no example answers, so the answers
 * below follow `RecordingResponse` in it (optional values are `null`; empty
 * `caption_urls` / `summaries` and an absent `summary` are left out), and the
 * first test pins them to that schema: a renamed field fails here.
 */

const Q = '?exp=1798000000&sig=0a1b2c';
const WEBM = `https://mm.example/_mm/recordings/s1_rec1.webm${Q}`;
const MP4 = `https://mm.example/_mm/recordings/s1_rec1.mp4${Q}`;
const VTT = `https://mm.example/_mm/recordings/s1_rec1.en.vtt${Q}`;

const FREE = {
  id: 's1_rec1',
  stream_id: 's1',
  host_user_id: '@host:example.org',
  media_type: 'video',
  title: 'Launch',
  status: 'ready',
  duration_ms: 2000,
  size_bytes: 4096,
  playback_url: WEBM as string | null,
  mxc_url: null as string | null,
  thumbnail_url: 'https://mm.example/_mm/recordings/s1_rec1.jpg',
  mp4_url: MP4 as string | null,
  caption_urls: { en: VTT } as Record<string, string> | undefined,
  created_at: '2026-12-01T10:00:00+00:00',
  min_tier_level: null as number | null,
  paywall_price_sats: null as number | null,
};
const PAID = { ...FREE, paywall_price_sats: 250 };
/** `withhold_url`: priced and not paid. */
const WITHHELD = {
  ...PAID,
  playback_url: null,
  mxc_url: null,
  mp4_url: null,
  caption_urls: undefined,
};

/** Names under `properties:` of one schema in the generated contract. */
function schemaFields(name: string): string[] {
  const start = contract.indexOf(`\n    ${name}:\n`);
  const rest = contract.slice(start + 1);
  const end = rest.slice(1).search(/\n {4}\S/);
  const props = rest.slice(0, end + 1).split('\n      properties:\n')[1] ?? '';
  return [...props.matchAll(/^ {8}(\w+):/gm)].map((m) => m[1]!);
}

type Call = { url: string; body: Record<string, unknown> };
let calls: Call[];

/** Answer each API call by its path; `view` gets the posted access token. */
function serve(view: (accessToken: unknown) => unknown) {
  calls = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: { body?: string }) => {
      const body = init?.body ? (JSON.parse(init.body) as Record<string, unknown>) : {};
      calls.push({ url, body });
      let answer: unknown;
      if (url.endsWith('/paywall/invoice')) {
        answer = {
          claim_id: 'c1',
          bolt11: 'lnbc1',
          payment_hash: 'h',
          amount_sats: 250,
          expires_at: '2026-12-01T10:30:00Z',
          is_mock: false,
        };
      } else if (url.endsWith('/paywall/proof')) {
        answer = { claim_id: 'c1', status: 'succeeded', access_token: 'paid-token' };
      } else {
        answer = view(body.access_token);
      }
      return new Response(JSON.stringify(answer), { status: 200 });
    }),
  );
}

function open(query = '?grant=g1') {
  return render(
    <MemoryRouter initialEntries={[`/recording/s1_rec1${query}`]}>
      <Routes>
        <Route path="/recording/:recordingId" element={<RecordingPage />} />
      </Routes>
    </MemoryRouter>,
  );
}

/** The player is on the page and has its file (set just after the first paint). */
const playerReady = (container: HTMLElement) =>
  waitFor(() => expect(container.querySelector('video')?.getAttribute('src')).toBeTruthy());

const payButton = () => screen.queryByRole('button', { name: /^Pay / });

beforeEach(() => {
  window.localStorage.clear();
  HTMLMediaElement.prototype.pause = vi.fn();
  HTMLMediaElement.prototype.load = vi.fn();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe('RecordingPage', () => {
  it('is tested with fields the contract has', () => {
    const fields = schemaFields('RecordingResponse');
    expect(fields).toContain('playback_url');
    for (const key of Object.keys(FREE)) expect(fields).toContain(key);
  });

  it('plays the MP4 and passes every signed link on unchanged', async () => {
    serve(() => FREE);
    const { container } = open();
    await playerReady(container);

    expect(container.querySelector('video')!.getAttribute('src')).toBe(MP4);
    expect(container.querySelector('track')!.getAttribute('src')).toBe(VTT);
    expect(screen.getByText('Download').getAttribute('href')).toBe(MP4);
    expect(payButton()).toBeNull();
  });

  it('falls back to playback_url while there is no MP4', async () => {
    serve(() => ({ ...FREE, mp4_url: null, caption_urls: undefined }));
    const { container } = open();
    await playerReady(container);
    expect(container.querySelector('video')!.getAttribute('src')).toBe(WEBM);
  });

  it('turns an mxc playback_url into a download link', async () => {
    const mxc = 'mxc://example.org/abc';
    serve(() => ({ ...FREE, mp4_url: null, playback_url: mxc, mxc_url: mxc }));
    const { container } = open();
    await playerReady(container);
    expect(container.querySelector('video')!.getAttribute('src')).toBe(
      '/_matrix/client/v1/media/download/example.org/abc',
    );
  });

  it('asks for payment once, then plays', async () => {
    serve((token) => (token === 'paid-token' ? PAID : WITHHELD));
    const { container } = open();
    fireEvent.click(await screen.findByRole('button', { name: /^Pay 250 sats/ }));
    fireEvent.change(await screen.findByPlaceholderText(/preimage/), {
      target: { value: 'ab'.repeat(32) },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Confirm payment' }));

    await playerReady(container);
    expect(container.querySelector('video')!.getAttribute('src')).toBe(MP4);
    expect(payButton()).toBeNull();
    expect(calls.filter((c) => c.url.endsWith('/paywall/invoice'))).toHaveLength(1);
  });

  it('never asks someone who paid to pay again when the answer has no file', async () => {
    window.localStorage.setItem('mm-paywall-token:recording:s1_rec1:g1', 'paid-token');
    let ready = false;
    serve(() => (ready ? PAID : WITHHELD));
    const { container } = open();

    expect(await screen.findByText(/already paid/i)).toBeTruthy();
    expect(payButton()).toBeNull();
    // The token is the only proof of payment: it must survive.
    expect(window.localStorage.getItem('mm-paywall-token:recording:s1_rec1:g1')).toBe(
      'paid-token',
    );

    ready = true;
    fireEvent.click(screen.getByRole('button', { name: 'Check again' }));
    await playerReady(container);
  });

  it('fetches the links again, once, when the file cannot be loaded', async () => {
    const renewed = MP4.replace('exp=1798000000', 'exp=1798050000');
    let views = 0;
    serve(() => (++views === 1 ? FREE : { ...FREE, mp4_url: renewed }));
    const { container } = open();
    await playerReady(container);
    const video = container.querySelector('video')!;
    Object.defineProperty(video, 'currentTime', { value: 42, writable: true });

    // The links in hand have expired (they are signed for a limited time).
    fireEvent.error(video);
    await waitFor(() => expect(video.getAttribute('src')).toBe(renewed));
    video.currentTime = 0;
    fireEvent.loadedMetadata(video);
    expect(video.currentTime).toBe(42);
    expect(screen.queryByText('Failed to load recording')).toBeNull();

    // A file that is really broken must not be asked for in a loop.
    fireEvent.error(video);
    expect(await screen.findByText('Failed to load recording')).toBeTruthy();
    expect(views).toBe(2);
  });

  it('keeps the page when the links cannot be fetched again', async () => {
    let views = 0;
    serve(() => FREE);
    const answer = vi.mocked(fetch).getMockImplementation()!;
    vi.mocked(fetch).mockImplementation(async (url, init) =>
      ++views === 1 ? answer(url, init) : new Response('{}', { status: 404 }),
    );
    const { container } = open();
    await playerReady(container);
    fireEvent.error(container.querySelector('video')!);
    await waitFor(() => expect(views).toBe(2));
    expect(await screen.findByText('Failed to load recording')).toBeTruthy();
    expect(screen.queryByText('Recording not found')).toBeNull();
  });

  it('says that a recording is for subscribers', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('{"error":"MM_CONTENT_GATED"}', { status: 402 })),
    );
    open();
    expect(await screen.findByText('This recording is for subscribers.')).toBeTruthy();
    expect(payButton()).toBeNull();
  });

  it('says so too when the answer names a tier and has no link', async () => {
    serve(() => ({ ...WITHHELD, paywall_price_sats: null, min_tier_level: 1 }));
    open();
    expect(await screen.findByText('This recording is for subscribers.')).toBeTruthy();
    expect(payButton()).toBeNull();
  });

  it('shows a recording without title or length', async () => {
    serve(() => ({ ...FREE, title: null, duration_ms: null }));
    open();
    expect(await screen.findByText('(untitled recording)')).toBeTruthy();
    expect(screen.queryByText(/NaN|^0s$/)).toBeNull();
  });
});
