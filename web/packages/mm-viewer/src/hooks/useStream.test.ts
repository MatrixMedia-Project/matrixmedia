import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import { useStream } from './useStream';
import type { StreamInfo } from '../types';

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

describe('useStream', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    getStream.mockReset();
    getPublicStream.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('refetches_every_4s_while_live_and_updates_the_title', async () => {
    getStream
      .mockResolvedValueOnce(info('Old title'))
      .mockResolvedValue(info('New title'));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    expect(result.current.stream?.title).toBe('Old title');
    expect(getStream).toHaveBeenCalledTimes(1);

    await tick(3999);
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
    await tick(4000);
    expect(getPublicStream).toHaveBeenCalledTimes(2);
    expect(getPublicStream).toHaveBeenLastCalledWith('s1', 'grant-1');
    expect(getStream).not.toHaveBeenCalled();
    expect(result.current.stream?.title).toBe('New title');
  });

  it('stops_polling_after_unmount', async () => {
    getStream.mockResolvedValue(info('Title'));
    const { unmount } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(4000);
    expect(getStream).toHaveBeenCalledTimes(2);
    unmount();
    await tick(20000);
    expect(getStream).toHaveBeenCalledTimes(2);
  });

  it('a_failed_refetch_keeps_the_last_stream', async () => {
    getStream
      .mockResolvedValueOnce(info('Title'))
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValue(info('Back again'));
    const { result } = renderHook(() => useStream('s1'));
    await tick(0);
    await tick(4000);
    expect(getStream).toHaveBeenCalledTimes(2);
    expect(result.current.stream?.title).toBe('Title');
    expect(result.current.error).toBeNull();

    await tick(4000);
    expect(result.current.stream?.title).toBe('Back again');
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
});
