import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act, cleanup } from '@testing-library/react';
import { useStream } from './useStream';
import type { StreamInfo } from '../types';
import { ApiError } from '../api/ViewerApiClient';

const { getStream, getPublicStream } = vi.hoisted(() => ({
  getStream: vi.fn(),
  getPublicStream: vi.fn(),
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

function info(title: string, active = true): StreamInfo {
  return {
    id: 's1',
    title,
    hostDisplayName: 'alice',
    hostUserId: '@alice:hs',
    active,
    startedAt: '2026-01-01T00:00:00Z',
    endedAt: null,
    viewerCount: 1,
  };
}

/** Let the pending fetch promise chain settle under fake timers. */
async function tick(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

function setHidden(hidden: boolean) {
  Object.defineProperty(document, 'hidden', { value: hidden, configurable: true });
  document.dispatchEvent(new Event('visibilitychange'));
}

const ENDED: StreamInfo = { ...info('Over', false), endedAt: '2026-01-01T01:00:00Z' };

describe('useStream', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    // No random part in the waits: these tests count them exactly.
    vi.spyOn(Math, 'random').mockReturnValue(0);
    setHidden(false);
    getStream.mockReset();
    getPublicStream.mockReset();
  });
  afterEach(() => {
    cleanup();
    vi.mocked(Math.random).mockRestore();
    vi.useRealTimers();
  });

  it('refetches_every_10s_while_live_and_updates_the_title', async () => {
    getStream
      .mockResolvedValueOnce(info('Old title'))
      .mockResolvedValue(info('New title'));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    expect(result.current.stream?.title).toBe('Old title');
    expect(getStream).toHaveBeenCalledTimes(1);

    await tick(9999);
    expect(getStream).toHaveBeenCalledTimes(1);
    await tick(1);
    expect(getStream).toHaveBeenCalledTimes(2);
    expect(result.current.stream?.title).toBe('New title');
  });

  it('share_link_viewer_polls_public_view', async () => {
    getPublicStream
      .mockResolvedValueOnce(info('Old title'))
      .mockResolvedValue(info('New title'));
    const { result } = renderHook(() => useStream('s1', 'grant-1'));
    await tick(0);
    await tick(10000);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(getPublicStream).toHaveBeenLastCalledWith('s1', 'grant-1');
    expect(getStream).not.toHaveBeenCalled();
    expect(result.current.stream?.title).toBe('New title');
  });

  it('stops_polling_after_unmount', async () => {
    getStream.mockResolvedValue(info('Title'));
    const { unmount } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(10000);
    expect(getStream).toHaveBeenCalledTimes(2);
    unmount();
    await tick(120000);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it('a_failed_refetch_keeps_the_last_stream', async () => {
    getStream
      .mockResolvedValueOnce(info('Title'))
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValue(info('Back again'));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(10000);
    expect(getStream).toHaveBeenCalledTimes(2);
    expect(result.current.stream?.title).toBe('Title');
    expect(result.current.error).toBeNull();

    await tick(10000);
    expect(result.current.stream?.title).toBe('Back again');
  });

  it('a_first_load_404_is_not_found', async () => {
    getStream.mockRejectedValue(new ApiError('Stream not found', 404));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    expect(result.current.notFound).toBe(true);
    expect(result.current.stream).toBeNull();
  });

  it('a_refetch_404_after_a_live_load_keeps_the_stream', async () => {
    // A single-use share link is spent by the join: public-view answers 404
    // from then on, while the viewer is still watching.
    getPublicStream
      .mockResolvedValueOnce(info('Live'))
      .mockRejectedValue(new ApiError('Stream not found', 404));
    const { result } = renderHook(() => useStream('s1', 'grant-1'));
    await tick(0);
    await tick(10000);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(result.current.notFound).toBe(false);
    expect(result.current.error).toBeNull();
    expect(result.current.stream?.title).toBe('Live');

    // The grant can answer nothing more: the poll stops.
    await tick(120000);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(result.current.stream?.title).toBe('Live');
  });

  it.each([401, 403, 410])(
    'a_refetch_%i_after_a_load_keeps_the_stream_and_stops_a_share_link_poll',
    async (status) => {
      getPublicStream
        .mockResolvedValueOnce(info('Live'))
        .mockRejectedValue(new ApiError('Gone', status));
      const { result } = renderHook(() => useStream('s1', 'grant-1'));
      await tick(0);
      await tick(10000);
      await tick(120000);
      expect(getPublicStream).toHaveBeenCalledTimes(2);
      expect(result.current.notFound).toBe(false);
      expect(result.current.stream?.title).toBe('Live');
    },
  );

  it('a_share_link_poll_keeps_going_after_a_server_or_network_error', async () => {
    getPublicStream
      .mockResolvedValueOnce(info('Live'))
      .mockRejectedValueOnce(new ApiError('Bad gateway', 502))
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValue(info('Renamed'));
    const { result } = renderHook(() => useStream('s1', 'grant-1'));
    await tick(0);
    await tick(10000);
    await tick(10000);
    expect(result.current.stream?.title).toBe('Live');
    await tick(10000);
    expect(getPublicStream).toHaveBeenCalledTimes(4);
    expect(result.current.stream?.title).toBe('Renamed');
  });

  it('a_member_refetch_404_keeps_the_stream_and_keeps_polling', async () => {
    getStream
      .mockResolvedValueOnce(info('Live'))
      .mockRejectedValueOnce(new ApiError('Stream not found', 404))
      .mockResolvedValue(info('Back'));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(10000);
    expect(result.current.notFound).toBe(false);
    expect(result.current.stream?.title).toBe('Live');
    await tick(10000);
    expect(getStream).toHaveBeenCalledTimes(3);
    expect(result.current.stream?.title).toBe('Back');
  });

  it('keeps_polling_a_not_live_stream_every_5s', async () => {
    getStream.mockResolvedValue(info('Waiting', false));
    renderHook(() => useStream('s1'));
    await tick(0);
    await tick(4999);
    expect(getStream).toHaveBeenCalledTimes(1);
    await tick(1);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it('an_ended_stream_is_not_asked_for_again', async () => {
    getStream.mockResolvedValueOnce(info('Live')).mockResolvedValue(ENDED);
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(10000);
    expect(result.current.stream?.endedAt).not.toBeNull();
    await tick(600000);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it.each([
    ['live', true],
    ['waiting', false],
  ])('a_hidden_tab_asks_once_a_minute_%s', async (_name, active) => {
    getStream.mockResolvedValue(info('Title', active));
    renderHook(() => useStream('s1'));
    await tick(0);
    setHidden(true);
    await tick(59999);
    expect(getStream).toHaveBeenCalledTimes(1);
    await tick(1);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it('a_tab_that_is_visible_again_asks_at_once_and_then_as_usual', async () => {
    getStream.mockResolvedValue(info('Title'));
    renderHook(() => useStream('s1'));
    await tick(0);
    setHidden(true);
    await tick(30000);
    expect(getStream).toHaveBeenCalledTimes(1);
    setHidden(false);
    await tick(0);
    expect(getStream).toHaveBeenCalledTimes(2);
    await tick(10000);
    expect(getStream).toHaveBeenCalledTimes(3);
  });

  it('an_ended_stream_is_asked_for_once_when_the_tab_is_visible_again', async () => {
    getStream.mockResolvedValue(ENDED);
    renderHook(() => useStream('s1'));
    await tick(0);
    setHidden(true);
    await tick(600000);
    setHidden(false);
    await tick(600000);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it('never_has_two_requests_at_once', async () => {
    let answer: (s: StreamInfo) => void = () => {};
    getStream.mockResolvedValueOnce(info('Title')).mockImplementation(
      () => new Promise<StreamInfo>((resolve) => (answer = resolve)),
    );
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(60000);
    setHidden(true);
    setHidden(false);
    result.current.refresh();
    await tick(60000);
    expect(getStream).toHaveBeenCalledTimes(2);
    // The wait starts after the answer; what was asked for meanwhile follows at once.
    answer(info('Slow'));
    await tick(0);
    expect(getStream).toHaveBeenCalledTimes(3);
  });

  it('viewers_do_not_all_ask_at_the_same_moment', async () => {
    vi.mocked(Math.random).mockReturnValue(0.999);
    getStream.mockResolvedValue(info('Title'));
    renderHook(() => useStream('s1'));
    await tick(0);
    await tick(11900);
    expect(getStream).toHaveBeenCalledTimes(1);
    await tick(100);
    expect(getStream).toHaveBeenCalledTimes(2);
  });
});
