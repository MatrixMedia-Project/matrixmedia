import { useEffect, useId, useRef, useState } from 'react';
import { AdminApiError, postAccountEntry } from '../../api/AdminApiClient';
import type { AccountEntryBody, StreamerAccount } from '../../types';
import { formatMinor, parseAmount } from './model';

type Kind = AccountEntryBody['kind'];

interface Props {
  userId: string;
  /** The listed account, or null for a streamer who has none yet. */
  account: StreamerAccount | null;
  currency: string;
  /** Sent with every submit from this dialog. The page keeps it until the server gives a definite answer. */
  requestId: string;
  /** The id is one an earlier, unconfirmed try already sent. */
  unconfirmed: boolean;
  /** `earlierRecorded`: this dialog told the operator an earlier try was recorded, so its id is done with. */
  onClose: (earlierRecorded: boolean) => void;
  /** The entry is recorded; `figuresUnread` when the server could not price the account just after. */
  onRecorded: (figuresUnread: boolean) => void;
  /** An earlier try may have landed: the page reads the list (and open entries) again. */
  onMaybeRecorded: () => void;
  /** The server did not confirm this try: the page keeps the id for this account and reads the list again. */
  onUnconfirmed: () => void;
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
 * try with it landed (its answer was lost), possibly from a previous dialog for this account, and the figures were
 * changed since. The money is recorded; another entry would move it twice.
 */
const EARLIER_TRY_RECORDED = 'An earlier try for this account was recorded, with different figures. '
  + "Check the account's entries before making another entry.";

const MAY_BE_RECORDED = 'The server did not confirm the entry, so it may be recorded. '
  + 'Submit again from this dialog: the same entry is recorded at most once. Do not start a new entry for it.';
const NOT_CONFIRMED = 'An earlier try for this account was not confirmed. Submit the same kind and amount to finish it safely.';

/**
 * A failure that says nothing about whether the money moved: a timeout (status 0), a server or gateway error (5xx,
 * possibly after the entry was written), or a network failure (`fetch` throws, not an `AdminApiError`). A 4xx is a
 * definite refusal of this try.
 */
function outcomeUnknown(e: unknown): boolean {
  return !(e instanceof AdminApiError) || e.status === 0 || e.status >= 500;
}

/** Why the try failed, in words the operator can act on. */
function failureText(e: unknown): string {
  const detail = e instanceof Error ? e.message : '';
  if (outcomeUnknown(e)) return detail ? `${MAY_BE_RECORDED} (${detail})` : MAY_BE_RECORDED;
  return e instanceof AdminApiError && e.code === 'MM_REQUEST_ID_REUSED' ? EARLIER_TRY_RECORDED : detail;
}

/** Shown instead of a projection when the account could not be priced: its balance is the ledger figure, or 0. */
const BALANCE_UNKNOWN = 'unknown: reload to see it';
/**
 * Shown instead of a projection in a dialog opened with a kept id: if the earlier try landed, the re-read balance
 * already holds the entry, and adding the amount again would overstate the result of the replay.
 */
const BALANCE_UNSETTLED = 'unknown until the earlier try is settled';

export function AccountEntryDialog({
  userId, account, currency, requestId, unconfirmed, onClose, onRecorded, onMaybeRecorded, onUnconfirmed,
}: Props) {
  const [earlierRecorded, setEarlierRecorded] = useState(false);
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
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') onClose(earlierRecorded); };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [busy, earlierRecorded, onClose]);

  const amount = parseAmount(amountText);
  const balanceAfter = unconfirmed
    ? BALANCE_UNSETTLED
    : account?.standing === 'unknown'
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
      setError(failureText(e));
      if (outcomeUnknown(e)) {
        onUnconfirmed();
      } else if (e instanceof AdminApiError && e.code === 'MM_REQUEST_ID_REUSED') {
        setEarlierRecorded(true);
        onMaybeRecorded();
      }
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
        {unconfirmed && <div className="banner banner-warning">{NOT_CONFIRMED}</div>}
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
          <button type="button" className="btn btn-ghost" onClick={() => onClose(earlierRecorded)} disabled={busy}>Cancel</button>
          <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={busy}>Submit</button>
        </div>
      </div>
    </div>
  );
}
