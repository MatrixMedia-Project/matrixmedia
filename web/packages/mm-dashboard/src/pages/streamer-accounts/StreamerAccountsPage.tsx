import { Fragment, useCallback, useEffect, useId, useRef, useState } from 'react';
import { getStreamerAccounts } from '../../api/AdminApiClient';
import type { StreamerAccount } from '../../types';
import { PageHeader } from '../../components/PageHeader';
import { DataTable } from '../../components/studio/DataTable';
import { newRequestId } from '../broadcast-servers/leases/model';
import { AccountEntries } from './AccountEntries';
import { AccountEntryDialog } from './AccountEntryDialog';
import { AccountSettingsDialog } from './AccountSettingsDialog';
import { formatMinor, isMatrixUserId, STANDING_LABEL, standingWarns } from './model';

const COLUMNS = ['Streamer', 'Balance', 'Not yet charged', 'Allowance', 'Keep active', 'Status', 'Live', ''];

const NOT_IN_FORCE = 'The credit rules are not in force on this server (billing is off, or the ladder is in observe mode). '
  + 'The statuses show what the rules would decide; nobody is charged, notified, refused or stopped.';
const FIGURES_UNREAD = "The entry is recorded. The account's figures could not be read just now; reload to see them.";
// The server answers 201 for a first record and for a replay alike, so the page says what it knows.
const FINISHED_EARLIER = 'The entry is recorded once. This submit finished an earlier try that was not confirmed, '
  + 'so it did not add a second entry. If you meant a second, separate entry, make it now.';
const UNPRICED = 'This account could not be priced just now; the balance shown is the ledger figure only.';

/** The streamer whose entry dialog is open; `account` is null for one with no account yet. */
interface EntryTarget {
  userId: string;
  account: StreamerAccount | null;
  requestId: string;
  /** `requestId` is kept from an earlier try the server did not confirm. */
  unconfirmed: boolean;
}

