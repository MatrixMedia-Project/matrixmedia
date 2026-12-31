import { useParams, useSearchParams } from 'react-router-dom';
import { useCallback, useEffect, useState } from 'react';
import { needsPayment, whyRefused, WhyStopped } from '../components/WhyStopped';
import { useStream } from '../hooks/useStream';
import { useGuestSeat } from '../hooks/useGuestSeat';
import { useLiveKitViewer } from '../hooks/useLiveKitViewer';
import { usePaidReturn } from '../hooks/usePaidReturn';
import { mmClient } from '../api/mmClient';
import {
  clearPaywallToken,
  getPaywallToken,
} from '../api/paywallToken';
import { JOIN_AGAIN_MS, PAID_BUT_GONE, whyGone, willPass } from '../api/paidButOutside';
import { PaywallSheet } from '../components/PaywallSheet';
import { AudioVisualizer } from '../components/AudioVisualizer';
import { VideoPlayer } from '../components/VideoPlayer';
import { ViewerControls } from '../components/ViewerControls';

/**
 * Minimal embed page at /embed/:streamId.
 *
 * No header, no share button. Just the visualizer and volume controls.
 * Fills container completely. Supports ?theme=light query param, and
 * ?grant= for anonymous share-link viewing.
 */
export function EmbedPage() {
  const { streamId } = useParams<{ streamId: string }>();
  const [searchParams] = useSearchParams();
  const theme = searchParams.get('theme');
  const grant = searchParams.get('grant');
  const { stream, loading, notFound } = useStream(streamId, grant);
  const lk = useLiveKitViewer();
  const joinAsGuest = useGuestSeat(streamId, grant);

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

  // Apply theme to document
  useEffect(() => {
    if (theme === 'light') {
      document.documentElement.setAttribute('data-theme', 'light');
    } else {
      document.documentElement.removeAttribute('data-theme');
    }
    return () => {
      document.documentElement.removeAttribute('data-theme');
    };
  }, [theme]);

  const [joinError, setJoinError] = useState<unknown>(null);
  const [attempt, setAttempt] = useState(0);
  /** They have paid, and the join is tried again by itself. */
  const [waiting, setWaiting] = useState<string | null>(null);

  // Connect to LiveKit when stream is active
  useEffect(() => {
    if (!stream?.active || !streamId || lk.connected || needsPaywall) return;

    let cancelled = false;
    let again: number | undefined;

    // One join call for the first join and for every rejoin: when mm-switch
    // moves this viewer off its node while the stream is still live, the
    // viewer asks again and is placed on a node that has the stream.
    const fetchJoin = async () => {
      try {
        return await (grant
          ? joinAsGuest(paywallToken ?? undefined)
          : mmClient.joinStream(streamId!));
      } catch (err) {
        // A stored token the server no longer honors (link revoked and
        // re-minted, price raised beyond a fresh claim) comes back as
        // MM_PAYMENT_REQUIRED: drop it and show the paywall again.
        if (grant && needsPayment(err) && !cancelled) {
          clearPaywallToken('stream', streamId!, grant);
          setPaywallToken(null);
          setPaywallRejected(true);
        }
        throw err;
      }
    };

    async function joinStream() {
      setJoinError(null);
      let joined = false;
      try {
        const joinResp = await fetchJoin();
        joined = true;
        if (!cancelled) {
          // As in WatchPage: anonymous joins authenticate the offer by
          // grant, for the fleet viewer proxy.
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
          setWaiting(null);
        }
      } catch (err) {
        const passing = !joined && paywallToken ? willPass(err) : null;
        if (cancelled) return;
        setWaiting(passing);
        if (passing) again = window.setTimeout(() => setAttempt((n) => n + 1), JOIN_AGAIN_MS);
        // Surface the failure instead of the silent idle screen.
        else if (!needsPayment(err)) setJoinError(err);
      }
    }

    void joinStream();

    return () => {
      cancelled = true;
      window.clearTimeout(again);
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

  const handleVolumeChange = useCallback(
    (volume: number) => lk.setVolume(volume),
    [lk],
  );

  const handleMuteToggle = useCallback(
    (muted: boolean) => lk.setMuted(muted),
    [lk],
  );

  // A link whose payment no longer counts has led to the paywall instead.
  const lost = needsPayment(lk.lost) ? null : lk.lost;
  const paidReturn = usePaidReturn(lost, !!paywallToken, () => lk.comeBack());
  const tryAgain = () => (lost ? lk.comeBack() : setAttempt((n) => n + 1));

  if (loading) {
    return (
      <div className="mm-embed">
        <div className="mm-embed__loading">
          <div className="mm-spinner" />
        </div>
      </div>
    );
  }

  if (notFound || !stream) {
    return (
      <div className="mm-embed mm-embed--empty">
        <p>{notFound && paywallToken ? PAID_BUT_GONE : 'Stream not available'}</p>
      </div>
    );
  }

  if (!stream.active && stream.endedAt) {
    return (
      <div className="mm-embed mm-embed--ended">
        <p>Stream has ended</p>
      </div>
    );
  }

  // The first join was refused, or the picture stopped and coming back was.
  const refused = lost ?? joinError;
  const refusal = (paywallToken && whyGone(refused)) || whyRefused(refused, !!grant);
  if (refusal) {
    return (
      <div className="mm-embed mm-embed--ended">
        <WhyStopped text={refusal} onRetry={tryAgain} />
      </div>
    );
  }

  if (needsPaywall && grant && streamId && priceSats !== null) {
    return (
      <div className="mm-embed">
        <PaywallSheet
          kind="stream"
          targetId={streamId}
          grantId={grant}
          priceSats={priceSats}
          onPaid={(token) => {
            setPaywallRejected(false);
            setPaywallToken(token);
          }}
        />
      </div>
    );
  }

  if (lost) {
    return (
      <div className="mm-embed mm-embed--ended">
        <WhyStopped text={paidReturn ?? 'The connection was lost.'} onRetry={tryAgain} />
      </div>
    );
  }

  return (
    <div className="mm-embed">
      {lk.videoElement ? (
        <VideoPlayer videoElement={lk.videoElement} isScreenShare={lk.isScreenShare} />
      ) : (
        <AudioVisualizer analyserNode={lk.analyserNode} active={stream.active && lk.connected} />
      )}
      {lk.reconnecting && <p className="mm-embed__error">Reconnecting...</p>}
      {waiting && (
        <p className="mm-embed__error" role="status">
          {waiting}
        </p>
      )}
      {joinError != null && (
        <p className="mm-embed__error">
          Could not join stream: {joinError instanceof Error ? joinError.message : 'unknown error'}
        </p>
      )}
      {lk.error && <p className="mm-embed__error">Connection error: {lk.error}</p>}
      <ViewerControls onVolumeChange={handleVolumeChange} onMuteToggle={handleMuteToggle} />
    </div>
  );
}
