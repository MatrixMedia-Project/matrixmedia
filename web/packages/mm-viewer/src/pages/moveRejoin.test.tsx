import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, act, fireEvent, waitFor } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import { MMError, type JoinStreamResponse } from '@matrixmedia/client';
import { WatchPage } from './WatchPage';
import { EmbedPage } from './EmbedPage';
import { mmClient } from '../api/mmClient';

/**
 * mm-switch moves viewers off a node while the stream is still live (a
 * relay is drained, or relay delivery stops): it says
 * `{"type":"move",…}` on the `mm-control` channel and hangs up. The watch
 * and embed pages must then join again by themselves — one fresh join, a
 * new offer to the node that join names — instead of sitting disconnected
 * on a live stream. A real end must still not be rejoined.
 *
 * It also hangs up without a word on whoever may not watch any more. The
 * page then joins once more: the answer says whether they still may, and
 * if not, why.
 *
 * These run the real pages, the real viewer hook and the real SDK viewer
 * (the built `@matrixmedia/client`); only the network edges are faked: the
 * join API, RTCPeerConnection and the offer POST.
 */

// The stream is live for the whole test: the page's own poll stops once a
// stream is active, so nothing but the media connection tells it more.
const live = vi.hoisted(() => ({
  stream: {
    id: 's1',
    title: 'Live',
    hostDisplayName: 'Host',
    hostUserId: '@host:example.org',
    active: true,
    startedAt: null,
    endedAt: null,
    viewerCount: 1,
    paywall_price_sats: null as number | null,
  },
}));

vi.mock('../hooks/useStream', () => ({
  useStream: () => ({
    stream: live.stream,
    loading: false,
    error: null,
    notFound: false,
  }),
}));

/** Whoever has paid asks again after this long. */
vi.mock('../api/paidButOutside', async (original) => ({
  ...(await original<typeof import('../api/paidButOutside')>()),
  JOIN_AGAIN_MS: 40,
}));

vi.mock('../api/mmClient', () => ({
  mmClient: {
    joinStream: vi.fn(),
    publicJoinStream: vi.fn(),
    publicLeaveStream: vi.fn().mockResolvedValue(undefined),
  },
}));

/** Stands in for the guest who pays. */
const paid = vi.hoisted(() => ({ with: null as ((token: string) => void) | null }));
vi.mock('../components/PaywallSheet', () => ({
  PaywallSheet: ({ onPaid }: { onPaid: (token: string) => void }) => {
    paid.with = onPaid;
    return <div className="mm-paywall" />;
  },
}));

// Page chrome that has nothing to do with joining (and needs canvas,
// ResizeObserver or matchMedia, which jsdom lacks).
vi.mock('../components/AudioVisualizer', () => ({ AudioVisualizer: () => null }));
vi.mock('../components/StreamHeader', () => ({ StreamHeader: () => null }));
vi.mock('../components/ShareButton', () => ({ ShareButton: () => null }));
vi.mock('../components/TipButton', () => ({ TipButton: () => null }));

/** The relay the viewer starts on. */
const JOIN_A: JoinStreamResponse = {
  sfuUrl: 'wss://sfu.example',
  sfuToken: 'sfu-token',
  participantId: 'p1',
  switchUrl: 'https://relay-a.example',
  switchSourceId: 'stream-s1',
  switchViewerId: 'viewer-a',
  switchViewerToken: 'token-a',
};
/** What a fresh join answers after the move: the node that has the stream. */
const JOIN_B: JoinStreamResponse = {
  ...JOIN_A,
  switchUrl: 'https://origin.example',
  switchViewerId: 'viewer-b',
  switchViewerToken: 'token-b',
};

/** One viewer connection, with the node's side of the control channel. */
interface NodeConnection {
  video: MediaStream;
  audio: MediaStream;
  closed: boolean;
  /** The node says "move", then hangs up. */
  move(): void;
  /** The node says "ended", then hangs up. */
  end(): void;
  /** The node hangs up without a word. */
  hangUp(): void;
}

interface Offer {
  url: string;
  authorization: string | undefined;
  body: Record<string, unknown>;
}

const connections: NodeConnection[] = [];
const offers: Offer[] = [];
/** What the next offers are answered with; 200 when nothing is said. */
const offerStatuses: (number | undefined)[] = [];
/** The next offer waits for this. */
let holdOffer: Promise<void> | undefined;

