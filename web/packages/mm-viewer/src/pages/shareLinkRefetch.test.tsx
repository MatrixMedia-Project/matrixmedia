import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, act } from '@testing-library/react';
import { MemoryRouter, Routes, Route } from 'react-router-dom';
import { WatchPage } from './WatchPage';
import { EmbedPage } from './EmbedPage';
import type { StreamInfo } from '../types';

/**
 * A single-use share link is spent by the viewer's one join: from then on
 * `public-view` answers 404 for that grant. The page's live poll must not turn
 * that into "Stream not found" and take the player away from a viewer who is
 * watching. These run the real pages and the real `useStream`; the API, the
 * join and the media connection are faked.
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
  mmClient: { joinStream: vi.fn(), publicJoinStream },
}));
vi.mock('../hooks/useLiveKitViewer', () => ({ useLiveKitViewer: () => lk }));
vi.mock('../components/VideoPlayer', () => ({
  VideoPlayer: () => <div data-testid="player" />,
}));
vi.mock('../components/AudioVisualizer', () => ({ AudioVisualizer: () => null }));
vi.mock('../components/StreamHeader', () => ({ StreamHeader: () => null }));
vi.mock('../components/ShareButton', () => ({ ShareButton: () => null }));
vi.mock('../components/TipButton', () => ({ TipButton: () => null }));

import { ApiError } from '../api/ViewerApiClient';

const LIVE: StreamInfo = {
  id: 's1',
  title: 'Live',
  hostDisplayName: 'Host',
  hostUserId: '@host:example.org',
  active: true,
  startedAt: '2026-01-01T00:00:00Z',
  endedAt: null,
  viewerCount: 1,
  paywall_price_sats: null,
};

/** The live poll's longest wait (10 s and its random part). */
const LIVE_WAIT = 12_000;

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
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe.each([
  ['WatchPage', WatchPage, '/watch'],
  ['EmbedPage', EmbedPage, '/embed'],
])('%s with a spent share link', (_name, Page, base) => {
  it('keeps the player when the next public-view answers 404', async () => {
    getPublicStream
      .mockResolvedValueOnce(LIVE)
      .mockRejectedValue(new ApiError('Stream not found', 404));
    const { rerender } = render(
      <MemoryRouter initialEntries={[`${base}/s1?grant=grant-1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
    await tick(0);
    expect(publicJoinStream).toHaveBeenCalledWith('s1', 'grant-1', undefined, undefined);
    // The fake hook's state lives outside React: render again to show it.
    rerender(
      <MemoryRouter initialEntries={[`${base}/s1?grant=grant-1`]}>
        <Routes>
          <Route path={`${base}/:streamId`} element={<Page />} />
        </Routes>
      </MemoryRouter>,
    );
    expect(screen.getByTestId('player')).toBeTruthy();

    // The live poll: the spent grant now answers 404.
    await tick(LIVE_WAIT);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(screen.getByTestId('player')).toBeTruthy();
    expect(screen.queryByText(/Stream not found|Stream not available/)).toBeNull();

    // And the poll has stopped: nothing more to ask with this grant.
    await tick(20000);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(screen.getByTestId('player')).toBeTruthy();
  });
});
