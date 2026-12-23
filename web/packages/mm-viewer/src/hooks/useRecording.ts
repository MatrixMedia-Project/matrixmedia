import { useCallback, useEffect, useRef, useState } from 'react';
import type { RecordingInfo } from '../types';
import { viewerApi, ApiError } from '../api/ViewerApiClient';

interface UseRecordingResult {
  recording: RecordingInfo | null;
  loading: boolean;
  error: string | null;
  notFound: boolean;
  /** The recording is only for subscribers of a tier. */
  subscribersOnly: boolean;
  /** Ask the server for the recording again. */
  reload: () => void;
  /**
   * Fetch the links again behind the recording on screen, which stays when
   * that fails (a single-use share link answers only once); the promise then
   * rejects.
   */
  renewLinks: () => Promise<void>;
}

/**
 * Fetches a single recording by id. With a share `grantId` (from a
 * `?grant=` share link), the recording comes from the anonymous
 * public-view endpoint instead of the member GET. `accessToken` is the
 * settled Lightning paywall token for priced recordings; without it a
 * priced recording comes back with its playable URLs withheld.
 */
export function useRecording(
  recordingId: string | undefined,
  grantId?: string | null,
  accessToken?: string | null,
): UseRecordingResult {
  const [recording, setRecording] = useState<RecordingInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [notFound, setNotFound] = useState(false);
  const [subscribersOnly, setSubscribersOnly] = useState(false);
  const [round, setRound] = useState(0);
  const reload = useCallback(() => setRound((n) => n + 1), []);
  const renewRef = useRef<() => Promise<void>>(async () => {});
  const renewLinks = useCallback(() => renewRef.current(), []);

  useEffect(() => {
    if (!recordingId) {
      setLoading(false);
      return;
    }

    let cancelled = false;
    setLoading(true);
    setError(null);
    setNotFound(false);
    setSubscribersOnly(false);
    setRecording(null);

    const fetchRecording = () =>
      grantId
        ? viewerApi.getPublicRecording(recordingId, grantId, accessToken)
        : viewerApi.getRecording(recordingId);
    renewRef.current = () =>
      fetchRecording().then((info) => {
        if (!cancelled) setRecording(info);
      });

    void fetchRecording()
      .then((info) => {
        if (!cancelled) setRecording(info);
      })
      .catch((err) => {
        if (cancelled) return;
        if (err instanceof ApiError && err.status === 404) {
          setNotFound(true);
        } else if (err instanceof ApiError && err.status === 402) {
          // A missing Lightning payment is no error here: it is answered
          // with the recording without its links.
          setSubscribersOnly(true);
        } else {
          setError(err instanceof Error ? err.message : 'Failed to load recording');
        }
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    return () => {
      cancelled = true;
    };
  }, [recordingId, grantId, accessToken, round]);

  return {
    recording,
    loading,
    error,
    notFound,
    subscribersOnly,
    reload,
    renewLinks,
  };
}
