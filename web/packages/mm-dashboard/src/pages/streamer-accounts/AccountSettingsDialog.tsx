import { useEffect, useId, useRef, useState } from 'react';
import { patchStreamerAccount } from '../../api/AdminApiClient';
import type { AccountPatchBody, StreamerAccount } from '../../types';
import { formatMinor, parseAllowance } from './model';

interface Props {
  account: StreamerAccount;
  onClose: () => void;
  onSaved: () => void;
}

/** The field's starting text: the account's own allowance in major units, empty when it uses the server's setting. */
function allowanceText(minor: number | null): string {
  return minor === null ? '' : (minor / 100).toFixed(2);
}

export function AccountSettingsDialog({ account, onClose, onSaved }: Props) {
  const [keepActive, setKeepActive] = useState(account.keep_active);
  const [allowance, setAllowance] = useState(() => allowanceText(account.minus_allowance_minor));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // State updates too late for two clicks in the same tick; the ref does not.
  const inFlight = useRef(false);
  const uid = useId();

  useEffect(() => {
    if (busy) return;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') onClose(); };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  async function save() {
    if (inFlight.current) return;
    const parsed = parseAllowance(allowance);
    if (parsed === 'invalid') {
      setError('Enter the allowance as an amount such as 5.00, 0 for none, or leave it empty for the server\'s setting.');
      return;
    }
    // The server refuses unknown fields and keeps absent ones: send only what changed.
    const body: AccountPatchBody = {};
    if (keepActive !== account.keep_active) body.keep_active = keepActive;
    if (parsed !== account.minus_allowance_minor) body.minus_allowance_minor = parsed;
    if (Object.keys(body).length === 0) {
      onClose();
      return;
    }
    inFlight.current = true;
    setBusy(true);
    setError(null);
    try {
      await patchStreamerAccount(account.user_id, body);
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : 'saving failed');
    } finally {
      inFlight.current = false;
      setBusy(false);
    }
  }

  const effective = account.effective_allowance_minor === null
    ? 'no limit'
    : formatMinor(account.effective_allowance_minor, account.currency);

  return (
    <div className="dialog-overlay">
      <div className="dialog" role="dialog" aria-modal="true" aria-labelledby={`${uid}-title`}>
        <h2 id={`${uid}-title`}>Settings</h2>
        <p className="mono">{account.user_id}</p>
        <label className="pf-dialog-label" htmlFor={`${uid}-keep`}>
          <input id={`${uid}-keep`} type="checkbox" checked={keepActive} disabled={busy} onChange={(e) => setKeepActive(e.target.checked)} />
          {' '}Keep active
        </label>
        <label className="pf-dialog-label" htmlFor={`${uid}-allowance`}>
          Allowance below zero{account.currency ? ` in ${account.currency.toUpperCase()}` : ''} (0 = none; empty = the server&apos;s setting)
        </label>
        <input id={`${uid}-allowance`} className="input" inputMode="decimal" autoComplete="off" value={allowance} disabled={busy} onChange={(e) => setAllowance(e.target.value)} />
        <p className="muted">In force now: {effective}</p>
        {error && <div className="banner banner-danger" role="alert">{error}</div>}
        <div className="dialog-actions">
          <button type="button" className="btn btn-ghost" onClick={onClose} disabled={busy}>Cancel</button>
          <button type="button" className="btn btn-primary" onClick={() => void save()} disabled={busy}>Save</button>
        </div>
      </div>
    </div>
  );
}
