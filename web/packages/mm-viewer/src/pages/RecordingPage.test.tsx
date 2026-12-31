/// <reference types="vite/client" />
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { act, render, screen, cleanup, waitFor, fireEvent } from '@testing-library/react';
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
          payable_for_secs: 600,
          link_ends_at: '2026-12-02T10:00:00Z',
          single_use: false,
          wallet_confirms: true,
          is_mock: false,
        };
      } else if (url.endsWith('/paywall/status')) {
        answer = { claim_id: 'c1', status: 'succeeded' };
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
  vi.useRealTimers();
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
    // The page makes the secret that opens the recording, and gives it with the invoice.
    const secret = () => calls.find((c) => c.url.endsWith('/paywall/invoice'))?.body.access_token;
    serve((token) => (token && token === secret() ? PAID : WITHHELD));
    const { container } = open();
    fireEvent.click(await screen.findByRole('button', { name: /^Pay 250 sats/ }));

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

  describe('when the file cannot be loaded', () => {
    /** Longer than all pauses between the automatic tries. */
    const LONG = 60_000;
    let views: number;

    beforeEach(() => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      views = 0;
    });
    afterEach(() => vi.useRealTimers());

    /** The element forgets its place when it loads again, as in a browser; jsdom has neither. */
    async function openAt(seconds: number, query?: string, duration = NaN) {
      const { container } = open(query);
      await playerReady(container);
      const video = container.querySelector('video')!;
      Object.defineProperty(video, 'currentTime', { value: 0, writable: true });
      Object.defineProperty(video, 'duration', { value: duration });
      video.play = vi.fn(async () => {});
      const loads = vi.fn(() => {
        video.currentTime = 0;
      });
      video.load = loads;
      fireEvent.loadedMetadata(video);
      video.currentTime = seconds;
      return { container, video, loads };
    }
    const wait = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
    const play = () => screen.getByRole('button', { name: 'Play' }) as HTMLButtonElement;
    const retry = () => screen.queryByRole('button', { name: 'Retry' });

    it('fetches the links again and goes on at the same place', async () => {
      const renewed = MP4.replace('exp=1798000000', 'exp=1798050000');
      serve(() => (++views === 1 ? FREE : { ...FREE, mp4_url: renewed }));
      const { video } = await openAt(42);

      // The links in hand have expired (they are signed for a limited time).
      fireEvent.error(video);
      await waitFor(() => expect(video.getAttribute('src')).toBe(renewed));
      fireEvent.loadedMetadata(video);
      expect(video.currentTime).toBe(42);
      expect(play().disabled).toBe(false);
      expect(screen.queryByText(/Failed to load recording/)).toBeNull();
      expect(views).toBe(2);
    });

    it('loads the file again when the fresh link is the same one', async () => {
      // Links made within the same hour are equal.
      serve(() => (++views, FREE));
      const { container, video, loads } = await openAt(42);
      const captions = { language: 'en', mode: 'showing' };
      Object.defineProperty(video, 'textTracks', { value: [captions] });
      fireEvent.timeUpdate(video);
      expect(screen.getByText(/^0:42 \//)).toBeDefined();
      fireEvent.change(screen.getByLabelText('Subtitle language'), { target: { value: '' } });
      expect(captions.mode).toBe('disabled');

      fireEvent.error(video);
      await waitFor(() => expect(loads).toHaveBeenCalled());
      expect(container.querySelector('video')).toBe(video);
      expect(video.getAttribute('src')).toBe(MP4);
      fireEvent.timeUpdate(video);
      expect(screen.getByText(/^0:42 \//)).toBeDefined();
      // Loading may switch captions on or off: the viewer's choice holds.
      captions.mode = 'showing';
      fireEvent.loadedMetadata(video);
      expect(video.currentTime).toBe(42);
      expect(play().disabled).toBe(false);
      expect(container.querySelector('track')!.getAttribute('src')).toBe(VTT);
      expect((screen.getByLabelText('Subtitle language') as HTMLSelectElement).value).toBe('');
      expect(captions.mode).toBe('disabled');
    });

    it('tries a few times with a pause between, then says so and offers Retry', async () => {
      serve(() => (++views, FREE));
      const { video, loads } = await openAt(42);
      fireEvent.error(video);
      await wait(0);
      expect(loads).toHaveBeenCalledTimes(1);
      expect(play().disabled).toBe(true);

      // The next try waits.
      fireEvent.error(video);
      await wait(1_000);
      expect(loads).toHaveBeenCalledTimes(1);
      await wait(1_000);
      expect(loads).toHaveBeenCalledTimes(2);
      expect(retry()).toBeNull();

      fireEvent.error(video);
      await wait(LONG);
      expect(loads).toHaveBeenCalledTimes(3);
      fireEvent.error(video);
      expect(screen.getByRole('alert').textContent).toMatch(/Failed to load recording\..*not available/);
      expect(retry()).not.toBeNull();

      // A file that is really gone is not asked for in a loop.
      await wait(10 * LONG);
      expect(loads).toHaveBeenCalledTimes(3);
      expect(views).toBe(4);

      // It is there again: the place is not lost after all this.
      fireEvent.click(retry()!);
      await wait(0);
      expect(loads).toHaveBeenCalledTimes(4);
      expect(screen.queryByRole('alert')).toBeNull();
      fireEvent.loadedMetadata(video);
      expect(video.currentTime).toBe(42);
      expect(play().disabled).toBe(false);
    });

    it('has new automatic tries after Retry', async () => {
      serve(() => (++views, FREE));
      const { video, loads } = await openAt(42);
      const failUntilItSaysSo = async () => {
        for (let i = 0; i < 10 && !retry(); i++) {
          fireEvent.error(video);
          await wait(LONG);
        }
        expect(retry()).not.toBeNull();
      };
      await failUntilItSaysSo();
      expect(loads).toHaveBeenCalledTimes(3);
      fireEvent.click(retry()!);
      await wait(0);
      await failUntilItSaysSo();
      expect(loads).toHaveBeenCalledTimes(6);
      expect(views).toBe(7);
    });

    it('does not try for ever when the file always breaks at the same place', async () => {
      serve(() => FREE);
      const { video, loads } = await openAt(42);
      for (let i = 0; i < 10; i++) {
        fireEvent.error(video);
        await wait(LONG);
        if (retry()) break;
        fireEvent.loadedMetadata(video);
        fireEvent.timeUpdate(video);
      }
      expect(loads).toHaveBeenCalledTimes(3);
      expect(retry()).not.toBeNull();
    });

    it('has all its tries again once playback went on past the place', async () => {
      serve(() => FREE);
      const { video, loads } = await openAt(42);
      for (let i = 1; i <= 5; i++) {
        fireEvent.error(video);
        await wait(LONG);
        expect(loads).toHaveBeenCalledTimes(i);
        fireEvent.loadedMetadata(video);
        video.currentTime += 6;
        fireEvent.timeUpdate(video);
      }
      expect(video.currentTime).toBe(72);
      expect(retry()).toBeNull();
    });

    describe('again, much later', () => {
      /** An outage at `seconds` that takes all tries: only the last one works. */
      async function openAfterOutage(seconds: number) {
        serve(() => (++views, FREE));
        const opened = await openAt(seconds, undefined, 3600);
        const { video, loads } = opened;
        for (let i = 0; i < 3; i++) {
          fireEvent.error(video);
          await wait(LONG);
        }
        fireEvent.loadedMetadata(video);
        expect(video.currentTime).toBe(seconds);
        expect(play().disabled).toBe(false);
        expect(loads).toHaveBeenCalledTimes(3);
        expect(views).toBe(4);
        return opened;
      }
      /** Fresh links, a new load at the same place, and nothing on the page. */
      async function expectNewTry({ video, loads }: Awaited<ReturnType<typeof openAt>>, at: number) {
        fireEvent.error(video);
        await wait(0);
        expect(screen.queryByRole('alert')).toBeNull();
        expect(views).toBe(5);
        expect(loads).toHaveBeenCalledTimes(4);
        fireEvent.loadedMetadata(video);
        expect(video.currentTime).toBe(at);
      }

      it('has all its tries when the viewer went back and watched on from there', async () => {
        const opened = await openAfterOutage(1800);
        fireEvent.change(screen.getByLabelText('Seek'), { target: { value: '60' } });
        expect(opened.video.currentTime).toBe(60);
        for (opened.video.currentTime = 61; opened.video.currentTime < 1260; opened.video.currentTime += 10) {
          fireEvent.timeUpdate(opened.video);
        }
        await expectNewTry(opened, opened.video.currentTime);
      });

      it('has all its tries when it failed near the end and is watched again', async () => {
        const opened = await openAfterOutage(3597);
        opened.video.currentTime = 3600;
        fireEvent.timeUpdate(opened.video);
        fireEvent.ended(opened.video);
        // Play starts an ended file from the beginning.
        fireEvent.click(play());
        await screen.findByRole('button', { name: 'Pause' });
        opened.video.currentTime = 1200;
        fireEvent.timeUpdate(opened.video);
        await expectNewTry(opened, 1200);
      });

      it('has no new ones from clicks on the picture while it still loads', async () => {
        serve(() => (++views, FREE));
        const { video, loads } = await openAt(42);
        for (let i = 0; i < 10 && !retry(); i++) {
          fireEvent.error(video);
          fireEvent.click(video);
          await wait(LONG);
        }
        expect(retry()).not.toBeNull();
        expect(loads).toHaveBeenCalledTimes(3);
      });
    });

    it('keeps the place when new links come late, while the file plays again', async () => {
      const renewed = MP4.replace('exp=1798000000', 'exp=1798050000');
      serve(() => FREE);
      const { video, loads } = await openAt(42);
      let answer!: (response: Response) => void;
      vi.mocked(fetch).mockReturnValue(new Promise((resolve) => (answer = resolve)));
      fireEvent.error(video);
      await wait(11_000);
      expect(loads).toHaveBeenCalledTimes(1);
      fireEvent.loadedMetadata(video);
      video.currentTime = 50;
      Object.defineProperty(video, 'paused', { value: false });

      await act(async () => answer(new Response(JSON.stringify({ ...FREE, mp4_url: renewed }))));
      await waitFor(() => expect(video.getAttribute('src')).toBe(renewed));
      expect(video.currentTime).toBe(0);
      fireEvent.loadedMetadata(video);
      expect(video.currentTime).toBe(50);
      expect(video.play).toHaveBeenCalledTimes(1);
    });

    it('goes on with the links in hand when the server gives no new ones', async () => {
      // A single-use share link answers only once.
      serve(() => FREE);
      const answer = vi.mocked(fetch).getMockImplementation()!;
      vi.mocked(fetch).mockImplementation(async (url, init) =>
        ++views === 1 ? answer(url, init) : new Response('{}', { status: 404 }),
      );
      const { video, loads } = await openAt(42);
      fireEvent.error(video);
      await wait(0);
      expect(loads).toHaveBeenCalledTimes(1);
      expect(video.getAttribute('src')).toBe(MP4);

      fireEvent.error(video);
      await wait(LONG);
      fireEvent.error(video);
      await wait(LONG);
      fireEvent.error(video);
      expect(screen.getByRole('alert').textContent).toMatch(/no longer available|used up/);
      expect(screen.queryByText('Recording not found')).toBeNull();
    });

    it('does not wait for ever for new links', async () => {
      serve(() => FREE);
      const { video, loads } = await openAt(42);
      vi.mocked(fetch).mockReturnValue(new Promise(() => {}));
      fireEvent.error(video);
      await wait(9_000);
      expect(loads).not.toHaveBeenCalled();
      await wait(2_000);
      expect(loads).toHaveBeenCalledTimes(1);
    });

    it('sends the proof of payment along, and does not ask for money again', async () => {
      window.localStorage.setItem('mm-paywall-token:recording:s1_rec1:g1', 'paid-token');
      serve((token) => (token === 'paid-token' ? PAID : WITHHELD));
      const { video, loads } = await openAt(42);
      fireEvent.error(video);
      await wait(0);
      expect(loads).toHaveBeenCalledTimes(1);
      expect(video.getAttribute('src')).toBe(MP4);
      expect(calls.map((c) => c.body.access_token)).toEqual(['paid-token', 'paid-token']);
      expect(payButton()).toBeNull();
    });

    it('stops trying when the page is left', async () => {
      serve(() => (++views, FREE));
      const { video } = await openAt(42);
      fireEvent.error(video);
      await wait(0);
      fireEvent.error(video);
      cleanup();
      await wait(LONG);
      expect(views).toBe(2);
    });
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

  it('tries again for whoever has paid when the recording cannot be fetched', async () => {
    vi.useFakeTimers();
    const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    const broken = vi.fn(async () => new Response('{}', { status: 503, statusText: 'Service Unavailable' }));
    vi.stubGlobal('fetch', broken);
    open();
    await wait(60_000);
    expect(broken).toHaveBeenCalledTimes(1);
    expect(screen.getByText(/^Error:/)).toBeTruthy();
    cleanup();

    window.localStorage.setItem('mm-paywall-token:recording:s1_rec1:g1', 'paid');
    broken.mockClear();
    open();
    await wait(0);
    expect(screen.getByText(/you have paid. the video does not start at the moment/i)).toBeTruthy();
    await wait(16_000);
    expect(broken).toHaveBeenCalledTimes(2);
    serve(() => FREE);
    await wait(16_000);
    expect(screen.queryByText(/you have paid/i)).toBeNull();
    expect(document.querySelector('video')).not.toBeNull();
  });

  it('says why a link does not work any more to whoever has paid for it', async () => {
    const gone = () => vi.stubGlobal('fetch', vi.fn(async () => new Response('{}', { status: 404 })));
    gone();
    open();
    expect(await screen.findByText(/does not exist/)).toBeTruthy();
    cleanup();
    window.localStorage.setItem('mm-paywall-token:recording:s1_rec1:g1', 'paid');
    open();
    expect(await screen.findByText(/you have paid.*only for one viewing/i)).toBeTruthy();
    expect(screen.queryByText(/does not exist/)).toBeNull();
  });

  it('shows a recording without title or length', async () => {
    serve(() => ({ ...FREE, title: null, duration_ms: null }));
    open();
    expect(await screen.findByText('(untitled recording)')).toBeTruthy();
    expect(screen.queryByText(/NaN|^0s$/)).toBeNull();
  });
});
