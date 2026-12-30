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
    let left = false;
    const goodbye = () => {
      const token = held.current;
      if (!token || !streamId) return;
      left = true;
      void mmClient.publicLeaveStream(streamId, token, { closing: true }).catch(() => {});
      held.current = null;
    };
    // Twice on purpose. Firefox (162) stops the script it finds running while it closes a
    // tab: nine times out of ten that was this handler, before it had said anything. The
    // one after it runs. When the first one got through, the second has nothing to say.
    const goodbyes = [() => goodbye(), () => goodbye()];
    // The browser may keep the page for "back". It comes back without its seat and
    // without its connection, so it starts anew.
    const onPageShow = (event: PageTransitionEvent) => {
      if (event.persisted && left) window.location.reload();
    };
    goodbyes.forEach((g) => window.addEventListener('pagehide', g));
    window.addEventListener('pageshow', onPageShow);
    return () => {
      goodbyes.forEach((g) => window.removeEventListener('pagehide', g));
      window.removeEventListener('pageshow', onPageShow);
      closed.current = true;
      void leave();
    };
  }, [leave, streamId]);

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
