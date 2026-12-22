import { useParams, useSearchParams } from 'react-router-dom';
import { useCallback, useEffect } from 'react';
import { useStream } from '../hooks/useStream';
import { useStreamConnection } from '../hooks/useStreamConnection';
import { ConnectionNotice } from '../components/ConnectionNotice';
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
  const { stream, loading, notFound, refresh } = useStream(streamId, grant);
  const connection = useStreamConnection(streamId, grant, stream, refresh);
  const { lk, paywallSats, onPaid } = connection;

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
        <p>Stream not available</p>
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

  if (paywallSats !== null && grant && streamId) {
    return (
      <div className="mm-embed">
        <PaywallSheet
          kind="stream"
          targetId={streamId}
          grantId={grant}
          priceSats={paywallSats}
          onPaid={onPaid}
        />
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
      <ConnectionNotice connection={connection} viaLink={!!grant} />
      <ViewerControls onVolumeChange={handleVolumeChange} onMuteToggle={handleMuteToggle} />
    </div>
  );
}
