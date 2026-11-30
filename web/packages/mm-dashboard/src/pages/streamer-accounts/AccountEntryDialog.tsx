import { useEffect, useId, useRef, useState } from 'react';
import { AdminApiError, postAccountEntry } from '../../api/AdminApiClient';
import type { AccountEntryBody, StreamerAccount } from '../../types';
import { newRequestId } from '../broadcast-servers/leases/model';
import { formatMinor, parseAmount } from './model';

type Kind = AccountEntryBody['kind'];

interface Props {
  userId: string;
  /** The listed account, or null for a streamer who has none yet. */
  account: StreamerAccount | null;
  currency: string;
  onClose: () => void;
  /** The entry is recorded; `figuresUnread` when the server could not price the account just after. */
  onRecorded: (figuresUnread: boolean) => void;
  /** An earlier try from this dialog may have landed: the page reads the list (and open entries) again. */
  onMaybeRecorded: () => void;
}

/** What stops the entry before any request, in words, or null. The same rules the server applies. */
function problemOf(kind: Kind, amount: number | null, note: string): string | null {
  if (amount === null) return 'Enter the amount in major units, such as 12.50: at most two decimals, and not 0.';
  if (kind === 'deposit' && amount <= 0) return 'A deposit must be above 0; use an adjustment to take money off.';
  const length = [...note.trim()].length;
  if (length < 3 || length > 500) return 'A note saying why is required (3 to 500 characters).';
  return null;
}

/**
 * The server answers `MM_REQUEST_ID_REUSED` only when this dialog's request id is already in the ledger: an earlier
 * try landed (its answer was lost) and the figures were changed since. The money is recorded; another entry would
 * move it twice.
 */
const EARLIER_TRY_RECORDED = 'An earlier try from this dialog was recorded, with different figures. '
  + "Check the account's entries before making another entry.";

/** Why the server said no, in words the operator can act on. */
function refusalText(e: unknown): string {
  if (e instanceof AdminApiError) return e.code === 'MM_REQUEST_ID_REUSED' ? EARLIER_TRY_RECORDED : e.message;
  return e instanceof Error ? e.message : 'the entry failed';
}

/** Shown instead of a projection when the account could not be priced: its balance is the ledger figure, or 0. */
const BALANCE_UNKNOWN = 'unknown: reload to see it';

export function AccountEntryDialog({ userId, account, currency, onClose, onRecorded, onMaybeRecorded }: Props) {
  // One id per dialog open: a retry after a lost answer records the entry once.
  const [requestId] = useState(() => newRequestId());
  const [kind, setKind] = useState<Kind>('deposit');
  const [amountText, setAmountText] = useState('');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // State updates too late for two clicks in the same tick; the ref does not.
  const inFlight = useRef(false);
  const uid = useId();

  // A request in flight cannot be taken back, so the dialog stays until the server has answered.
  useEffect(() => {
    if (busy) return;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') onClose(); };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const amount = parseAmount(amountText);
  const balanceAfter = account?.standing === 'unknown'
    ? BALANCE_UNKNOWN
    : amount === null ? '—' : formatMinor((account?.balance_minor ?? 0) + amount, currency);

  async function submit() {
    if (inFlight.current) return;
    const problem = problemOf(kind, amount, note);
    if (problem !== null || amount === null) {
      setError(problem);
      return;
    }
    inFlight.current = true;
    setBusy(true);
    setError(null);
    try {
      const answer = await postAccountEntry(userId, { kind, amount_minor: amount, note: note.trim(), request_id: requestId });
      onRecorded(answer.standing === 'unknown');
    } catch (e) {
      setError(refusalText(e));
      if (e instanceof AdminApiError && e.code === 'MM_REQUEST_ID_REUSED') onMaybeRecorded();
    } finally {
      inFlight.current = false;
      setBusy(false);
    }
  }

  return (
    <div className="dialog-overlay">
      <div className="dialog" role="dialog" aria-modal="true" aria-labelledby={`${uid}-title`}>
        <h2 id={`${uid}-title`}>Deposit or adjust</h2>
        <p className="mono">{userId}</p>
        {account === null && <p>No account yet: a deposit opens one.</p>}
        <label className="pf-dialog-label" htmlFor={`${uid}-kind`}>Kind</label>
        <select id={`${uid}-kind`} className="input" value={kind} disabled={busy} onChange={(e) => setKind(e.target.value as Kind)}>
          <option value="deposit">Deposit (money received)</option>
          <option value="adjustment">Adjustment (a correction, either way)</option>
        </select>
        <label className="pf-dialog-label" htmlFor={`${uid}-amount`}>Amount{currency ? ` in ${currency.toUpperCase()}` : ''} (such as 12.50; an adjustment may be negative)</label>
        <input id={`${uid}-amount`} className="input" inputMode="decimal" autoComplete="off" value={amountText} disabled={busy} onChange={(e) => setAmountText(e.target.value)} />
        <label className="pf-dialog-label" htmlFor={`${uid}-note`}>Note (required: why)</label>
        <textarea id={`${uid}-note`} className="input" value={note} maxLength={500} disabled={busy} onChange={(e) => setNote(e.target.value)} />
        <p>Balance after: <strong>{balanceAfter}</strong></p>
        {error && <div className="banner banner-danger" role="alert">{error}</div>}
        <div className="dialog-actions">
          <button type="button" className="btn btn-ghost" onClick={onClose} disabled={busy}>Cancel</button>
          <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={busy}>Submit</button>
        </div>
      </div>
    </div>
  );
}
