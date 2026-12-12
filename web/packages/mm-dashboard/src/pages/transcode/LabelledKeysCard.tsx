import { useCallback, useEffect, useState, type FormEvent } from 'react';
import {
  CREATOR_KEY_SCOPES,
  CreatorApiError,
  createMyKey,
  getMyKeys,
  revokeMyKey,
  rotateMyKey,
  type CreateCreatorKeyRequest,
  type CreatorKeyReveal,
  type CreatorKeyState,
  type CreatorKeyView,
} from '../../api/CreatorApiClient';
import { ConfirmDialog } from '../../ui/ConfirmDialog';

/** The anchor the stream key card links to ("Labelled keys ↓"). */
export const LABELLED_KEYS_ANCHOR = 'labelled-keys';

const INGEST = 'ingest.publish';
const ANALYTICS = 'analytics.read';
const LABEL_MAX = 80;

const SCOPE_HELP: Record<string, string> = {
  [INGEST]: 'publish a stream from an encoder or bridge',
  [ANALYTICS]: 'read stream analytics (authenticates nothing yet)',
};

const ANALYTICS_HINT = `${ANALYTICS} authenticates nothing yet — delegation lands with webhook/analytics phases.`;

const STATE_LABEL: Record<CreatorKeyState, string> = {
  active: 'Active',
  expired: 'Expired',
  revoked: 'Revoked',
};

const STATE_BADGE: Record<CreatorKeyState, string> = {
  active: 'badge badge-active',
  expired: 'badge badge-warning',
  revoked: 'badge badge-ended',
};

/** A create/rotate answer without its secret, so the full key never enters the list. */
function toView(r: CreatorKeyReveal): CreatorKeyView {
  return {
    id: r.id,
    label: r.label,
    masked_key: r.masked_key,
    scopes: r.scopes,
    default_room_id: r.default_room_id,
    plugin_id: r.plugin_id,
    created_at: r.created_at,
    last_used_at: r.last_used_at,
    expires_at: r.expires_at,
    revoked: r.revoked,
    state: r.state,
  };
}

function when(ts: string): string {
  const d = new Date(ts);
  return Number.isNaN(d.getTime()) ? ts : d.toLocaleString();
}

function errorText(e: unknown, fallback: string): string {
  return e instanceof Error && e.message ? e.message : fallback;
}

interface Reveal {
  id: string;
  label: string;
  key: string;
}

interface Confirming {
  kind: 'rotate' | 'revoke';
  key: CreatorKeyView;
}

/**
 * Labelled, scoped creator keys for tools and bridges, beside the primary
 * stream key on Profile → Defaults. Each full key lives in this component's
 * state only, from a create/rotate response until Hide, the next rotate or
 * revoke, or unmount; it is never stored. Revoked keys stay listed (no delete).
 */
