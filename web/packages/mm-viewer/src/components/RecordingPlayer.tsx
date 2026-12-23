import { useEffect, useMemo, useRef, useState, useCallback } from 'react';
import type HlsType from 'hls.js';
import type { RecordingInfo } from '../types';
import { ApiError } from '../api/ViewerApiClient';
import { captionLanguageLabel, pickCaptionTrack } from '../captions';

interface RecordingPlayerProps {
  recording: RecordingInfo;
  recordingUrl: string;
  autoPlay?: boolean;
  /**
   * Fetch the links again; asked before each new try to load a file that
   * failed. The links are signed for a limited time, so `recordingUrl` may be
   * another one when this settles. It may also be the same (links made within
   * an hour are equal), or this may fail: the file is loaded again all the same.
   */
  renewLinks?: () => Promise<void>;
}

/**
 * The pause before each automatic try to load the file again. The first comes
 * at once, because the usual reason is a link that has run out.
 */
const RETRY_PAUSES_MS = [0, 2_000, 5_000];
/** How long a try waits for new links before it goes on with those in hand. */
const RENEW_LIMIT_MS = 10_000;
/** Playback this far past the place of a failure has recovered from it. */
const RECOVERED_AFTER_S = 5;

const HLS_UNSUPPORTED = 'HLS playback not supported in this browser';

/** `work`, or a rejection after `ms`. */
function within<T>(work: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const limit = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error('timed out')), ms);
  });
  return Promise.race([work, limit]).finally(() => clearTimeout(timer));
}

/**
 * Why the file cannot be loaded, as far as anybody can tell: the browser does
 * not say, but the last answer to `renewLinks` does (null: it went well).
 */
function failureText(renewal: unknown): string {
  let why = 'The file is not available, or this browser cannot play it.';
  const status = renewal instanceof ApiError ? renewal.status : null;
  if (status === 404) {
    why = 'It is no longer available, or the link you opened is used up.';
  } else if (status === 401 || status === 402 || status === 403) {
    why = 'You no longer have access to it.';
  } else if (renewal !== null) {
    why = 'The server could not be reached. Check your connection and try again.';
  }
  return `Failed to load recording. ${why}`;
}

function formatTime(seconds: number): string {
  if (!isFinite(seconds) || seconds < 0) return '0:00';
  const total = Math.floor(seconds);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) {
    return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
  }
  return `${m}:${String(s).padStart(2, '0')}`;
}

function isHlsUrl(url: string): boolean {
  return /\.m3u8(\?.*)?$/i.test(url);
}

/**
 * Full recording player for the viewer.
 *
 * Wide layout: large video area, scrub bar, time display, volume slider and
 * download link. HLS streams play via Hls.js (falling back to native on
 * Safari); direct media files play via the native element.
 */
