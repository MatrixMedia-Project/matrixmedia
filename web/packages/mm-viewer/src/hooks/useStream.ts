import { useState, useEffect, useRef, useCallback } from 'react';
import type { StreamInfo } from '../types';
import { viewerApi, ApiError } from '../api/ViewerApiClient';

interface UseStreamResult {
  stream: StreamInfo | null;
  loading: boolean;
  error: string | null;
  notFound: boolean;
  /** Ask for the stream again now. */
  refresh: () => void;
}

/** Refetch cadence while the stream is live, so an edited title shows quickly. */
const LIVE_POLL_MS = 4000;
/** Refetch cadence while the stream is not active (waiting to start, or ended). */
const IDLE_POLL_MS = 5000;

/**
 * Answers to a refetch that say this viewer may no longer read the stream
 * (not found, not allowed, gone), rather than that the request failed.
 */
const REFUSED = new Set([401, 403, 404, 410]);

/**
 * Fetches stream info and keeps it fresh: every 4 seconds while the stream is
 * live (picks up metadata edits such as a new title), every 5 seconds while it
 * is not active. Only the first load can end in `notFound` or `error`: once a
 * stream is on screen, a failed refetch keeps it there, a refusal (404, 401,
 * 403, 410) included.
 *
 * With a share `grantId` (from a `?grant=` share link), info comes from the
 * anonymous public-view endpoint instead of the member GET. Joining spends a
 * single-use grant, and a grant can expire or be revoked while the viewer
 * watches; public-view then refuses it. That refusal stops the poll (the
 * grant can answer nothing more) and leaves the viewer watching.
 */
export function useStream(
  streamId: string | undefined,
  grantId?: string | null,
): UseStreamResult {
  const [stream, setStream] = useState<StreamInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [notFound, setNotFound] = useState(false);
  const [pollStopped, setPollStopped] = useState(false);
  const intervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const hasStreamRef = useRef(false);

  const fetchStream = useCallback(async () => {
    if (!streamId) return;

    try {
      const info = grantId
        ? await viewerApi.getPublicStream(streamId, grantId)
        : await viewerApi.getStream(streamId);
      hasStreamRef.current = true;
      setStream(info);
      setError(null);
      setNotFound(false);
    } catch (err) {
      if (hasStreamRef.current) {
        // A refetch that fails keeps the last stream. A share link that is
        // refused now (spent, expired, revoked) will not answer again.
        if (grantId && err instanceof ApiError && REFUSED.has(err.status)) {
          setPollStopped(true);
        }
      } else if (err instanceof ApiError && err.status === 404) {
        setNotFound(true);
        setStream(null);
      } else {
        setError(err instanceof Error ? err.message : 'Failed to load stream');
      }
    } finally {
      setLoading(false);
    }
  }, [streamId, grantId]);

  useEffect(() => {
    setLoading(true);
    setError(null);
    setNotFound(false);
    setPollStopped(false);
    setStream(null);
    hasStreamRef.current = false;

    void fetchStream();

    return () => {
      if (intervalRef.current) {
        clearInterval(intervalRef.current);
        intervalRef.current = null;
      }
    };
  }, [fetchStream]);

  // Poll while the stream exists: faster when live, slower when not active
  useEffect(() => {
    if (intervalRef.current) {
      clearInterval(intervalRef.current);
      intervalRef.current = null;
    }

    if (!notFound && !pollStopped && streamId) {
      intervalRef.current = setInterval(
        () => {
          void fetchStream();
        },
        stream?.active ? LIVE_POLL_MS : IDLE_POLL_MS,
      );
    }

    return () => {
      if (intervalRef.current) {
        clearInterval(intervalRef.current);
        intervalRef.current = null;
      }
    };
  }, [stream?.active, notFound, pollStopped, streamId, fetchStream]);

  const refresh = useCallback(() => void fetchStream(), [fetchStream]);

  return { stream, loading, error, notFound, refresh };
}
