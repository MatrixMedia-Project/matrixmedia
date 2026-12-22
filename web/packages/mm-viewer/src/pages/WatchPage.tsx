import { useParams, useSearchParams } from 'react-router-dom';
import { useCallback } from 'react';
import { useStream } from '../hooks/useStream';
import { useStreamConnection } from '../hooks/useStreamConnection';
import { ConnectionNotice } from '../components/ConnectionNotice';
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
  const { stream, loading, error, notFound, refresh } = useStream(streamId, grant);
  const connection = useStreamConnection(streamId, grant, stream, refresh);
  const { lk, paywallSats, onPaid } = connection;
  const lkCaptionSegments = useTranscriptionSegments(lk.room);
  // Live captions: LiveKit room segments when on that transport, else the
  // mm-switch control-channel segments the hook collected.
  const captionSegments =
    lkCaptionSegments.length > 0 ? lkCaptionSegments : lk.captionSegments;

  const handleVolumeChange = useCallback(
    (volume: number) => lk.setVolume(volume),
    [lk],
  );

  const handleMuteToggle = useCallback(
    (muted: boolean) => lk.setMuted(muted),
    [lk],
  );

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
        <StreamNotFound />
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

  return (
    <div className="mm-watch">
      <StreamHeader stream={stream} e2eeEnabled={lk.e2eeEnabled} />
      {paywallSats !== null && grant && streamId ? (
        <PaywallSheet
          kind="stream"
          targetId={streamId}
          grantId={grant}
          priceSats={paywallSats}
          onPaid={onPaid}
        />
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
      <ConnectionNotice connection={connection} viaLink={!!grant} />
      <ViewerControls onVolumeChange={handleVolumeChange} onMuteToggle={handleMuteToggle} />
      {streamId && <ShareButton streamId={streamId} grantId={grant ?? undefined} />}
      {streamId && stream.active && (
        <TipButton streamId={streamId} allowLightning={stream.allowLightningTips} />
      )}
    </div>
  );
}
