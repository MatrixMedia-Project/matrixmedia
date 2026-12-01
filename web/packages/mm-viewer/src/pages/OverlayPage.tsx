import { useEffect, useRef, useState } from 'react';
import { useParams } from 'react-router-dom';

/**
 * OBS overlay page at /overlay/:token (Twitch P0 #5, TWITCH-60).
 *
 * Transparent, credential-free: the URL token is the only auth, events
 * arrive over the token-authed SSE stream. Designed for an OBS browser
 * source — no session, no localStorage, auto-reconnect with backoff.
 * A revoked/rotated token ends the stream server-side; the page then
 * renders nothing.
 */

export interface OverlayEventPayload {
  donor_display_name?: string;
  amount_cents?: number;
  currency?: string;
  message?: string;
  tier?: string;
  stream_id?: string;
}

export interface OverlaySettings {
  theme?: string;
  sound?: boolean;
  min_amount_cents?: number;
  goal_label?: string;
  goal_amount_cents?: number;
  goal_current_cents?: number;
}

interface OverlayEvent {
  id: number;
  kind: 'tip' | 'subscription' | 'test' | string;
  payload: OverlayEventPayload;
  settings?: OverlaySettings;
}

const ALERT_VISIBLE_MS = 6000;
const MAX_SUPPORTERS = 5;

function formatAmount(cents: number, currency = 'usd'): string {
  const symbol = currency.toLowerCase() === 'usd' ? '$' : currency.toUpperCase();
  return `${symbol}${(cents / 100).toFixed(2)}`;
}

/** Parse one SSE `data:` JSON line into an overlay event (null when junk). */
export function parseOverlayEvent(data: string): OverlayEvent | null {
  try {
    const v = JSON.parse(data) as OverlayEvent;
    if (typeof v.id !== 'number' || typeof v.kind !== 'string') return null;
    return v;
  } catch {
    return null;
  }
}

export function OverlayPage() {
  const { token } = useParams<{ token: string }>();
  const [alert, setAlert] = useState<OverlayEvent | null>(null);
  const [supporters, setSupporters] = useState<OverlayEventPayload[]>([]);
  const [settings, setSettings] = useState<OverlaySettings>({});
  const [sessionTipsCents, setSessionTipsCents] = useState(0);
  const queueRef = useRef<OverlayEvent[]>([]);
  const showingRef = useRef(false);
  const audioRef = useRef<HTMLAudioElement | null>(null);

  useEffect(() => {
    document.documentElement.setAttribute('data-overlay', 'true');
    return () => document.documentElement.removeAttribute('data-overlay');
  }, []);

  useEffect(() => {
    if (!token) return;
    let source: EventSource | null = null;
    let retryMs = 1000;
    let closed = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;

    const showNext = () => {
      const next = queueRef.current.shift();
      if (!next) {
        showingRef.current = false;
        return;
      }
      showingRef.current = true;
      setAlert(next);
      if (next.settings?.sound !== false && audioRef.current) {
        // play() may return undefined in some engines; both are fine here.
        audioRef.current.play()?.catch(() => undefined);
      }
      setTimeout(() => {
        setAlert((cur) => (cur?.id === next.id ? null : cur));
        showNext();
      }, ALERT_VISIBLE_MS);
    };

    const handle = (raw: string) => {
      const ev = parseOverlayEvent(raw);
      if (!ev) return;
      if (ev.settings) setSettings(ev.settings);
      if (ev.kind === 'tip') {
        setSupporters((prev) => [ev.payload, ...prev].slice(0, MAX_SUPPORTERS));
        setSessionTipsCents((sum) => sum + (ev.payload.amount_cents ?? 0));
      }
      queueRef.current.push(ev);
      if (!showingRef.current) showNext();
    };

    const connect = () => {
      if (closed) return;
      source = new EventSource(`/_mm/client/v1/overlay/${encodeURIComponent(token)}/events`);
      for (const kind of ['tip', 'subscription', 'test']) {
        source.addEventListener(kind, (e) => handle((e as MessageEvent).data as string));
      }
      source.onopen = () => {
        retryMs = 1000;
      };
      source.onerror = () => {
        source?.close();
        if (closed) return;
        retryTimer = setTimeout(connect, retryMs);
        retryMs = Math.min(retryMs * 2, 15000);
      };
    };
    connect();
    return () => {
      closed = true;
      if (retryTimer) clearTimeout(retryTimer);
      source?.close();
    };
  }, [token]);

  const goalAmount = settings.goal_amount_cents ?? 0;
  const goalCurrent = (settings.goal_current_cents ?? 0) + sessionTipsCents;
  const goalPct = goalAmount > 0 ? Math.min(100, (goalCurrent / goalAmount) * 100) : 0;

  return (
    <div className="mm-overlay" data-theme={settings.theme ?? 'default'}>
      {/* Optional alert chime; creators replace the file in their own pack. */}
      <audio ref={audioRef} src="/_mm/viewer/overlay-alert.mp3" preload="auto" />
      {alert && (
        <div key={alert.id} className={`mm-overlay-alert mm-overlay-alert--${alert.payload.tier ?? 'blue'}`}>
          <div className="mm-overlay-alert__title">
            {alert.kind === 'subscription'
              ? `${alert.payload.donor_display_name ?? 'Someone'} subscribed!`
              : `${alert.payload.donor_display_name ?? 'Someone'} tipped ${formatAmount(alert.payload.amount_cents ?? 0, alert.payload.currency)}`}
          </div>
          {alert.payload.message && (
            <div className="mm-overlay-alert__message">{alert.payload.message}</div>
          )}
        </div>
      )}
      {supporters.length > 0 && (
        <div className="mm-overlay-supporters">
          <div className="mm-overlay-supporters__title">Latest supporters</div>
          {supporters.map((s, i) => (
            <div key={i} className="mm-overlay-supporters__row">
              <span>{s.donor_display_name ?? 'Anonymous'}</span>
              <span>{formatAmount(s.amount_cents ?? 0, s.currency)}</span>
            </div>
          ))}
        </div>
      )}
      {goalAmount > 0 && (
        <div className="mm-overlay-goal">
          <div className="mm-overlay-goal__label">
            {settings.goal_label ?? 'Goal'} — {formatAmount(goalCurrent)} / {formatAmount(goalAmount)}
          </div>
          <div className="mm-overlay-goal__bar">
            <div className="mm-overlay-goal__fill" style={{ width: `${goalPct}%` }} />
          </div>
        </div>
      )}
    </div>
  );
}
