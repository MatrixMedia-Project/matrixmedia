import { useCallback, useEffect, useState, type FormEvent } from 'react';
import {
  createMyOverlayToken,
  getMyOverlayToken,
  overlayUrl,
  putMyOverlayConfig,
  revokeMyOverlayToken,
  rotateMyOverlayToken,
  sendMyOverlayTestAlert,
  type OverlaySettings,
  type OverlayTokenView,
} from '../api/CreatorApiClient';
import { PageHeader } from '../components/PageHeader';
import { ConfirmDialog } from '../ui/ConfirmDialog';

/**
 * Creator Studio → Overlay (Twitch P0 #5, TWITCH-61).
 *
 * One OBS browser-source URL per creator. The full URL is shown only in
 * this tab right after create/rotate — afterwards the server will only
 * ever show the masked token, so the page treats the revealed URL as
 * copy-now-or-lose-it (same rule as the ingest key).
 */
export function MyOverlay() {
  const [view, setView] = useState<OverlayTokenView | null>(null);
  const [revealedUrl, setRevealedUrl] = useState<string | null>(null);
  const [settings, setSettings] = useState<OverlaySettings>({});
  const [kinds, setKinds] = useState<string[]>(['tip', 'subscription', 'test']);
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  const [confirming, setConfirming] = useState<'rotate' | 'revoke' | null>(null);

  const load = useCallback(async () => {
    try {
      const v = await getMyOverlayToken();
      setView(v);
      setSettings(v.settings ?? {});
      if (v.kinds?.length) setKinds(v.kinds);
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Failed to load overlay');
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function onCreate() {
    setBusy(true);
    setError('');
    setMessage('');
    try {
      const r = await createMyOverlayToken();
      setView(r);
      setRevealedUrl(r.overlay_path ? overlayUrl(r.overlay_path) : null);
      setMessage('Overlay URL created. Copy it into OBS now — it will not be shown again.');
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Create failed');
    } finally {
      setBusy(false);
    }
  }

  async function onRotate() {
    setBusy(true);
    setError('');
    setMessage('');
    try {
      const r = await rotateMyOverlayToken();
      setView(r);
      setRevealedUrl(r.overlay_path ? overlayUrl(r.overlay_path) : null);
      setConfirming(null);
      setMessage('Overlay URL rotated. The old URL stopped working; copy the new one now.');
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Rotate failed');
    } finally {
      setBusy(false);
    }
  }

  async function onRevoke() {
    setBusy(true);
    setError('');
    setMessage('');
    try {
      await revokeMyOverlayToken();
      setRevealedUrl(null);
      setConfirming(null);
      setMessage('Overlay token revoked. Any open overlay will disconnect within seconds.');
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Revoke failed');
    } finally {
      setBusy(false);
    }
  }

  async function onSaveSettings(e: FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError('');
    setMessage('');
    try {
      const v = await putMyOverlayConfig({ kinds, settings });
      setView(v);
      setMessage('Overlay settings saved.');
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Save failed');
    } finally {
      setBusy(false);
    }
  }

  async function onTest() {
    setBusy(true);
    setError('');
    setMessage('');
    try {
      await sendMyOverlayTestAlert();
      setMessage('Test alert sent — check your OBS overlay.');
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Test alert failed');
    } finally {
      setBusy(false);
    }
  }

  function toggleKind(kind: string) {
    setKinds((prev) => (prev.includes(kind) ? prev.filter((k) => k !== kind) : [...prev, kind]));
  }

  if (loading) {
    return (
      <div>
        <PageHeader
          title="Overlay"
          description="One private URL for OBS: tip and subscription alerts, latest supporters and a goal bar — no Matrix login inside OBS."
        />
        <div className="card">Loading…</div>
      </div>
    );
  }

  const active = !!view?.has_token && !view.revoked;

  return (
    <div>
      <PageHeader
        title="Overlay"
        description="One private URL for OBS: tip and subscription alerts, latest supporters and a goal bar — no Matrix login inside OBS."
      />

      {error && (
        <div className="card ov-error">
          {error}
        </div>
      )}
      {message && (
        <div className="card ov-banner">
          {message}
        </div>
      )}

      <div className="card ov-card">
        <h3 className="ov-title">Browser source URL</h3>
        {!view?.has_token && <p className="ov-note">No overlay token yet.</p>}
        {view?.has_token && (
          <p className="ov-note">
            Token: <code>{view.masked_token}</code> {view.revoked ? '(revoked)' : '(active)'}
            {view.last_used_at && <> · last connected {new Date(view.last_used_at).toLocaleString()}</>}
          </p>
        )}
        <p className="ov-sub">
          Treat this URL like a password: anyone who sees it can watch your alert feed.
          If it leaks on stream, rotate it — the old URL stops working immediately.
        </p>
        {revealedUrl && (
          <div className="ov-url-row">
            <input readOnly value={revealedUrl} className="ov-url-input" aria-label="Overlay URL" />
            <button
              type="button"
              onClick={() => void navigator.clipboard?.writeText(revealedUrl)}
            >
              Copy
            </button>
          </div>
        )}
        <div className="ov-actions">
          {!active && (
            <button type="button" onClick={() => void onCreate()} disabled={busy}>
              {view?.has_token ? 'Create new token' : 'Create overlay URL'}
            </button>
          )}
          {active && (
            <>
              <button type="button" onClick={() => void onTest()} disabled={busy}>
                Send test alert
              </button>
              <button type="button" onClick={() => setConfirming('rotate')} disabled={busy}>
                Rotate URL
              </button>
              <button type="button" onClick={() => setConfirming('revoke')} disabled={busy}>
                Revoke
              </button>
            </>
          )}
        </div>
      </div>

      {active && (
        <form className="card ov-card" onSubmit={onSaveSettings}>
          <h3 className="ov-title">Settings</h3>
          <div>
            <div className="ov-kinds-title">Alert kinds</div>
            {(['tip', 'subscription', 'test'] as const).map((kind) => (
              <label key={kind} className="ov-kind">
                <input
                  type="checkbox"
                  checked={kinds.includes(kind)}
                  onChange={() => toggleKind(kind)}
                />{' '}
                {kind === 'tip' ? 'Tips' : kind === 'subscription' ? 'Subscriptions' : 'Test alerts'}
              </label>
            ))}
          </div>
          <label>
            Theme
            <input
              value={settings.theme ?? ''}
              onChange={(e) => setSettings((s) => ({ ...s, theme: e.target.value }))}
              placeholder="default"
              className="ov-field"
            />
          </label>
          <label>
            Minimum tip (cents) to show an alert
            <input
              type="number"
              min={0}
              value={settings.min_amount_cents ?? 0}
              onChange={(e) =>
                setSettings((s) => ({ ...s, min_amount_cents: Number(e.target.value) }))
              }
              className="ov-field"
            />
          </label>
          <label>
            <input
              type="checkbox"
              checked={settings.sound !== false}
              onChange={(e) => setSettings((s) => ({ ...s, sound: e.target.checked }))}
            />{' '}
            Alert sound
          </label>
          <label>
            Goal label
            <input
              value={settings.goal_label ?? ''}
              onChange={(e) => setSettings((s) => ({ ...s, goal_label: e.target.value }))}
              placeholder="e.g. New microphone"
              className="ov-field"
            />
          </label>
          <label>
            Goal amount (cents — 0 hides the goal bar)
            <input
              type="number"
              min={0}
              value={settings.goal_amount_cents ?? 0}
              onChange={(e) =>
                setSettings((s) => ({ ...s, goal_amount_cents: Number(e.target.value) }))
              }
              className="ov-field"
            />
          </label>
          <label>
            Goal already raised (cents)
            <input
              type="number"
              min={0}
              value={settings.goal_current_cents ?? 0}
              onChange={(e) =>
                setSettings((s) => ({ ...s, goal_current_cents: Number(e.target.value) }))
              }
              className="ov-field"
            />
          </label>
          <div>
            <button type="submit" disabled={busy}>
              Save settings
            </button>
          </div>
        </form>
      )}

      {confirming && (
        <ConfirmDialog
          open
          title={confirming === 'rotate' ? 'Rotate overlay URL?' : 'Revoke overlay token?'}
          body={
            confirming === 'rotate'
              ? 'The current OBS URL stops working at once. You will get a new one to copy.'
              : 'The overlay disconnects and the URL stops working. You can create a new token afterwards.'
          }
          confirmLabel={confirming === 'rotate' ? 'Rotate' : 'Revoke'}
          onConfirm={() => void (confirming === 'rotate' ? onRotate() : onRevoke())}
          onCancel={() => setConfirming(null)}
        />
      )}
    </div>
  );
}
