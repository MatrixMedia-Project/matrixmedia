import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup, act, waitFor } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import type { JoinStreamResponse } from '@matrixmedia/client';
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

vi.mock('../api/mmClient', () => ({
  mmClient: {
    joinStream: vi.fn(),
    publicJoinStream: vi.fn(),
    publicLeaveStream: vi.fn().mockResolvedValue(undefined),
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
}

interface Offer {
  url: string;
  authorization: string | undefined;
  body: Record<string, unknown>;
}

const connections: NodeConnection[] = [];
const offers: Offer[] = [];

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
      return {
        ok: true,
        status: 200,
        json: async () => ({ answer: { type: 'answer', sdp: 'a' } }),
      };
    }),
  );
  vi.stubGlobal(
    'AudioContext',
    vi.fn(() => ({
      state: 'running',
      resume: vi.fn().mockResolvedValue(undefined),
      close: vi.fn().mockResolvedValue(undefined),
      createMediaStreamSource: vi.fn(() => ({ connect: vi.fn() })),
      createAnalyser: vi.fn(() => ({ fftSize: 0, smoothingTimeConstant: 0 })),
    })),
  );
  HTMLMediaElement.prototype.play = vi.fn().mockResolvedValue(undefined);
  HTMLMediaElement.prototype.pause = vi.fn();
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe.each([
  ['WatchPage', WatchPage, '/watch'],
  ['EmbedPage', EmbedPage, '/embed'],
])('%s and an mm-switch move', (_name, Page, base) => {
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
});