export function StreamerAccountsPage() {
  const [accounts, setAccounts] = useState<StreamerAccount[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notices, setNotices] = useState<readonly string[]>([]);
  const [openRow, setOpenRow] = useState<string | null>(null);
  // Bumped after every change made here, so an open row reads its entries again.
  const [version, setVersion] = useState(0);
  const [entryFor, setEntryFor] = useState<EntryTarget | null>(null);
  const [settingsFor, setSettingsFor] = useState<StreamerAccount | null>(null);
  const [adding, setAdding] = useState(false);
  const [newId, setNewId] = useState('');
  const [newIdProblem, setNewIdProblem] = useState<string | null>(null);
  // A request id lives until the server gives a definite answer: an unconfirmed try's id, by user id, is reused by
  // the next entry dialog for that account, so the same entry is recorded at most once.
  const [keptIds, setKeptIds] = useState<Readonly<Record<string, string>>>({});
  // Only the newest list request may set the list: a slow older answer must not undo a newer one.
  const loadSeq = useRef(0);
  const uid = useId();

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    try {
      const list = await getStreamerAccounts();
      if (seq !== loadSeq.current) return;
      setAccounts(list);
      setError(null);
    } catch (e) {
      if (seq !== loadSeq.current) return;
      setError(e instanceof Error ? e.message : 'load failed');
    }
  }, []);
  useEffect(() => { void load(); }, [load]);

  // After a change the list is read again: the answer's own figures never go into the table.
  function changed() {
    setVersion((v) => v + 1);
    void load();
  }

  function openEntry(userId: string, account: StreamerAccount | null) {
    const kept = keptIds[userId];
    setEntryFor({ userId, account, requestId: kept ?? newRequestId(), unconfirmed: kept !== undefined });
  }

  function keepId(userId: string, requestId: string) {
    setKeptIds((prev) => ({ ...prev, [userId]: requestId }));
  }

  function dropId(userId: string) {
    setKeptIds((prev) => {
      const { [userId]: _dropped, ...rest } = prev;
      return rest;
    });
  }

  function addAccount() {
    const userId = newId.trim();
    if (!isMatrixUserId(userId)) {
      setNewIdProblem('Enter a Matrix ID such as @name:example.org (no spaces).');
      return;
    }
    setNewIdProblem(null);
    setAdding(false);
    setNewId('');
    openEntry(userId, accounts?.find((a) => a.user_id === userId) ?? null);
  }

  const notEnforced = accounts !== null && accounts.some((a) => !a.enforced);
  const entryCurrency = entryFor?.account?.currency ?? accounts?.[0]?.currency ?? '';

  return (
    <div>
      <PageHeader
        title="Streamer accounts"
        description="Prepaid credits that pay for each streamer's relays: deposits, corrections and the balance the server calculates."
      />
      <div className="card">
        <div className="leases-head">
          <span className="leases-actions">
            {/* Off until the list is known: a listed streamer must open with its own figures, never as a new account. */}
            <button type="button" className="btn btn-primary btn-sm" disabled={accounts === null} onClick={() => { setAdding(true); setNewIdProblem(null); }}>
              Add account
            </button>
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => { setNotices([]); void load(); }}>
              Reload
            </button>
          </span>
        </div>
        {adding && (
          <div>
            <label className="pf-dialog-label" htmlFor={`${uid}-new-id`}>Matrix ID</label>
            <span className="leases-actions">
              <input id={`${uid}-new-id`} className="input" autoComplete="off" placeholder="@name:example.org" value={newId} onChange={(e) => setNewId(e.target.value)} />
              <button type="button" className="btn btn-primary btn-sm" onClick={addAccount}>Continue</button>
              <button type="button" className="btn btn-ghost btn-sm" onClick={() => { setAdding(false); setNewIdProblem(null); }}>Cancel</button>
            </span>
            {newIdProblem && <p className="pf-hint--error" role="alert">{newIdProblem}</p>}
          </div>
        )}
        {notices.map((n) => <div key={n} className="banner banner-info" role="status">{n}</div>)}
        {error && accounts === null ? (
          <div className="banner banner-danger" role="alert">Could not load the accounts: {error}</div>
        ) : (
          <>
            {error && <p className="leases-stale" role="status">Could not reload the accounts: {error}</p>}
            {notEnforced && <div className="banner banner-info">{NOT_IN_FORCE}</div>}
            {accounts === null ? <div className="loading">Loading...</div> : (
              <DataTable columns={COLUMNS} emptyTitle="No streamer accounts yet." emptyHint="Add one with a first deposit.">
                {accounts.map((a) => {
                  const open = openRow === a.user_id;
                  const balance = formatMinor(a.balance_minor, a.currency);
                  // Not priced: the balance is the ledger figure, and what is owed is not known.
                  const unpriced = a.standing === 'unknown';
                  return (
                    <Fragment key={a.user_id}>
                      <tr>
                        <td>
                          <button type="button" className="btn btn-ghost btn-sm mono" aria-expanded={open} onClick={() => setOpenRow(open ? null : a.user_id)}>
                            {a.user_id}
                          </button>
                        </td>
                        <td>
                          {a.balance_minor < 0 ? <span className="badge badge-warning">{balance}</span> : <span>{balance}</span>}
                          {unpriced ? ' (ledger only)' : a.minutes_left !== null && <div className="muted">about {a.minutes_left} min left</div>}
                        </td>
                        <td>{unpriced ? 'unknown' : formatMinor(a.unbilled_minor + a.accruing_minor, a.currency)}</td>
                        <td>{a.effective_allowance_minor === null ? 'no limit' : formatMinor(a.effective_allowance_minor, a.currency)}</td>
                        <td>{a.keep_active ? 'yes' : 'no'}</td>
                        <td>
                          {a.standing === 'unknown'
                            ? <span className="badge" title={UNPRICED}>{STANDING_LABEL.unknown}</span>
                            : <span className={standingWarns(a.standing) ? 'badge badge-warning' : 'badge'}>{STANDING_LABEL[a.standing]}</span>}
                        </td>
                        <td>{a.live_streams}</td>
                        <td>
                          <span className="leases-actions">
                            <button type="button" className="btn btn-ghost btn-sm" onClick={() => openEntry(a.user_id, a)}>Deposit or adjust</button>
                            <button type="button" className="btn btn-ghost btn-sm" onClick={() => setSettingsFor(a)}>Settings</button>
                          </span>
                        </td>
                      </tr>
                      {open && (
                        <tr>
                          <td colSpan={COLUMNS.length}>
                            <AccountEntries userId={a.user_id} version={version} />
                          </td>
                        </tr>
                      )}
                    </Fragment>
                  );
                })}
              </DataTable>
            )}
          </>
        )}
      </div>
      {entryFor && (
        <AccountEntryDialog
          userId={entryFor.userId}
          account={entryFor.account}
          currency={entryCurrency}
          requestId={entryFor.requestId}
          unconfirmed={entryFor.unconfirmed}
          onClose={(earlierRecorded) => {
            if (earlierRecorded) dropId(entryFor.userId);
            setEntryFor(null);
          }}
          onRecorded={(figuresUnread) => {
            dropId(entryFor.userId);
            setEntryFor(null);
            setNotices([
              ...(entryFor.unconfirmed ? [FINISHED_EARLIER] : []),
              ...(figuresUnread ? [FIGURES_UNREAD] : []),
            ]);
            changed();
          }}
          onMaybeRecorded={changed}
          onUnconfirmed={() => {
            keepId(entryFor.userId, entryFor.requestId);
            changed();
          }}
        />
      )}
      {settingsFor && (
        <AccountSettingsDialog
          account={settingsFor}
          onClose={() => setSettingsFor(null)}
          onSaved={() => {
            setSettingsFor(null);
            setNotices([]);
            changed();
          }}
        />
      )}
    </div>
  );
}
