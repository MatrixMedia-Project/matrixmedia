import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, renderHook } from '@testing-library/react';
import type { JoinStreamResponse } from '@matrixmedia/client';
import { mmClient } from '../api/mmClient';
import { useGuestSeat } from './useGuestSeat';

vi.mock('../api/mmClient', () => ({
  mmClient: { publicJoinStream: vi.fn(), publicLeaveStream: vi.fn() },
}));

const join = vi.mocked(mmClient.publicJoinStream);
const leave = vi.mocked(mmClient.publicLeaveStream);
const seat = (switchViewerToken?: string): JoinStreamResponse => ({
  sfuUrl: 'wss://sfu.example',
  sfuToken: 'sfu-token',
  participantId: 'p1',
  switchViewerToken,
});

/** The page goes, or comes back; `persisted`: the browser keeps it, or kept it, for "back". */
function page(event: 'pagehide' | 'pageshow', persisted = false) {
  window.dispatchEvent(Object.assign(new Event(event), { persisted }));
}
const CLOSING = { closing: true };

describe('useGuestSeat', () => {
  beforeEach(() => {
    join.mockReset().mockResolvedValueOnce(seat('token-1')).mockResolvedValue(seat('token-2'));
    leave.mockReset().mockResolvedValue(undefined);
  });
  // A page left mounted would answer the next test's pagehide too.
  afterEach(cleanup);

  it('joins with the grant and the paid token', async () => {
    const { result } = renderHook(() => useGuestSeat('s1', 'g1'));
    await expect(result.current('paid')).resolves.toEqual(seat('token-1'));
    expect(join).toHaveBeenCalledWith('s1', 'g1', 'paid');
    expect(leave).not.toHaveBeenCalled();
  });

  it('gives the seat back once when the page closes', async () => {
    const { result, unmount } = renderHook(() => useGuestSeat('s1', 'g1'));
    await result.current();
    page('pagehide');
    page('pagehide');
    unmount();
    expect(leave.mock.calls).toEqual([['s1', 'token-1', CLOSING]]);
  });

  it('leaves also when the browser keeps the page, and loads it anew on "back"', async () => {
    const reload = vi.fn();
    vi.stubGlobal('location', { ...window.location, reload });
    try {
      const { result } = renderHook(() => useGuestSeat('s1', 'g1'));
      page('pageshow');
      await result.current();
      page('pagehide', true);
      expect(leave.mock.calls).toEqual([['s1', 'token-1', CLOSING]]);
      expect(reload).not.toHaveBeenCalled();
      page('pageshow', true);
      expect(reload).toHaveBeenCalledTimes(1);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('leaves when the browser stops the first handler of the closing page', async () => {
    const { result } = renderHook(() => useGuestSeat('s1', 'g1'));
    await result.current();
    const rejected = vi.fn();
    window.addEventListener('error', rejected);
    leave.mockImplementationOnce(() => {
      throw new Error('stopped');
    });
    page('pagehide');
    window.removeEventListener('error', rejected);
    expect(leave.mock.calls).toEqual([
      ['s1', 'token-1', CLOSING],
      ['s1', 'token-1', CLOSING],
    ]);
  });

  it('a page without a seat is shown as it was on "back"', () => {
    const reload = vi.fn();
    vi.stubGlobal('location', { ...window.location, reload });
    try {
      renderHook(() => useGuestSeat('s1', 'g1'));
      page('pagehide', true);
      page('pageshow', true);
      expect(reload).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('gives the seat back when the viewer goes to another page of the app', async () => {
    const { result, unmount } = renderHook(() => useGuestSeat('s1', 'g1'));
    await result.current();
    unmount();
    expect(leave.mock.calls).toEqual([['s1', 'token-1']]);
  });

  it('leaves the old seat before it takes another, also when leaving fails', async () => {
    const { result } = renderHook(() => useGuestSeat('s1', 'g1'));
    await result.current();
    leave.mockRejectedValue(new Error('offline'));
    await result.current();
    expect(leave.mock.calls).toEqual([['s1', 'token-1']]);
    expect(leave.mock.invocationCallOrder[0]!).toBeLessThan(join.mock.invocationCallOrder[1]!);
    page('pagehide');
    expect(leave).toHaveBeenLastCalledWith('s1', 'token-2', CLOSING);
  });

  it('gives back a seat that arrives after the page went', async () => {
    let answer!: (joined: JoinStreamResponse) => void;
    join.mockReset().mockReturnValue(new Promise((resolve) => (answer = resolve)));
    const { result, unmount } = renderHook(() => useGuestSeat('s1', 'g1'));
    const joining = result.current();
    // Let the join call go out before the page does.
    await vi.waitFor(() => expect(join).toHaveBeenCalled());
    unmount();
    answer(seat('late'));
    await joining;
    expect(leave.mock.calls).toEqual([['s1', 'late']]);
  });

  it('has nothing to give back without a viewer token, or before a join', async () => {
    join.mockReset().mockResolvedValue(seat());
    const { result, unmount } = renderHook(() => useGuestSeat('s1', 'g1'));
    page('pagehide');
    await result.current();
    unmount();
    expect(leave).not.toHaveBeenCalled();
  });
});