export function LabelledKeysCard() {
  const [keys, setKeys] = useState<CreatorKeyView[] | null>(null);
  const [loadError, setLoadError] = useState('');
  const [unavailable, setUnavailable] = useState(false);
  const [reveal, setReveal] = useState<Reveal | null>(null);
  const [label, setLabel] = useState('');
  const [scopes, setScopes] = useState<string[]>([INGEST]);
  const [room, setRoom] = useState('');
  const [expiry, setExpiry] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  const [confirming, setConfirming] = useState<Confirming | null>(null);

  const load = useCallback(async () => {
    setLoadError('');
    try {
      const r = await getMyKeys();
      setKeys(r.keys);
    } catch (e) {
      // GET /keys never 404s on a server that has the routes; 404/501 means this
      // server predates them (or runs without Postgres).
      if (e instanceof CreatorApiError && (e.status === 404 || e.status === 501)) {
        setUnavailable(true);
      } else {
        setLoadError(errorText(e, 'Failed to load labelled keys'));
      }
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const ingest = scopes.includes(INGEST);

  function toggleScope(scope: string, on: boolean) {
    setScopes((prev) => (on ? [...prev.filter((s) => s !== scope), scope] : prev.filter((s) => s !== scope)));
  }

  /** The create body, or a reason to refuse it before it reaches the server. */
  function buildRequest(): CreateCreatorKeyRequest | string {
    const trimmed = label.trim();
    if (trimmed.length < 1 || trimmed.length > LABEL_MAX) {
      return `Give the key a label of 1–${LABEL_MAX} characters.`;
    }
    const picked = CREATOR_KEY_SCOPES.filter((s) => scopes.includes(s));
    if (picked.length === 0) return 'Pick at least one scope.';
    const roomId = room.trim();
    if (ingest && !roomId) return 'An ingest key needs a room: enter the Matrix room ID it publishes to.';
    let expiresAt: string | null = null;
    if (expiry) {
      const t = new Date(expiry);
      if (Number.isNaN(t.getTime()) || t.getTime() <= Date.now()) return 'Expiry must be in the future.';
      expiresAt = t.toISOString();
    }
    // Exactly the contract fields: the server rejects unknown ones.
    return {
      label: trimmed,
      scopes: picked,
      default_room_id: ingest ? roomId : null,
      expires_at: expiresAt,
    };
  }

  async function onCreate(e: FormEvent) {
    e.preventDefault();
    setError('');
    setMessage('');
    setReveal(null);
    const body = buildRequest();
    if (typeof body === 'string') {
      setError(body);
      return;
    }
    setBusy(true);
    try {
      const r = await createMyKey(body);
      setKeys((prev) => [toView(r), ...(prev ?? []).filter((k) => k.id !== r.id)]);
      setReveal(r.key ? { id: r.id, label: r.label, key: r.key } : null);
      setLabel('');
      setRoom('');
      setExpiry('');
      setMessage(r.key ? 'Key created. Copy it now — it will not be shown again.' : 'Key created.');
    } catch (err) {
      setError(errorText(err, 'Create failed'));
    } finally {
      setBusy(false);
    }
  }

  async function onRotate(target: CreatorKeyView) {
    setBusy(true);
    setError('');
    setMessage('');
    setReveal(null);
    try {
      const r = await rotateMyKey(target.id);
      setKeys((prev) => (prev ?? []).map((k) => (k.id === r.id ? toView(r) : k)));
      setReveal(r.key ? { id: r.id, label: r.label, key: r.key } : null);
      setConfirming(null);
      setMessage(r.key ? 'Key rotated. Copy the new key now — it will not be shown again.' : 'Key rotated.');
    } catch (err) {
      setError(errorText(err, 'Rotate failed'));
    } finally {
      setBusy(false);
    }
  }

  async function onRevoke(target: CreatorKeyView) {
    setBusy(true);
    setError('');
    setMessage('');
    setReveal(null);
    try {
      await revokeMyKey(target.id);
      setConfirming(null);
      await load();
      setMessage('Key revoked.');
    } catch (err) {
      setError(errorText(err, 'Revoke failed'));
    } finally {
      setBusy(false);
    }
  }

  async function onCopy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setMessage('Copied.');
    } catch {
      setError('Copy failed — select the key and copy it manually.');
    }
  }

  /** A stale form error must not show up inside the dialog as its failure. */
  function openDialog(kind: Confirming['kind'], key: CreatorKeyView) {
    setError('');
    setConfirming({ kind, key });
  }

  function closeDialog() {
    setConfirming(null);
    setError('');
  }

  const target = confirming?.key;

  return (
    <section id={LABELLED_KEYS_ANCHOR} className="card cc-card" aria-labelledby="labelled-keys-title">
      <h2 id="labelled-keys-title" className="section-title cc-card-title">
        Labelled keys
      </h2>
      <p className="cc-desc">
        Separate keys for tools and bridges, each with its own label and scopes. Revoking one leaves
        your stream key and the other keys working. Each full key is shown once, when created or
        rotated — if you lose it, rotate to get a new one.
      </p>

      {unavailable && <p className="cc-desc">Labelled keys are not available on this server yet.</p>}

      {!unavailable && keys === null && !loadError && <div className="loading">Loading…</div>}

      {!unavailable && loadError && (
        <div className="cc-row">
          <span role="alert" className="cc-error">
            {loadError}
          </span>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {reveal && (
        <div className="cc-stack">
          <span className="cc-hint">New key for “{reveal.label}” — copy it now, it will not be shown again.</span>
          <span className="cc-row">
            <code className="cc-key">{reveal.key}</code>
            <button type="button" className="btn btn-ghost btn-sm" disabled={busy} onClick={() => void onCopy(reveal.key)}>
              Copy
            </button>
            <button type="button" className="btn btn-ghost btn-sm" disabled={busy} onClick={() => setReveal(null)}>
              Hide
            </button>
          </span>
        </div>
      )}

      {!unavailable && keys !== null && keys.length === 0 && <p className="cc-desc">No labelled keys yet.</p>}

      {!unavailable && keys !== null && keys.length > 0 && (
        <div role="list" aria-label="Your labelled keys" className="cc-keys">
          {keys.map((k) => (
            <div key={k.id} role="listitem" aria-label={k.label} className="cc-stack cc-key-row">
              <span className="cc-row">
                <strong>{k.label}</strong>
                <span className={STATE_BADGE[k.state] ?? 'badge'}>{STATE_LABEL[k.state] ?? k.state}</span>
              </span>
              <code className="cc-key">{k.masked_key}</code>
              <span className="cc-row cc-chips">
                {k.scopes.map((s) => (
                  <span key={s} className="mm-role-chip">
                    {s}
                  </span>
                ))}
              </span>
              {k.scopes.includes(ANALYTICS) && <span className="cc-hint">{ANALYTICS_HINT}</span>}
              <span className="cc-hint">
                Room: {k.default_room_id ?? 'none'}
                {k.last_used_at ? ` · Last used ${when(k.last_used_at)}` : ' · Never used'}
                {k.expires_at
                  ? ` · ${k.state === 'expired' ? 'Expired' : 'Expires'} ${when(k.expires_at)}`
                  : ' · No expiry'}
              </span>
              {k.state !== 'revoked' && (
                <span className="cc-row">
                  {k.state === 'active' && (
                    <button
                      type="button"
                      className="btn btn-ghost btn-sm"
                      disabled={busy}
                      onClick={() => openDialog('rotate', k)}
                    >
                      Rotate
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn btn-danger btn-sm"
                    disabled={busy}
                    onClick={() => openDialog('revoke', k)}
                  >
                    Revoke
                  </button>
                </span>
              )}
            </div>
          ))}
        </div>
      )}

      {!unavailable && (
        <form className="cc-stack" aria-label="Create a labelled key" noValidate onSubmit={(e) => void onCreate(e)}>
          <label className="cc-stack">
            <span>Label</span>
            <input
              className="input"
              type="text"
              value={label}
              maxLength={LABEL_MAX}
              required
              disabled={busy}
              aria-label="Key label"
              placeholder="OBS bridge"
              onChange={(e) => setLabel(e.target.value)}
            />
          </label>

          <fieldset className="cc-fieldset">
            <legend className="cc-legend">Scopes</legend>
            {CREATOR_KEY_SCOPES.map((s) => (
              <label key={s} className="cc-option">
                <input
                  type="checkbox"
                  checked={scopes.includes(s)}
                  disabled={busy}
                  onChange={(e) => toggleScope(s, e.target.checked)}
                />
                <span>
                  <code>{s}</code> — {SCOPE_HELP[s]}
                </span>
              </label>
            ))}
          </fieldset>

          {ingest && (
            <label className="cc-stack">
              <span>Room (Matrix room ID the key publishes to)</span>
              <input
                className="input"
                type="text"
                value={room}
                required
                aria-required="true"
                disabled={busy}
                aria-label="Ingest room"
                placeholder="!room:example.org"
                onChange={(e) => setRoom(e.target.value)}
              />
            </label>
          )}

          <label className="cc-stack">
            <span>Expires (optional)</span>
            <input
              className="input"
              type="datetime-local"
              value={expiry}
              disabled={busy}
              aria-label="Expires"
              onChange={(e) => setExpiry(e.target.value)}
            />
          </label>

          <div className="cc-row">
            <button type="submit" className="btn btn-primary btn-sm" disabled={busy}>
              Create key
            </button>
          </div>
        </form>
      )}

      <div aria-live="polite" className="cc-status">
        {busy && <span>Saving…</span>}
        {!busy && message && <span>{message}</span>}
        {!busy && error && !confirming && (
          <span role="alert" className="cc-error">
            {error}
          </span>
        )}
      </div>

      <ConfirmDialog
        open={confirming?.kind === 'rotate'}
        title={`Rotate “${target?.label ?? ''}”?`}
        body="The old key stops working for new connections at once. Update the tool that uses it before it next connects."
        confirmLabel="Rotate key"
        busy={busy}
        error={error || null}
        onConfirm={() => {
          if (target) void onRotate(target);
        }}
        onCancel={closeDialog}
      />
      <ConfirmDialog
        open={confirming?.kind === 'revoke'}
        title={`Revoke “${target?.label ?? ''}”?`}
        body="Tools using this key can no longer use it. It stays listed as revoked; your stream key and other keys keep working."
        confirmLabel="Revoke"
        tone="danger"
        busy={busy}
        error={error || null}
        onConfirm={() => {
          if (target) void onRevoke(target);
        }}
        onCancel={closeDialog}
      />
    </section>
  );
}
