import { useCallback, useEffect, useRef } from 'react';
import type { JoinStreamResponse } from '@matrixmedia/client';
import { mmClient } from '../api/mmClient';

/**
 * Joins a stream over a share link, and gives the seat back when the page closes
 * or joins again.
 *
 * Every join of a guest takes a new seat. A page that goes without a word would
 * keep the old one for minutes, and a few reloads would fill the broadcast.
 *
 * Returns the join call. It leaves the seat it took before first: in a full
 * broadcast that seat is the one the viewer comes back to.
 */
export function useGuestSeat(
  streamId: string | undefined,
  grant: string | null,
): (accessToken?: string) => Promise<JoinStreamResponse> {
  /** The viewer token of the seat held now. */
  const held = useRef<string | null>(null);
  const closed = useRef(false);

  const leave = useCallback(async () => {
    const token = held.current;
    held.current = null;
    if (!token || !streamId) return;
    try {
      await mmClient.publicLeaveStream(streamId, token);
    } catch {
      /* best effort: the server frees the seat by itself, a little later */
    }
  }, [streamId]);

  useEffect(() => {
    closed.current = false;
    const onPageHide = (event: PageTransitionEvent) => {
      // A page the browser keeps for "back" is not closed.
      if (!event.persisted) void leave();
    };
    window.addEventListener('pagehide', onPageHide);
    return () => {
      window.removeEventListener('pagehide', onPageHide);
      closed.current = true;
      void leave();
    };
  }, [leave]);

  return useCallback(
    async (accessToken?: string) => {
      await leave();
      const joined = await mmClient.publicJoinStream(streamId!, grant!, accessToken);
      held.current = joined.switchViewerToken ?? null;
      // The page went while the server was seating it.
      if (closed.current) void leave();
      return joined;
    },
    [leave, streamId, grant],
  );
}