function fakeStream(id: string, withAudio: boolean): MediaStream {
  return {
    id,
    getAudioTracks: () => (withAudio ? [{} as MediaStreamTrack] : []),
  } as unknown as MediaStream;
}

/**
 * Stands in for the browser's RTCPeerConnection against an mm-switch node:
 * once answered it opens the control channel and serves the audio and the
 * video stream separately, as the switch does.
 */
class FakePeerConnection {
  iceGatheringState = 'complete';
  connectionState = 'new';
  localDescription: unknown = null;
  ontrack: ((ev: unknown) => void) | null = null;
  onconnectionstatechange: ((ev: unknown) => void) | null = null;
  private readonly channel: {
    onopen: ((ev: Event) => void) | null;
    onmessage: ((ev: MessageEvent) => void) | null;
    onclose: ((ev: Event) => void) | null;
  } = { onopen: null, onmessage: null, onclose: null };
  private readonly node: NodeConnection;

  constructor() {
    const n = connections.length;
    const say = (msg: Record<string, string>) =>
      this.channel.onmessage?.({ data: JSON.stringify(msg) } as MessageEvent);
    const hangUp = () => this.channel.onclose?.(new Event('close'));
    this.node = {
      video: fakeStream(`video-${n}`, false),
      audio: fakeStream(`audio-${n}`, true),
      closed: false,
      move() {
        say({ type: 'move', source: 'stream-s1', reason: 'drain' });
        hangUp();
      },
      end() {
        say({ type: 'ended', source: 'stream-s1' });
        hangUp();
      },
      hangUp,
    };
    connections.push(this.node);
  }

  createDataChannel() {
    return this.channel;
  }
  addTransceiver() {
    return {};
  }
  createOffer() {
    return Promise.resolve({ type: 'offer', sdp: 'o' });
  }
  setLocalDescription(d: unknown) {
    this.localDescription = d;
    return Promise.resolve();
  }
  setRemoteDescription() {
    this.connectionState = 'connected';
    this.onconnectionstatechange?.({});
    this.channel.onopen?.(new Event('open'));
    this.ontrack?.({ track: { kind: 'audio' }, streams: [this.node.audio] });
    const video = Object.assign(new EventTarget(), { kind: 'video', muted: true });
    this.ontrack?.({ track: video, streams: [this.node.video] });
    return Promise.resolve();
  }
  addEventListener() {}
  removeEventListener() {}
  close() {
    this.node.closed = true;
  }
}

beforeEach(() => {
  connections.length = 0;
  offers.length = 0;
  offerStatuses.length = 0;
  holdOffer = undefined;
  live.stream.paywall_price_sats = null;
  window.localStorage.clear();
  vi.mocked(mmClient.joinStream).mockReset();
  vi.mocked(mmClient.publicJoinStream).mockReset();

  vi.stubGlobal('RTCPeerConnection', FakePeerConnection);
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init: { headers: Record<string, string>; body: string }) => {
      offers.push({
        url,
        authorization: init.headers.Authorization,
        body: JSON.parse(init.body) as Record<string, unknown>,
      });
      const status = offerStatuses[offers.length - 1] ?? 200;
      if (offers.length > 1) await holdOffer;
      return {
        ok: status === 200,
        status,
        json: async () => ({ answer: { type: 'answer', sdp: 'a' } }),
      };
    }),
  );
  vi.stubGlobal(
    'AudioContext',
    // A plain function, because an arrow function cannot be called with `new`.
    vi.fn(function () {
      return {
        state: 'running',
        resume: vi.fn().mockResolvedValue(undefined),
        close: vi.fn().mockResolvedValue(undefined),
        createMediaStreamSource: vi.fn(() => ({ connect: vi.fn() })),
        createAnalyser: vi.fn(() => ({ fftSize: 0, smoothingTimeConstant: 0 })),
      };
    }),
  );
  HTMLMediaElement.prototype.play = vi.fn().mockResolvedValue(undefined);
  HTMLMediaElement.prototype.pause = vi.fn();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

/** What the join answers a viewer it refuses. */
const refusal = (status: number, code: string, message: string) =>
  new MMError('unknown', status, message, null, {}, code);
const LINK_REVOKED = refusal(404, 'MM_NOT_FOUND', 'stream not found');

