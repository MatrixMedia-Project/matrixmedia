import { useParams, useSearchParams } from 'react-router-dom';
import { useCallback, useEffect, useMemo, useState } from 'react';
import { useRecording } from '../hooks/useRecording';
import { RecordingPlayer } from '../components/RecordingPlayer';
import { PaywallSheet } from '../components/PaywallSheet';
import { JOIN_AGAIN_MS, PAID_BUT_GONE, PAID_BUT_TROUBLE } from '../api/paidButOutside';
import { getPaywallToken } from '../api/paywallToken';
import type { RecordingInfo } from '../types';

function formatDuration(ms: number): string {
  const total = Math.floor(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) return `${h}h ${m}m ${s}s`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
}

function formatDate(iso: string): string {
  try {
    return new Date(iso).toLocaleString();
  } catch {
    return iso;
  }
}

function shortHost(userId: string): string {
  const m = /^@?([^:]+)/.exec(userId);
  return m?.[1] ?? userId;
}

/**
 * The link to play: the MP4 copy when there is one, else `playback_url`.
 * Links are used exactly as sent, because a signature in the query part covers
 * them. Only an `mxc://` address, which no browser can open, is rewritten.
 */
function playableUrl(recording: RecordingInfo): string | null {
  const url = recording.mp4_url || recording.playback_url || recording.mxc_url;
  if (!url) return null;
  const mxc = /^mxc:\/\/([^/]+)\/(.+)$/.exec(url);
  return mxc ? `/_matrix/client/v1/media/download/${mxc[1]}/${mxc[2]}` : url;
}

/**
 * Page at /recording/:recordingId -- full VoD player for a single recording.
 */
