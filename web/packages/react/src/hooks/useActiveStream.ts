import { useEffect, useState } from "react";
import type { StreamSummary } from "@matrixmedia/client";
import { useMMClient } from "./useMMClient";

/** Options for {@link useActiveStream}. */
export interface UseActiveStreamOptions {
  /**
   * Wait between two requests in milliseconds, plus a random part of up to
   * 20 %. Defaults to 5000. A hidden tab waits at least a minute.
   */
  pollMs?: number;
}

const HIDDEN_POLL_MS = 60_000;

/** Return shape of {@link useActiveStream}. */
export interface UseActiveStreamResult {
  /** The currently-live stream in the room, or null when none is live. */
  stream: StreamSummary | null;
  loading: boolean;
  error: Error | null;
}

/**
 * Poll a room for its live stream. Returns the first stream with
 * `status === "active"` (nullable), and asks again `pollMs` after each answer:
 * never two requests at once, once a minute in a hidden tab, and at once when
 * the tab is visible again. Stops on unmount.
 */
export function useActiveStream(
  roomId: string,
  { pollMs = 5000 }: UseActiveStreamOptions = {},
): UseActiveStreamResult {
  const client = useMMClient();
  const [stream, setStream] = useState<StreamSummary | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<Error | null>(null);

  useEffect(() => {
    let cancelled = false;
    let asking = false;
    let askAgain = false;
    let timer: ReturnType<typeof setTimeout> | undefined;

    const schedule = () => {
      clearTimeout(timer);
      if (cancelled || asking) return;
      const wait = document.hidden ? Math.max(pollMs, HIDDEN_POLL_MS) : pollMs;
      timer = setTimeout(() => void poll(), wait * (1 + Math.random() * 0.2));
    };

    const poll = async () => {
      if (asking) {
        askAgain = true;
        return;
      }
      clearTimeout(timer);
      asking = true;
      try {
        const rows = await client.listRoomStreams(roomId);
        if (cancelled) return;
        setStream(rows.find((s) => s.status === "active") ?? null);
        setError(null);
      } catch (err) {
        if (cancelled) return;
        setError(err instanceof Error ? err : new Error(String(err)));
      } finally {
        asking = false;
      }
      setLoading(false);
      if (askAgain) {
        askAgain = false;
        void poll();
      } else {
        schedule();
      }
    };

    const onVisibilityChange = () => {
      if (document.hidden) schedule();
      else void poll();
    };

    document.addEventListener("visibilitychange", onVisibilityChange);
    void poll();

    return () => {
      cancelled = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [client, roomId, pollMs]);

  return { stream, loading, error };
}