export function RecordingPlayer({
  recording,
  recordingUrl,
  autoPlay = false,
  renewLinks,
}: RecordingPlayerProps) {
  /** Where to go on after the next load, in seconds, and whether to play. */
  const resumeRef = useRef({ at: 0, play: false });
  /**
   * Automatic tries used up since the file last played on past a failure, or
   * the viewer last chose a place or pressed Play.
   */
  const triesRef = useRef(0);
  const failedAtRef = useRef(0);
  /** The try that waits or fetches links; every load of the file ends it. */
  const pendingTryRef = useRef<object | null>(null);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout>>(undefined);
  const renewalRef = useRef<unknown>(null);
  const renewLinksRef = useRef(renewLinks);
  renewLinksRef.current = renewLinks;
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const audioRef = useRef<HTMLAudioElement | null>(null);
  const hlsRef = useRef<HlsType | null>(null);

  const [playing, setPlaying] = useState(false);
  const [currentTime, setCurrentTime] = useState(0);
  const [duration, setDuration] = useState(
    recording.duration_ms ? recording.duration_ms / 1000 : 0,
  );
  const [volume, setVolume] = useState(1);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  /** Goes up to load the file again when its link stays the same. */
  const [reloads, setReloads] = useState(0);
  /** Goes up when hls.js has emptied the captions, to fetch them again. */
  const [captionReloads, setCaptionReloads] = useState(0);

  const isVideo =
    recording.media_type === 'video' || recording.media_type === 'screen';

  // Caption tracks from the recording API (`caption_urls`). Default to the
  // viewer's preferred language; null means captions off.
  const captionLangs = useMemo(
    () => Object.keys(recording.caption_urls ?? {}).sort(),
    [recording.caption_urls],
  );
  const [selectedLang, setSelectedLang] = useState<string | null>(() =>
    pickCaptionTrack(
      recording.caption_urls,
      typeof navigator !== 'undefined' ? [...navigator.languages] : [],
    ),
  );

  // Drive the active text track imperatively so the picker works in every
  // browser regardless of `default` attribute handling.
  const captionKey = captionLangs.join(',');
  const showCaptions = useCallback(() => {
    const video = videoRef.current;
    if (!video || !isVideo) return;
    const tracks = video.textTracks;
    for (let i = 0; i < tracks.length; i++) {
      const track = tracks[i];
      if (!track) continue;
      track.mode =
        selectedLang !== null &&
        track.language.toLowerCase() === selectedLang.toLowerCase()
          ? 'showing'
          : 'disabled';
    }
  }, [selectedLang, isVideo]);
  useEffect(showCaptions, [showCaptions, captionKey, captionReloads]);

  /**
   * Keep the place for after the next load. An element that has not loaded
   * since the last failure is at 0 and paused: what was kept before then stays.
   */
  const keepPlace = useCallback((media: HTMLMediaElement) => {
    if (media.currentTime > 0) resumeRef.current.at = media.currentTime;
    if (!media.paused) resumeRef.current.play = true;
  }, []);

  /** After a pause, fetch the links again and load the file again. */
  const tryAgain = useCallback((pauseMs: number) => {
    const thisTry = {};
    pendingTryRef.current = thisTry;
    setError(null);
    setLoading(true);
    retryTimerRef.current = setTimeout(() => {
      void within(Promise.resolve(renewLinksRef.current?.()), RENEW_LIMIT_MS)
        .then(
          () => null,
          (err: unknown) => err ?? new Error('no links'),
        )
        .then((renewal) => {
          renewalRef.current = renewal;
          // A new link has loaded the file already, or the page was left.
          if (pendingTryRef.current !== thisTry) return;
          setReloads((n) => n + 1);
        });
    }, pauseMs);
  }, []);

  /** The file cannot be loaded or played on: try again, or say so in the end. */
  const handleError = useCallback(() => {
    // Both hls.js and the element may report the same failure.
    if (pendingTryRef.current) return;
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    if (media) {
      keepPlace(media);
      media.pause();
    }
    failedAtRef.current = resumeRef.current.at;
    setPlaying(false);
    const pauseMs = RETRY_PAUSES_MS[triesRef.current];
    if (pauseMs === undefined) {
      setLoading(false);
      setError(failureText(renewalRef.current));
      return;
    }
    triesRef.current += 1;
    tryAgain(pauseMs);
  }, [isVideo, keepPlace, tryAgain]);

  const handleRetry = useCallback(() => {
    triesRef.current = 1;
    tryAgain(0);
  }, [tryAgain]);

  // Attach media source.
  useEffect(() => {
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    if (!media) return;

    pendingTryRef.current = null;
    setError(null);
    setLoading(true);

    // Tear down previous HLS instance.
    if (hlsRef.current) {
      hlsRef.current.destroy();
      hlsRef.current = null;
    }

    // Track whether this effect invocation has been cleaned up so the
    // async hls.js import does not attach to a stale element.
    let cancelled = false;

    if (isHlsUrl(recordingUrl)) {
      if (media.canPlayType('application/vnd.apple.mpegurl')) {
        media.src = recordingUrl;
      } else {
        // Lazy-load hls.js on demand so the main bundle stays small.
        import('hls.js')
          .then(({ default: Hls }) => {
            if (cancelled) return;
            if (Hls.isSupported()) {
              const hls = new Hls({ enableWorker: true });
              // Taking the element empties all its captions. A browser fetches
              // a file of captions once only, for each <track> element.
              hls.on(Hls.Events.MEDIA_ATTACHED, () =>
                setCaptionReloads((n) => n + 1),
              );
              hls.loadSource(recordingUrl);
              hls.attachMedia(media as HTMLVideoElement);
              hls.on(Hls.Events.ERROR, (_evt, data) => {
                if (data.fatal) handleError();
              });
              hlsRef.current = hls;
            } else {
              setError(HLS_UNSUPPORTED);
              setLoading(false);
            }
          })
          .catch(() => {
            if (!cancelled) handleError();
          });
      }
    } else {
      media.src = recordingUrl;
    }

    return () => {
      cancelled = true;
      pendingTryRef.current = null;
      clearTimeout(retryTimerRef.current);
      // Before hls.js lets go of the element, which then forgets it.
      keepPlace(media);
      if (hlsRef.current) {
        hlsRef.current.destroy();
        hlsRef.current = null;
      }
      media.pause();
      media.removeAttribute('src');
      media.load();
    };
  }, [recordingUrl, isVideo, reloads, handleError, keepPlace]);

  const handleLoaded = useCallback(() => {
    setLoading(false);
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    if (media && isFinite(media.duration) && media.duration > 0) {
      setDuration(media.duration);
    }
    showCaptions();
    const { at, play } = resumeRef.current;
    resumeRef.current = { at: 0, play: false };
    if (media && at > 0) media.currentTime = at;
    if (media && play) {
      media.play().then(
        () => setPlaying(true),
        () => setPlaying(false),
      );
    }
  }, [isVideo, showCaptions]);

  const handleTimeUpdate = useCallback(() => {
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    // While a place is kept for the next load, the element itself is at 0.
    if (!media || resumeRef.current.at > 0) return;
    setCurrentTime(media.currentTime);
    // Not as soon as the file has loaded: one that breaks at the same place
    // each time would be loaded for ever.
    if (media.currentTime > failedAtRef.current + RECOVERED_AFTER_S) {
      triesRef.current = 0;
    }
  }, [isVideo]);

  const handleEnded = useCallback(() => {
    setPlaying(false);
  }, []);

  const togglePlay = useCallback(async () => {
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    if (!media || error) return;
    try {
      if (playing) {
        media.pause();
        setPlaying(false);
      } else {
        // The file has loaded: a failure from here on is a new one.
        if (!loading) triesRef.current = 0;
        await media.play();
        setPlaying(true);
      }
    } catch (err) {
      setPlaying(false);
      // Loading the file again interrupts a start, and a file that cannot be
      // played reports itself.
      if (media.error || (err as Error | null)?.name === 'AbortError') return;
      setError(err instanceof Error ? err.message : 'Playback failed');
    }
  }, [playing, isVideo, error, loading]);

  const handleSeek = useCallback(
    (e: React.ChangeEvent<HTMLInputElement>) => {
      const media: HTMLMediaElement | null = isVideo
        ? videoRef.current
        : audioRef.current;
      const t = Number(e.target.value);
      if (media && isFinite(t)) {
        triesRef.current = 0;
        media.currentTime = t;
        setCurrentTime(t);
      }
    },
    [isVideo],
  );

  const handleVolume = useCallback(
    (e: React.ChangeEvent<HTMLInputElement>) => {
      const media: HTMLMediaElement | null = isVideo
        ? videoRef.current
        : audioRef.current;
      const v = Number(e.target.value);
      if (media) {
        media.volume = v;
        setVolume(v);
      }
    },
    [isVideo],
  );

  // Auto-play when loaded, if requested.
  useEffect(() => {
    if (!autoPlay || loading || error) return;
    const media: HTMLMediaElement | null = isVideo
      ? videoRef.current
      : audioRef.current;
    if (!media) return;
    void media
      .play()
      .then(() => setPlaying(true))
      .catch(() => {
        /* Browsers block autoplay with sound; user can click to start. */
      });
  }, [autoPlay, loading, error, isVideo]);

  const progressPct =
    duration > 0 ? Math.min(100, (currentTime / duration) * 100) : 0;

  return (
    <div
      className={`mm-rec-player ${isVideo ? 'mm-rec-player--video' : 'mm-rec-player--audio'}`}
    >
      <div className="mm-rec-player__media-wrap">
        {isVideo ? (
          <video
            ref={videoRef}
            className="mm-rec-player__video"
            playsInline
            onLoadedMetadata={handleLoaded}
            onTimeUpdate={handleTimeUpdate}
            onEnded={handleEnded}
            onError={handleError}
            onClick={togglePlay}
          >
            {captionLangs.map((lang) => (
              <track
                key={`${lang} ${captionReloads}`}
                kind="subtitles"
                srcLang={lang}
                label={captionLanguageLabel(lang)}
                src={recording.caption_urls?.[lang]}
              />
            ))}
          </video>
        ) : (
          <>
            <audio
              ref={audioRef}
              onLoadedMetadata={handleLoaded}
              onTimeUpdate={handleTimeUpdate}
              onEnded={handleEnded}
              onError={handleError}
            />
            <div className="mm-rec-player__audio-art">
              <svg
                width="96"
                height="96"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.5"
              >
                <path d="M9 18V5l12-2v13" />
                <circle cx="6" cy="18" r="3" />
                <circle cx="18" cy="16" r="3" />
              </svg>
            </div>
          </>
        )}
      </div>

      {error && (
        <div className="mm-rec-player__error" role="alert">
          {error}
          {error !== HLS_UNSUPPORTED && (
            <button
              type="button"
              className="mm-btn mm-btn--secondary"
              onClick={handleRetry}
            >
              Retry
            </button>
          )}
        </div>
      )}

      <div className="mm-rec-player__controls">
        <button
          type="button"
          className="mm-rec-player__play"
          onClick={togglePlay}
          disabled={loading || !!error}
          aria-label={playing ? 'Pause' : 'Play'}
        >
          {loading ? (
            <span className="mm-rec-player__spinner" />
          ) : playing ? (
            <svg
              width="18"
              height="18"
              viewBox="0 0 24 24"
              fill="currentColor"
            >
              <rect x="6" y="5" width="4" height="14" />
              <rect x="14" y="5" width="4" height="14" />
            </svg>
          ) : (
            <svg
              width="18"
              height="18"
              viewBox="0 0 24 24"
              fill="currentColor"
            >
              <polygon points="5,3 19,12 5,21" />
            </svg>
          )}
        </button>

        <div className="mm-rec-player__scrub">
          <input
            type="range"
            className="mm-rec-player__seek"
            min={0}
            max={duration || 0}
            step={0.1}
            value={currentTime}
            onChange={handleSeek}
            disabled={loading || !!error || duration <= 0}
            aria-label="Seek"
            style={
              {
                // eslint-disable-next-line @typescript-eslint/no-explicit-any
                '--mm-rec-progress': `${progressPct}%`,
              } as React.CSSProperties
            }
          />
        </div>

        <span className="mm-rec-player__time">
          {formatTime(currentTime)} / {formatTime(duration)}
        </span>

        <input
          type="range"
          className="mm-rec-player__volume"
          min={0}
          max={1}
          step={0.05}
          value={volume}
          onChange={handleVolume}
          aria-label="Volume"
        />

        {isVideo && captionLangs.length > 0 && (
          <label className="mm-rec-player__cc">
            <span className="mm-rec-player__cc-badge" aria-hidden="true">
              CC
            </span>
            <select
              className="mm-rec-player__cc-select"
              value={selectedLang ?? ''}
              onChange={(e) =>
                setSelectedLang(e.target.value === '' ? null : e.target.value)
              }
              aria-label="Subtitle language"
            >
              <option value="">Off</option>
              {captionLangs.map((lang) => (
                <option key={lang} value={lang}>
                  {captionLanguageLabel(lang)}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>
    </div>
  );
}
