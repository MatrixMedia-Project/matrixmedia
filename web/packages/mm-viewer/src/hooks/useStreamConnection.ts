import { useCallback, useEffect, useRef, useState } from 'react';
import type { JoinStreamResponse } from '@matrixmedia/client';
import type { StreamInfo } from '../types';
import { mmClient } from '../api/mmClient';
import { clearPaywallToken, getPaywallToken } from '../api/paywallToken';
import { useLiveKitViewer, type LiveKitViewerHandle } from './useLiveKitViewer';

/** A join that failed before anything was connected. */
export interface JoinFailure {
  message: string;
  /** HTTP status of the answer; 0 when there was none. */
  status: number;
}

export interface StreamConnection {
  lk: LiveKitViewerHandle;
  joinError: JoinFailure | null;
  /** The price when this share link has to be paid for first, else null. */
  paywallSats: number | null;
  onPaid: (accessToken: string) => void;
  /** Join again, after the viewer stopped or a join failed. */
  retry: () => void;
}

/**
 * After "ended": when to join once more if the stream's status still says
 * live, and how long before that the status is asked for again.
 */
const REJOIN_AFTER_END_MS = 5_000;
const RECHECK_BEFORE_MS = 1_000;
/** Not again when the last such join was less than this ago. */
const REJOIN_AFTER_END_PAUSE_MS = 60_000;

/**
 * Join a live stream and stay connected to it: the part the watch page and
 * the embed page share.
 *
 * Joins when the stream is active (and paid for, on a share link with a
 * price) and lets go when it is not. A lost connection is the SDK viewer's
 * job; it uses the same join call. `refresh` asks for the stream's status
 * again: when the connection stops for good, the stream may have ended.
 */
export function useStreamConnection(
  streamId: string | undefined,
  grant: string | null,
  stream: StreamInfo | null,
  refresh: () => void,
): StreamConnection {
  const lk = useLiveKitViewer();
  // Join/connect failures must be visible: swallowing them rendered the
  // same silent idle screen as an empty room, hiding real breakage.
  const [joinError, setJoinError] = useState<JoinFailure | null>(null);
  const [attempt, setAttempt] = useState(0);

  // Share-link Lightning paywall: a priced stream joins only with the
  // access token a settled claim minted (kept in localStorage per link).
  const priceSats = stream?.paywall_price_sats ?? null;
  const [paywallToken, setPaywallToken] = useState<string | null>(() =>
    grant && streamId ? getPaywallToken('stream', streamId, grant) : null,
  );
  const [paywallRejected, setPaywallRejected] = useState(false);
  const needsPaywall =
    !!grant &&
    !!streamId &&
    priceSats !== null &&
    priceSats > 0 &&
    (!paywallToken || paywallRejected);

  // A stored token the server no longer honors (link revoked and re-minted)
  // is answered with MM_PAYMENT_REQUIRED: drop it, show the paywall again.
  const rejectPaywallToken = useCallback(() => {
    if (!grant || !streamId) return;
    clearPaywallToken('stream', streamId, grant);
    setPaywallToken(null);
    setPaywallRejected(true);
  }, [grant, streamId]);

  // The token of this page's last seat on this link, sent along with the next
  // join so that the server can free that seat.
  const lastSeat = useRef<{ link: string; token: string } | null>(null);

  useEffect(() => {
    if (!stream?.active || !streamId || lk.connected || needsPaywall) return;

    let cancelled = false;

    // One join call for the first join and for every later one: when
    // mm-switch moves this viewer to another node, or when the connection
    // was lost and the join in hand has expired.
    const fetchJoin = async (): Promise<JoinStreamResponse> => {
      if (!grant) return mmClient.joinStream(streamId);
      const link = `${streamId}/${grant}`;
      const join = await mmClient.publicJoinStream(
        streamId,
        grant,
        paywallToken ?? undefined,
        lastSeat.current?.link === link ? lastSeat.current.token : undefined,
      );
      if (join.switchViewerToken) {
        lastSeat.current = { link, token: join.switchViewerToken };
      }
      return join;
    };

    async function joinStream() {
      setJoinError(null);
      try {
        const joinResp = await fetchJoin();
        if (!cancelled) {
          // Anonymous joins ride the fleet viewer proxy, which admits the
          // offer from the body's grant credential — no member JWT exists.
          await lk.connect(
            joinResp,
            grant
              ? {
                  grantId: grant,
                  ...(paywallToken ? { accessToken: paywallToken } : {}),
                }
              : undefined,
            fetchJoin,
          );
        }
      } catch (err) {
        if (cancelled) return;
        const { serverCode, status } = (err ?? {}) as {
          serverCode?: string | null;
          status?: number;
        };
        if (grant && serverCode === 'MM_PAYMENT_REQUIRED') {
          rejectPaywallToken();
          return;
        }
        // The stream info still displays; the failure is shown beside it.
        setJoinError({
          message: err instanceof Error ? err.message : 'Failed to join stream',
          status: status ?? 0,
        });
      }
    }

    void joinStream();

    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [stream?.active, streamId, grant, paywallToken, needsPaywall, attempt]);

  // Disconnect when stream ends
  useEffect(() => {
    if (stream && !stream.active && lk.connected) {
      void lk.disconnect();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [stream?.active]);

  // The connection stopped for good.
  useEffect(() => {
    if (!lk.stopped) return;
    if (lk.stopped === 'payment') rejectPaywallToken();
    refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lk.stopped]);

  // "Ended" can be wrong for the stream as a whole: when the status still says
  // live a moment later, join once more.
  const rejoinedAt = useRef(0);
  const endedButLive = lk.stopped === 'ended' && !!stream?.active;
  useEffect(() => {
    if (!endedButLive) return;
    if (Date.now() - rejoinedAt.current < REJOIN_AFTER_END_PAUSE_MS) return;
    const recheck = setTimeout(refresh, REJOIN_AFTER_END_MS - RECHECK_BEFORE_MS);
    const rejoin = setTimeout(() => {
      rejoinedAt.current = Date.now();
      setAttempt((n) => n + 1);
    }, REJOIN_AFTER_END_MS);
    return () => {
      clearTimeout(recheck);
      clearTimeout(rejoin);
    };
  }, [endedButLive, refresh]);

  const onPaid = useCallback((accessToken: string) => {
    setPaywallRejected(false);
    setPaywallToken(accessToken);
  }, []);

  const retry = useCallback(() => setAttempt((n) => n + 1), []);

  return {
    lk,
    joinError,
    paywallSats: needsPaywall ? priceSats : null,
    onPaid,
    retry,
  };
}
