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
import { JOIN_AGAIN_MS, whyGone, willPass } from '../api/paidButOutside';
import { PaywallSheet } from '../components/PaywallSheet';
import { StreamHeader } from '../components/StreamHeader';
import { AudioVisualizer } from '../components/AudioVisualizer';
import { VideoPlayer } from '../components/VideoPlayer';
import { LiveCaptions, useTranscriptionSegments } from '../components/LiveCaptions';
import { ViewerControls } from '../components/ViewerControls';
import { ShareButton } from '../components/ShareButton';
import { TipButton } from '../components/TipButton';
import { StreamEnded } from '../components/StreamEnded';
import { StreamNotFound } from '../components/StreamNotFound';

/**
 * Full watch page at /watch/:streamId.
 *
 * Shows stream info, connects to LiveKit when stream is active, displays
 * visualizer and controls, and handles ended/not-found states.
 */
export function WatchPage() {
  const { streamId } = useParams<{ streamId: string }>();
  const [searchParams] = useSearchParams();
  const grant = searchParams.get('grant');
  const { stream, loading, error, notFound } = useStream(streamId, grant);
  const lk = useLiveKitViewer();
  const joinAsGuest = useGuestSeat(streamId, grant);
  const lkCaptionSegments = useTranscriptionSegments(lk.room);
  // Live captions: LiveKit room segments when on that transport, else the
  // mm-switch control-channel segments the hook collected.
  const captionSegments =
    lkCaptionSegments.length > 0 ? lkCaptionSegments : lk.captionSegments;
  // Join/connect failures must be visible: swallowing them rendered the
  // same silent idle screen as an empty room, hiding real breakage.
  const [joinError, setJoinError] = useState<unknown>(null);
  const [attempt, setAttempt] = useState(0);
  /** They have paid, and the join is tried again by itself. */
  const [waiting, setWaiting] = useState<string | null>(null);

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

  // Connect to LiveKit when stream becomes active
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
          setWaiting(null);
        }
      } catch (err) {
        const passing = !joined && paywallToken ? willPass(err) : null;
        if (cancelled) return;
        setWaiting(passing);
        if (passing) again = window.setTimeout(() => setAttempt((n) => n + 1), JOIN_AGAIN_MS);
        // The join may fail if auth is required (member path) or the media
        // path is broken. The failure is visible instead of a silent idle
        // screen; one that asks for a payment has led to the paywall.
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
      <div className="mm-watch">
        <div className="mm-watch__loading">
          <div className="mm-spinner" />
          <p>Loading stream...</p>
        </div>
      </div>
    );
  }

  if (notFound) {
    return (
      <div className="mm-watch">
        <StreamNotFound paid={!!paywallToken} />
      </div>
    );
  }

  if (error) {
    return (
      <div className="mm-watch">
        <div className="mm-watch__error">
          <p>Error: {error}</p>
        </div>
      </div>
    );
  }

  if (!stream) {
    return null;
  }

  // Stream has ended
  if (!stream.active && stream.endedAt) {
    return (
      <div className="mm-watch">
        <StreamEnded
          title={stream.title}
          hostDisplayName={stream.hostDisplayName}
          startedAt={stream.startedAt}
          endedAt={stream.endedAt}
        />
      </div>
    );
  }

  // The first join was refused, or the picture stopped and coming back was.
  const refused = lost ?? joinError;
  const refusal = (paywallToken && whyGone(refused)) || whyRefused(refused, !!grant);
  if (refusal) {
    return (
      <div className="mm-watch">
        <WhyStopped text={refusal} onRetry={tryAgain} />
      </div>
    );
  }

  return (
    <div className="mm-watch">
      <StreamHeader stream={stream} e2eeEnabled={lk.e2eeEnabled} />
      {needsPaywall && grant && streamId && priceSats !== null ? (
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
      ) : lost ? (
        <WhyStopped text={paidReturn ?? 'The connection was lost.'} onRetry={tryAgain} />
      ) : (
        <div className="mm-watch__media">
          {lk.videoElement ? (
            <VideoPlayer videoElement={lk.videoElement} isScreenShare={lk.isScreenShare} />
          ) : (
            <AudioVisualizer analyserNode={lk.analyserNode} active={stream.active && lk.connected} />
          )}
          <LiveCaptions segments={captionSegments} />
        </div>
      )}
      {lk.reconnecting && (
        <p className="mm-watch__reconnecting">Reconnecting...</p>
      )}
      {waiting && (
        <p className="mm-watch__lk-error" role="status">
          {waiting}
        </p>
      )}
      {joinError != null && (
        <p className="mm-watch__lk-error">
          Could not join stream: {joinError instanceof Error ? joinError.message : 'unknown error'}
        </p>
      )}
      {lk.error && (
        <p className="mm-watch__lk-error">Connection error: {lk.error}</p>
      )}
      <ViewerControls onVolumeChange={handleVolumeChange} onMuteToggle={handleMuteToggle} />
      {streamId && <ShareButton streamId={streamId} grantId={grant ?? undefined} />}
      {streamId && stream.active && (
        <TipButton streamId={streamId} allowLightning={stream.allowLightningTips} />
      )}
    </div>
  );
}