describe.each([
  ['WatchPage', WatchPage, '/watch'],
  ['EmbedPage', EmbedPage, '/embed'],
])('%s when its node lets the viewer go', (_name, Page, base) => {
  function renderPage(query = '') {
    return render(
      <MemoryRouter initialEntries={[`${base}/s1${query}`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
  }

  /** Render, and wait until the first node's picture is on the page. */
  async function watching(query = '') {
    const { container } = renderPage(query);
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[0]?.video),
    );
    return container;
  }

  it('a member rejoins once with a fresh join and plays from the node it names', async () => {
    vi.mocked(mmClient.joinStream)
      .mockResolvedValueOnce(JOIN_A)
      .mockResolvedValue(JOIN_B);
    const container = await watching();
    expect(offers.map((o) => o.url)).toEqual(['https://relay-a.example/api/viewers/offer']);

    await act(async () => {
      connections[0]!.move();
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );

    // Exactly one fresh join through the member API…
    expect(mmClient.joinStream).toHaveBeenCalledTimes(2);
    expect(mmClient.joinStream).toHaveBeenNthCalledWith(2, 's1');
    expect(mmClient.publicJoinStream).not.toHaveBeenCalled();
    // …and one new offer, to the address and with the token that join gave.
    // (Derived from the fixture: a literal bearer string would trip secret
    // redaction.)
    expect(offers.map((o) => o.url)).toEqual([
      'https://relay-a.example/api/viewers/offer',
      'https://origin.example/api/viewers/offer',
    ]);
    expect(offers[1]!.authorization).toBe(`Bearer ${JOIN_B.switchViewerToken}`);
    expect(offers[1]!.body).toEqual({
      id: 'viewer-b',
      offer: { type: 'offer', sdp: 'o' },
      source_id: 'stream-s1',
    });
    // The old node is let go, sound follows the picture, nothing is shown
    // as broken.
    expect(connections[0]!.closed).toBe(true);
    expect(document.body.querySelector('audio')?.srcObject).toBe(connections[1]!.audio);
    expect(container.textContent).not.toMatch(/Could not join|Connection error/);
  });

  it('a share-link viewer rejoins once through the public join, with its grant and paid token', async () => {
    live.stream.paywall_price_sats = 21;
    window.localStorage.setItem('mm-paywall-token:stream:s1:g1', 'paid-token');
    vi.mocked(mmClient.publicJoinStream)
      .mockResolvedValueOnce(JOIN_A)
      .mockResolvedValue(JOIN_B);
    const container = await watching('?grant=g1');

    await act(async () => {
      connections[0]!.move();
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );

    expect(mmClient.publicJoinStream).toHaveBeenCalledTimes(2);
    expect(mmClient.publicJoinStream).toHaveBeenNthCalledWith(2, 's1', 'g1', 'paid-token');
    // The seat on the first node is given back: each join of a guest takes a new one.
    expect(mmClient.publicLeaveStream).toHaveBeenCalledWith('s1', JOIN_A.switchViewerToken);
    expect(mmClient.joinStream).not.toHaveBeenCalled();
    expect(offers).toHaveLength(2);
    expect(offers[1]!.url).toBe('https://origin.example/api/viewers/offer');
    // The fleet viewer proxy admits an anonymous viewer from the body.
    expect(offers[1]!.body).toEqual({
      id: 'viewer-b',
      offer: { type: 'offer', sdp: 'o' },
      source_id: 'stream-s1',
      grant_id: 'g1',
      viewer_token: JOIN_B.switchViewerToken,
      access_token: 'paid-token',
    });
    expect(container.textContent).not.toMatch(/Could not join|Connection error/);
  });

  it('does not rejoin when the broadcast really ends', async () => {
    vi.mocked(mmClient.joinStream).mockResolvedValue(JOIN_A);
    await watching();

    await act(async () => {
      connections[0]!.end();
      // A wrongly started rejoin would join at once; give it room to show.
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(mmClient.joinStream).toHaveBeenCalledTimes(1);
    expect(connections).toHaveLength(1);
    expect(connections[0]!.closed).toBe(true);
  });

  it('after a move, the broadcast ending on the new node is not rejoined', async () => {
    vi.mocked(mmClient.joinStream)
      .mockResolvedValueOnce(JOIN_A)
      .mockResolvedValue(JOIN_B);
    const container = await watching();
    await act(async () => {
      connections[0]!.move();
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );

    await act(async () => {
      connections[1]!.end();
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(mmClient.joinStream).toHaveBeenCalledTimes(2);
    expect(connections).toHaveLength(2);
    expect(connections[1]!.closed).toBe(true);
  });

  /** Watching over a share link; then the node hangs up without a word. */
  async function cutOff(answer: () => Promise<JoinStreamResponse>) {
    vi.mocked(mmClient.publicJoinStream)
      .mockResolvedValueOnce(JOIN_A)
      .mockImplementationOnce(answer);
    const container = await watching('?grant=g1');
    await act(async () => {
      connections[0]!.hangUp();
    });
    return container;
  }

  it.each([
    [LINK_REVOKED, 'This link does not open the broadcast any more.'],
    [refusal(402, 'MM_CONTENT_GATED', 'for subscribers'), 'This broadcast is for subscribers now.'],
    [refusal(410, 'MM_STREAM_ENDED', 'stream has ended'), 'The broadcast has ended.'],
  ])('whoever is cut off is told why instead of a frozen picture: %s', async (error, words) => {
    const container = await cutOff(() => Promise.reject(error));

    expect(await screen.findByText(words)).toBeTruthy();
    expect(container.querySelector('video')).toBeNull();
    // Asked once; the server's own words are not shown.
    expect(mmClient.publicJoinStream).toHaveBeenCalledTimes(2);
    expect(container.textContent).not.toMatch(/stream not found|for subscribers$|Connection error/);
  });

  it('a member who is cut off is told so, without the reason', async () => {
    vi.mocked(mmClient.joinStream)
      .mockResolvedValueOnce(JOIN_A)
      .mockRejectedValue(refusal(401, 'MM_FORBIDDEN', 'blocked by creator'));
    const container = await watching();
    await act(async () => {
      connections[0]!.hangUp();
    });

    expect(await screen.findByText('You cannot watch this broadcast any more.')).toBeTruthy();
    expect(container.textContent).not.toMatch(/blocked/);
  });

  it('a link that is refused at the first join says so in the same words', async () => {
    vi.mocked(mmClient.publicJoinStream).mockRejectedValueOnce(LINK_REVOKED);
    const { container } = renderPage('?grant=g1');
    expect(await screen.findByText('This link does not open the broadcast any more.')).toBeTruthy();
    expect(container.textContent).not.toMatch(/stream not found/);

    vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_A);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[0]?.video),
    );
  });

  it('whoever may still watch gets the picture back', async () => {
    const container = await cutOff(() => Promise.resolve(JOIN_B));

    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );
    expect(mmClient.publicJoinStream).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole('button', { name: 'Try again' })).toBeNull();
  });

  it('a lost connection is no refusal: it says so, and "Try again" brings the picture back', async () => {
    const container = await cutOff(() =>
      Promise.reject(new MMError('network', 0, 'Failed to fetch')),
    );
    expect(await screen.findByText('The connection was lost.')).toBeTruthy();
    expect(container.textContent).not.toMatch(/any more/);

    vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );
    expect(screen.queryByText('The connection was lost.')).toBeNull();
  });

  it('a join that works while the node takes nobody is a lost connection too', async () => {
    offerStatuses[1] = 503;
    const container = await cutOff(() => Promise.resolve(JOIN_B));
    expect(await screen.findByText('The connection was lost.')).toBeTruthy();
    expect(container.textContent).not.toMatch(/Connection error/);

    vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[2]?.video),
    );
    expect(screen.queryByText('The connection was lost.')).toBeNull();
  });

  it('says that it is reconnecting for as long as that takes, and nothing else meanwhile', async () => {
    let answered!: () => void;
    holdOffer = new Promise((resolve) => (answered = resolve));
    const container = await cutOff(() => Promise.resolve(JOIN_B));
    await waitFor(() => expect(offers).toHaveLength(2));
    expect(screen.getByText('Reconnecting...')).toBeTruthy();
    expect(screen.queryByText('The connection was lost.')).toBeNull();

    await act(async () => answered());
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );
    expect(screen.queryByText('Reconnecting...')).toBeNull();
  });

  it('whoever is let in again can come back with "Try again"', async () => {
    const container = await cutOff(() => Promise.reject(LINK_REVOKED));
    await screen.findByText('This link does not open the broadcast any more.');

    vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    });
    await waitFor(() =>
      expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
    );
  });

  it('a node that hangs up again and again is not joined in a loop', async () => {
    await cutOff(() => Promise.resolve(JOIN_B));
    await waitFor(() => expect(connections).toHaveLength(2));
    vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);

    await act(async () => {
      connections[1]!.hangUp();
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(mmClient.publicJoinStream).toHaveBeenCalledTimes(2);
    expect(await screen.findByText('The connection was lost.')).toBeTruthy();
  });

  it('a page that is closed while it asks does not connect any more', async () => {
    let answer!: (join: JoinStreamResponse) => void;
    await cutOff(() => new Promise((resolve) => (answer = resolve)));
    cleanup();
    await act(async () => {
      answer(JOIN_B);
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(connections).toHaveLength(1);
  });

  describe('and they have paid', () => {
    /** Time for several tries; the page is drawn between the steps. */
    const several = async () => {
      for (let i = 0; i < 5; i++) {
        await act(async () => void (await new Promise((r) => setTimeout(r, 60))));
      }
    };
    const joins = () => vi.mocked(mmClient.publicJoinStream).mock.calls.length;
    const pay = () => {
      live.stream.paywall_price_sats = 21;
      window.localStorage.setItem('mm-paywall-token:stream:s1:g1', 'paid-token');
    };

    it.each([
      ['full', () => refusal(409, 'MM_ROOM_FULL', 'full'), /you have paid. all places are taken/i],
      ['no network', () => new MMError('network', 0, 'Failed to fetch'), /you have paid. the video does not start/i],
    ])('they are told that it counts, and come back by themselves: %s', async (_what, error, words) => {
      pay();
      const refused = async () => {
        throw error();
      };
      vi.mocked(mmClient.publicJoinStream).mockImplementation(refused);
      const container = await cutOff(refused);
      expect(await screen.findByText(words)).toBeTruthy();
      await several();
      expect(joins()).toBeGreaterThan(3);

      vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);
      await waitFor(() => expect(connections).toHaveLength(2));
      await waitFor(() =>
        expect(container.querySelector('video')?.srcObject).toBe(connections[1]?.video),
      );
      expect(container.textContent).not.toMatch(/you have paid/i);
      const after = joins();
      await several();
      expect(joins()).toBe(after);
    });

    it('a link that has ended says so, once', async () => {
      pay();
      await cutOff(() => Promise.reject(LINK_REVOKED));
      expect(await screen.findByText(/you have paid for this link, but it has ended/i)).toBeTruthy();
      await several();
      expect(joins()).toBe(2);
    });

    it('a node that hangs up again and again is not joined in a loop', async () => {
      pay();
      await cutOff(() => Promise.resolve(JOIN_B));
      await waitFor(() => expect(connections).toHaveLength(2));
      vi.mocked(mmClient.publicJoinStream).mockResolvedValue(JOIN_B);
      await act(async () => connections[1]!.hangUp());
      await several();
      expect(joins()).toBe(2);
      expect(screen.getByText('The connection was lost.')).toBeTruthy();
    });

    it('nobody else asks again by themselves', async () => {
      await cutOff(() => Promise.reject(refusal(409, 'MM_ROOM_FULL', 'full')));
      expect(await screen.findByText('The connection was lost.')).toBeTruthy();
      await several();
      expect(joins()).toBe(2);
    });
  });

  it('a paid link whose payment no longer counts leads to the paywall', async () => {
    live.stream.paywall_price_sats = 21;
    window.localStorage.setItem('mm-paywall-token:stream:s1:g1', 'paid-token');
    const container = await cutOff(() =>
      Promise.reject(refusal(402, 'MM_PAYMENT_REQUIRED', 'payment required')),
    );

    await waitFor(() => expect(container.querySelector('.mm-paywall')).toBeTruthy());
    expect(window.localStorage.getItem('mm-paywall-token:stream:s1:g1')).toBeNull();
    expect(container.textContent).not.toMatch(/connection was lost/);

    // Paid again, and then the broadcast is full: the page speaks of that, not of the old payment.
    vi.mocked(mmClient.publicJoinStream).mockRejectedValue(refusal(409, 'MM_ROOM_FULL', 'every seat is taken'));
    await act(async () => paid.with!('new-token'));
    await waitFor(() => expect(container.textContent).toMatch(/all places are taken/i));
    expect(mmClient.publicJoinStream).toHaveBeenLastCalledWith('s1', 'g1', 'new-token');
    expect(container.textContent).not.toMatch(/connection was lost/);
  });
});