export function RecordingPage() {
  const { recordingId } = useParams<{ recordingId: string }>();
  const [searchParams] = useSearchParams();
  const grant = searchParams.get('grant');
  const [paywallToken, setPaywallToken] = useState<string | null>(() =>
    grant && recordingId
      ? getPaywallToken('recording', recordingId, grant)
      : null,
  );
  const {
    recording,
    loading,
    error,
    notFound,
    subscribersOnly,
    reload,
    renewLinks,
  } = useRecording(recordingId, grant, paywallToken);
  const [copied, setCopied] = useState(false);

  // Whoever has paid does not have to find out that loading the page again helps.
  const paidButTrouble = !!paywallToken && error !== null;
  useEffect(() => {
    if (!paidButTrouble) return;
    const timer = window.setTimeout(reload, JOIN_AGAIN_MS);
    return () => window.clearTimeout(timer);
  }, [paidButTrouble, reload]);

  const playbackUrl = useMemo(
    () => (recording ? playableUrl(recording) : null),
    [recording],
  );

  const shareUrl = useMemo(() => {
    if (!recordingId) return '';
    const url = `${window.location.origin}/_mm/viewer/recording/${encodeURIComponent(recordingId)}`;
    return grant ? `${url}?grant=${encodeURIComponent(grant)}` : url;
  }, [recordingId, grant]);

  const handleCopy = useCallback(async () => {
    try {
      await navigator.clipboard.writeText(shareUrl);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch {
      // fallback
      const ta = document.createElement('textarea');
      ta.value = shareUrl;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand('copy');
      document.body.removeChild(ta);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    }
  }, [shareUrl]);

  if (loading) {
    return (
      <div className="mm-watch">
        <div className="mm-watch__loading">
          <div className="mm-spinner" />
          <p>Loading recording...</p>
        </div>
      </div>
    );
  }

  if (notFound) {
    return (
      <div className="mm-watch">
        <div className="mm-not-found">
          <div className="mm-not-found__icon">
            <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5">
              <circle cx="12" cy="12" r="10" />
              <line x1="12" y1="8" x2="12" y2="12" />
              <line x1="12" y1="16" x2="12.01" y2="16" />
            </svg>
          </div>
          <h2 className="mm-not-found__title">Recording not found</h2>
          <p className="mm-not-found__text">
            {paywallToken ? (
              PAID_BUT_GONE
            ) : (
              <>
                The recording <code>{recordingId}</code> does not exist.
              </>
            )}
          </p>
        </div>
      </div>
    );
  }

  if (subscribersOnly) {
    return (
      <div className="mm-watch">
        <div className="mm-rec-page__unavailable">
          <p>This recording is for subscribers.</p>
        </div>
      </div>
    );
  }

  if (error) {
    return (
      <div className="mm-watch">
        <div className="mm-watch__error">
          <p>{paidButTrouble ? PAID_BUT_TROUBLE : `Error: ${error}`}</p>
        </div>
      </div>
    );
  }

  if (!recording) return null;

  const isReady = recording.status === 'ready';
  const priceSats = recording.paywall_price_sats ?? null;
  // A priced recording comes without playable links until it is paid. The
  // access token is the proof of payment and does not run out, so whoever
  // holds one is never asked again: links missing even so are the server's
  // problem, not a reason to charge twice.
  const pricedWithoutLink =
    !!grant && isReady && !playbackUrl && priceSats !== null && priceSats > 0;
  const needsPaywall = pricedWithoutLink && !paywallToken;

  return (
    <div className="mm-watch">
      <header className="mm-rec-page__header">
        <h1 className="mm-rec-page__title">
          {recording.title || '(untitled recording)'}
        </h1>
        <div className="mm-rec-page__meta">
          <span>Hosted by {shortHost(recording.host_user_id)}</span>
          <span>·</span>
          <span>{formatDate(recording.created_at)}</span>
          {!!recording.duration_ms && (
            <>
              <span>·</span>
              <span>{formatDuration(recording.duration_ms)}</span>
            </>
          )}
        </div>
      </header>

      {needsPaywall && grant && recordingId && priceSats !== null ? (
        <PaywallSheet
          kind="recording"
          targetId={recordingId}
          grantId={grant}
          priceSats={priceSats}
          onPaid={setPaywallToken}
        />
      ) : isReady && playbackUrl ? (
        <RecordingPlayer
          recording={recording}
          recordingUrl={playbackUrl}
          renewLinks={renewLinks}
        />
      ) : (
        <div className="mm-rec-page__unavailable">
          {recording.status === 'processing' && (
            <p>Recording is still processing. Please check back soon.</p>
          )}
          {recording.status === 'recording' && (
            <p>Recording is still in progress.</p>
          )}
          {recording.status === 'failed' && (
            <p>This recording failed to process.</p>
          )}
          {pricedWithoutLink && (
            <>
              <p>
                You have already paid for this recording, but the server did
                not send a playable file. If this does not change, contact the
                host.
              </p>
              <button
                type="button"
                className="mm-btn mm-btn--secondary"
                onClick={reload}
              >
                Check again
              </button>
            </>
          )}
          {isReady && !playbackUrl && !pricedWithoutLink && (
            <p>
              {recording.min_tier_level
                ? 'This recording is for subscribers.'
                : 'No playback URL is available for this recording.'}
            </p>
          )}
        </div>
      )}

      {recording.summary && (
        <section className="mm-rec-page__summary" aria-label="Summary">
          <h2 className="mm-rec-page__summary-title">Summary</h2>
          <p className="mm-rec-page__summary-text">{recording.summary}</p>
        </section>
      )}

      <div className="mm-rec-page__actions">
        <button
          type="button"
          className="mm-btn mm-btn--secondary"
          onClick={handleCopy}
        >
          {copied ? 'Copied!' : 'Share'}
        </button>
        {playbackUrl && (
          <a
            href={playbackUrl}
            download
            className="mm-btn mm-btn--secondary"
            rel="noopener noreferrer"
          >
            Download
          </a>
        )}
      </div>
    </div>
  );
}
