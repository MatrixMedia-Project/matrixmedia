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

/** The wait after an answer while the stream is live. */
const LIVE_POLL_MS = 10_000;
/** The wait while the stream has not started yet. */
const WAITING_POLL_MS = 5_000;
/**
 * The wait in a hidden tab. Not "never": a stream may start while its page
 * waits in the background, and a viewer on LiveKit learns of the end here.
 */
const HIDDEN_POLL_MS = 60_000;

/**
 * Answers to a refetch that say this viewer may no longer read the stream
 * (not found, not allowed, gone), rather than that the request failed.
 */
const REFUSED = new Set([401, 403, 404, 410]);

/**
 * Fetches stream info and keeps it fresh: every 10 seconds while the stream
 * is live (picks up metadata edits such as a new title), every 5 seconds
 * while it waits to start, once a minute in a hidden tab, and no more once it
 * has ended. Each wait starts after the answer and has a random part of up to
 * 20 %, so viewers do not all ask at once. A tab that becomes visible again
 * asks at once.
 *
 * Only the first load can end in `notFound` or `error`: once a stream is on
 * screen, a failed refetch keeps it there, a refusal (404, 401, 403, 410)
 * included.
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
  const askRef = useRef<() => void>(() => {});

  useEffect(() => {
    setLoading(true);
    setError(null);
    setNotFound(false);
    setStream(null);
    if (!streamId) return;

    let last: StreamInfo | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let asking = false;
    let askAgain = false;
    /** No further answer can come: refused, not found, or unmounted. */
    let finished = false;

    async function fetchStream(id: string) {
      try {
        const info = grantId
          ? await viewerApi.getPublicStream(id, grantId)
          : await viewerApi.getStream(id);
        if (finished) return;
        last = info;
        setStream(info);
        setError(null);
      } catch (err) {
        if (finished) return;
        const status = err instanceof ApiError ? err.status : 0;
        if (last) {
          // A refetch that fails keeps the last stream. A share link that is
          // refused now (spent, expired, revoked) will not answer again.
          if (grantId && REFUSED.has(status)) finished = true;
        } else if (status === 404) {
          finished = true;
          setNotFound(true);
        } else {
          setError(err instanceof Error ? err.message : 'Failed to load stream');
        }
      }
      setLoading(false);
    }

    async function ask() {
      if (finished) return;
      if (asking) {
        askAgain = true;
        return;
      }
      clearTimeout(timer);
      asking = true;
      await fetchStream(streamId!);
      asking = false;
      if (askAgain) {
        askAgain = false;
        void ask();
      } else {
        schedule();
      }
    }

    function schedule() {
      clearTimeout(timer);
      if (finished || asking || last?.endedAt) return;
      const wait = document.hidden
        ? HIDDEN_POLL_MS
        : last?.active
          ? LIVE_POLL_MS
          : WAITING_POLL_MS;
      timer = setTimeout(() => void ask(), wait * (1 + Math.random() * 0.2));
    }

    const onVisibilityChange = () => {
      if (document.hidden) schedule();
      else void ask();
    };

    askRef.current = () => void ask();
    document.addEventListener('visibilitychange', onVisibilityChange);
    void ask();

    return () => {
      finished = true;
      clearTimeout(timer);
      askRef.current = () => {};
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  }, [streamId, grantId]);

  const refresh = useCallback(() => askRef.current(), []);

  return { stream, loading, error, notFound, refresh };
}
