import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, act } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import { WatchPage } from './WatchPage';
import { EmbedPage } from './EmbedPage';
import { ApiError } from '../api/ViewerApiClient';
import type { StreamInfo } from '../types';

/**
 * A place in a broadcast is not held while somebody pays, so whoever has paid can find every
 * place taken. They must be told that the payment counts, and get in when a place is free.
 */

const { getPublicStream, getStream, publicJoinStream, lk } = vi.hoisted(() => ({
  getPublicStream: vi.fn(),
  getStream: vi.fn(),
  publicJoinStream: vi.fn(),
  lk: {
    connected: false,
    reconnecting: false,
    e2eeEnabled: false,
    analyserNode: null,
    room: null,
    videoElement: null as HTMLVideoElement | null,
    isScreenShare: false,
    captionSegments: [],
    error: null,
    connect: vi.fn(),
    disconnect: vi.fn(),
    setVolume: vi.fn(),
    setMuted: vi.fn(),
  },
}));

vi.mock('../api/ViewerApiClient', () => {
  class ApiError extends Error {
    status: number;
    constructor(message: string, status: number) {
      super(message);
      this.status = status;
    }
  }
  return { ApiError, viewerApi: { getStream, getPublicStream } };
});
vi.mock('../api/mmClient', () => ({
  mmClient: {
    joinStream: vi.fn(),
    publicJoinStream,
    publicLeaveStream: vi.fn().mockResolvedValue(undefined),
  },
}));
vi.mock('../hooks/useLiveKitViewer', () => ({ useLiveKitViewer: () => lk }));
vi.mock('../components/VideoPlayer', () => ({
  VideoPlayer: () => <div data-testid="player" />,
}));
vi.mock('../components/AudioVisualizer', () => ({ AudioVisualizer: () => null }));
vi.mock('../components/StreamHeader', () => ({ StreamHeader: () => null }));
vi.mock('../components/ShareButton', () => ({ ShareButton: () => null }));
vi.mock('../components/TipButton', () => ({ TipButton: () => null }));

const LIVE: StreamInfo = {
  id: 's1',
  title: 'Live',
  hostDisplayName: 'Host',
  hostUserId: '@host:example.org',
  active: true,
  startedAt: '2026-01-01T00:00:00Z',
  endedAt: null,
  viewerCount: 1,
  paywall_price_sats: 100,
};

/** Let pending promises and timers run under fake timers. */
async function tick(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  getPublicStream.mockReset();
  getStream.mockReset();
  publicJoinStream.mockReset();
  lk.connected = false;
  lk.videoElement = null;
  // The join connects the player.
  lk.connect.mockReset().mockImplementation(async () => {
    lk.connected = true;
    lk.videoElement = document.createElement('video');
  });
  publicJoinStream.mockResolvedValue({ sfuUrl: 'wss://sfu.example', sfuToken: 't' });
  window.localStorage.clear();
  window.localStorage.setItem('mm-paywall-token:stream:s1:g1', 'paid');
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const full = () => Object.assign(new Error('room has reached maximum capacity'), { serverCode: 'MM_ROOM_FULL' });

describe.each([
  ['WatchPage', WatchPage, '/watch'],
  ['EmbedPage', EmbedPage, '/embed'],
])('%s, paid but not in yet', (_name, Page, base) => {
  function open() {
    getPublicStream.mockResolvedValue(LIVE);
    render(
      <MemoryRouter initialEntries={[`${base}/s1?grant=g1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
  }

  it('says so, and gets in when a place is free', async () => {
    publicJoinStream.mockRejectedValue(full());
    open();
    await tick(0);
    expect(screen.getByText(/you have paid. all places are taken/i)).toBeDefined();
    expect(screen.queryByText(/could not join/i)).toBeNull();
    await tick(15_500);
    await tick(15_500);
    expect(publicJoinStream.mock.calls.length).toBeGreaterThanOrEqual(3);
    expect(screen.getByText(/you have paid. all places are taken/i)).toBeDefined();

    publicJoinStream.mockResolvedValue({ sfuUrl: 'wss://sfu.example', sfuToken: 't' });
    await tick(16_000);
    expect(lk.connect).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/all places are taken/i)).toBeNull();
    const joins = publicJoinStream.mock.calls.length;
    for (let i = 0; i < 4; i++) await tick(15_500);
    expect(publicJoinStream).toHaveBeenCalledTimes(joins);
  });

  it.each([
    ['a broken server', Object.assign(new Error('internal: token generation failed'), { status: 503, serverCode: 'MM_INTERNAL' })],
    // What MMClient makes of a lost connection and of its own time limit.
    ['no connection', Object.assign(new Error('Failed to fetch'), { status: 0, serverCode: null })],
    ['no answer', Object.assign(new Error('request timed out'), { status: 0, serverCode: null })],
    ['too many joins', Object.assign(new Error('Rate limit exceeded'), { status: 429, serverCode: 'MM_RATE_LIMITED' })],
  ])('%s: the payment counts, and the page tries again', async (_what, error) => {
    publicJoinStream.mockRejectedValue(error);
    open();
    await tick(0);
    expect(screen.getByText(/you have paid. the video does not start at the moment/i)).toBeDefined();
    publicJoinStream.mockResolvedValue({ sfuUrl: 'wss://sfu.example', sfuToken: 't' });
    await tick(16_000);
    expect(lk.connect).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/you have paid/i)).toBeNull();
  });

  it('goes on waiting for a place when the connection is lost once', async () => {
    publicJoinStream
      .mockRejectedValueOnce(full())
      .mockRejectedValueOnce(Object.assign(new Error('Failed to fetch'), { status: 0, serverCode: null }));
    open();
    await tick(0);
    await tick(15_500);
    await tick(15_500);
    expect(publicJoinStream).toHaveBeenCalledTimes(3);
    expect(lk.connect).toHaveBeenCalledTimes(1);
  });

  it('takes one place only when the video itself does not start', async () => {
    publicJoinStream.mockResolvedValue({ sfuUrl: 'wss://sfu.example', sfuToken: 't' });
    lk.connect.mockReset().mockRejectedValue(new Error('no media'));
    open();
    for (let i = 0; i < 4; i++) await tick(15_500);
    expect(publicJoinStream).toHaveBeenCalledTimes(1);
    expect(screen.getByText(/could not join stream: no media/i)).toBeDefined();
  });

  it('a refusal that will not pass is shown as it is, once', async () => {
    publicJoinStream.mockRejectedValue(Object.assign(new Error('stream has ended'), { status: 410, serverCode: 'MM_GONE' }));
    open();
    for (let i = 0; i < 4; i++) await tick(15_500);
    expect(publicJoinStream).toHaveBeenCalledTimes(1);
    expect(screen.getByText(/could not join stream: stream has ended/i)).toBeDefined();
  });

  it('a link that has ended says so to whoever has paid', async () => {
    getPublicStream.mockRejectedValue(new ApiError('not found', 404));
    render(
      <MemoryRouter initialEntries={[`${base}/s1?grant=g1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
    await tick(0);
    expect(screen.getByText(/you have paid.*only for one viewing/i)).toBeDefined();
  });

  it('asks again only for somebody who has paid', async () => {
    window.localStorage.clear();
    getPublicStream.mockResolvedValue({ ...LIVE, paywall_price_sats: null });
    publicJoinStream.mockRejectedValue(full());
    render(
      <MemoryRouter initialEntries={[`${base}/s1?grant=g1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
    for (let i = 0; i < 4; i++) await tick(15_500);
    expect(publicJoinStream).toHaveBeenCalledTimes(1);
  });
});
