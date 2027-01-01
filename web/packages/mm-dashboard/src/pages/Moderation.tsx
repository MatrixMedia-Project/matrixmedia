import { useState, useEffect, useCallback, useMemo } from 'react';
import type {
  ModerationReport,
  ModerationAction,
  ModerationReportStatus,
  ModerationActionType,
  ModerationTargetType,
  ReportedContent,
  ReportedChannel as Channel,
} from '../types';
import {
  listReports,
  getReport,
  getReportedContent,
  syncReports,
  setReportStatus,
  applyAction,
} from '../api/AdminApiClient';
import { PageHeader } from '../components/PageHeader';
import { DataTable } from '../components/studio/DataTable';
import { StatusPill } from '../components/studio/StatusPill';
import { ReportedChannel } from './ReportedChannel';
import { ReportedMessage } from './ReportedMessage';

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested in Moderation.test.ts)
// ---------------------------------------------------------------------------

export interface QueueRow {
  id: string;
  source: ModerationReport['source'];
  targetType: ModerationTargetType;
  /** The reported user (preferred) or the raw target id. */
  subject: string;
  reason: string;
  status: ModerationReportStatus;
  createdAt: string;
  childSafety: boolean;
}

/** Flattens a report into the columns shown in the queue table. */
export function buildQueueRow(report: ModerationReport): QueueRow {
  return {
    id: report.id,
    source: report.source,
    targetType: report.target_type,
    subject: report.reported_user_id || report.target_id,
    reason: report.reason,
    status: report.status,
    createdAt: report.created_at,
    childSafety: report.child_safety,
  };
}

/** Open reports about the safety of a child first, then the newest. */
export function byUrgency(a: ModerationReport, b: ModerationReport): number {
  const urgent = (r: ModerationReport) => Number(r.child_safety && r.status === 'open');
  return urgent(b) - urgent(a) || b.created_at.localeCompare(a.created_at);
}

/** What a sync brought. */
export function syncWords(inserted: number): string {
  if (inserted === 0) return 'Nothing new.';
  return inserted === 1 ? '1 new report.' : `${inserted} new reports.`;
}

/** A button definition in the detail panel: an action POST, or the end of the report. */
export type ModerationActionDef =
  | {
      kind: 'action';
      label: string;
      actionType: ModerationActionType;
      targetType: ModerationTargetType;
      targetId: string;
      danger?: boolean;
      /** What it does to people, where the name does not say it. */
      hint?: string;
    }
  | {
      kind: 'done' | 'dismiss';
      label: string;
      hint: string;
    };

/**
 * The action buttons appropriate for a report, derived from its target_type
 * (and reported_user_id). Mirrors the backend contract:
 *   - stream     → Force-stop
 *   - recording  → Hide / Unhide / Delete
 *   - event      → Delete message, Lock / Unlock its files: what `content` says is possible
 *   - room       → Block / Unblock, Close, Lock all files: what `content` says is possible
 *   - user (or any report carrying a reported_user_id) → Suspend / Unsuspend / Lock files / Deactivate
 *   - any        → Done / Dismiss
 */
export function actionsForReport(
  report: ModerationReport,
  content?: ReportedContent | Channel | null,
): ModerationActionDef[] {
  const defs: ModerationActionDef[] = [];

  if (content && 'can_act' in content) defs.push(...actionsForChannel(report.target_id, content));
  if (report.target_type === 'event' && content && 'versions' in content) {
    const on = { kind: 'action', targetType: 'event', targetId: report.target_id } as const;
    const has = (state: string) => content.files.some((file) => file.state === state);
    const others = content.files.filter(
      (file) => file.uploaded_by && file.uploaded_by !== report.reported_user_id,
    ).length;
    const careful =
      others > 0
        ? ` Careful: ${others} of them ${others === 1 ? 'was' : 'were'} uploaded by somebody else, and for them it is locked too.`
        : '';
    if (content.can_delete) {
      defs.push({
        ...on,
        label: content.files.length > 0 ? 'Delete message and its files' : 'Delete message',
        actionType: 'delete_message',
        danger: true,
        hint:
          'The message goes for everybody in the channel, also on other servers. This cannot be undone. ' +
          'Its files are locked: nobody can load them from this server, but they are still there and can be unlocked.' +
          careful,
      });
    } else if (has('open') || has('unknown')) {
      defs.push({
        ...on,
        label: 'Lock its files',
        actionType: 'lock_files',
        danger: true,
        hint:
          'Nobody can load them from this server any more, also where the same file was sent elsewhere. ' +
          'They are still there and can be unlocked.' +
          careful,
      });
    }
    if (has('locked')) {
      defs.push({
        ...on,
        label: 'Unlock its files',
        actionType: 'unlock_files',
        hint:
          'People can load them again, also where the same file was sent elsewhere. ' +
          'A deleted message does not come back.',
      });
    }
  }

  if (report.target_type === 'stream') {
    defs.push({
      kind: 'action',
      label: 'Force-stop stream',
      actionType: 'force_stop_stream',
      targetType: 'stream',
      targetId: report.target_id,
      danger: true,
    });
  }

  if (report.target_type === 'recording') {
    defs.push(
      {
        kind: 'action',
        label: 'Hide recording',
        actionType: 'hide_recording',
        targetType: 'recording',
        targetId: report.target_id,
      },
      {
        kind: 'action',
        label: 'Unhide recording',
        actionType: 'unhide_recording',
        targetType: 'recording',
        targetId: report.target_id,
      },
      {
        kind: 'action',
        label: 'Delete recording',
        actionType: 'delete_recording',
        targetType: 'recording',
        targetId: report.target_id,
        danger: true,
      },
    );
  }

  // User actions apply when the report targets a user OR names a reported user
  // (e.g. an event/room report against a specific account).
  const userTarget = report.reported_user_id || (report.target_type === 'user' ? report.target_id : '');
  if (userTarget) {
    defs.push(
      {
        kind: 'action',
        label: 'Suspend user',
        actionType: 'suspend_user',
        targetType: 'user',
        targetId: userTarget,
        danger: true,
      },
      {
        kind: 'action',
        label: 'Unsuspend user',
        actionType: 'unsuspend_user',
        targetType: 'user',
        targetId: userTarget,
      },
      {
        kind: 'action',
        label: 'Lock all their files',
        actionType: 'lock_user_files',
        targetType: 'user',
        targetId: userTarget,
        danger: true,
        hint:
          'Everything this account has ever uploaded to this server, also its own picture and files in ' +
          'encrypted chats. No button here undoes that. Only for accounts of this server.',
      },
      {
        kind: 'action',
        label: 'Deactivate user',
        actionType: 'deactivate_user',
        targetType: 'user',
        targetId: userTarget,
        danger: true,
      },
    );
  }

  // These two are always available.
  defs.push(
    { kind: 'done', label: 'Done', hint: 'The report was right, and it is dealt with.' },
    { kind: 'dismiss', label: 'Dismiss report', hint: 'There was nothing wrong.' },
  );

  return defs;
}

function actionsForChannel(id: string, channel: Channel): ModerationActionDef[] {
  if (!channel.can_act) return [];
  const on = { kind: 'action', targetType: 'room', targetId: id } as const;
  const defs: ModerationActionDef[] = [];
  const paid =
    channel.subscribers > 0
      ? ` ${channel.subscribers} subscription${channel.subscribers === 1 ? '' : 's'} to this channel will not renew. What is paid stays paid.`
      : '';
  if (channel.state === 'open') {
    defs.push({
      ...on,
      label: 'Block channel',
      actionType: 'block_channel',
      danger: true,
      hint:
        'People can go on writing in it, but MatrixMedia is out of it: no broadcasts, its recordings are not shown, ' +
        'it leaves the search and the Feed, and nobody can subscribe to it. This can be undone here, not by its owner.' +
        paid,
    });
  }
  if (channel.state === 'blocked') {
    defs.push({
      ...on,
      label: 'Unblock channel',
      actionType: 'unblock_channel',
      hint:
        'Broadcasts are possible again, and its recordings are shown again, except what is hidden for another ' +
        'reason. Also the recording of a broadcast that the block has ended stays hidden. ' +
        'Subscriptions have to be started again by those who pay.',
    });
  }
  // For these the Matrix server has to answer.
  if (channel.silent) return defs;
  if (channel.state !== 'closed') {
    defs.push({
      ...on,
      label: 'Close channel',
      actionType: 'close_channel',
      danger: true,
      hint:
        'FOR GOOD: nobody can open this channel again. Everybody of this server is taken out of it and told that ' +
        'it is closed, not why. Nobody of this server can enter it any more. People of other servers can go on in ' +
        'it. Nothing that was written is deleted.' +
        (channel.state === 'open' ? paid : ''),
    });
  }
  defs.push({
    ...on,
    label: 'Lock all its files',
    actionType: 'lock_channel_files',
    danger: true,
    hint:
      'Nobody can load the pictures and files of this channel from this server any more, also where the same file ' +
      'was sent elsewhere. Only files that their sender has uploaded, so no forwarded ones. They are not deleted. ' +
      'No button here undoes that.',
  });
  return defs;
}

// ---------------------------------------------------------------------------
// Presentation helpers
// ---------------------------------------------------------------------------

const STATUS_TABS: (ModerationReportStatus | 'all')[] = [
  'open',
  'actioned',
  'dismissed',
  'all',
];

function formatTimestamp(iso: string): string {
  return new Date(iso).toLocaleString();
}

function truncateId(id: string | null | undefined, max = 28): string {
  if (!id) return '—';
  if (id.length <= max) return id;
  return `${id.slice(0, max - 4)}...`;
}

/** Stands out in the queue and on the open report. */
function ChildSafetyMark() {
  return <strong className="mm-child-safety">⚠ Child safety</strong>;
}

// ---------------------------------------------------------------------------
// Action dialog — requires a non-empty reason before confirming.
// ---------------------------------------------------------------------------

function ActionDialog({
  def,
  busy,
  onCancel,
  onConfirm,
}: {
  def: ModerationActionDef;
  busy: boolean;
  onCancel: () => void;
  onConfirm: (reason: string) => void;
}) {
  const [reason, setReason] = useState('');
  const trimmed = reason.trim();

  return (
    <div className="dialog-overlay" onClick={onCancel}>
      <div className="dialog" style={{ maxWidth: 460 }} onClick={(e) => e.stopPropagation()}>
        <h2>{def.label}</h2>
        {def.kind === 'action' && (
          <p style={{ color: 'var(--mm-color-text-secondary)' }}>
            Target: <code>{def.targetType}</code> · <code>{truncateId(def.targetId, 40)}</code>
          </p>
        )}
        {def.hint && <p>{def.hint}</p>}
        <label style={{ display: 'block', marginBottom: 'var(--mm-space-xs)', fontWeight: 600 }}>
          Reason (required)
        </label>
        <textarea
          value={reason}
          onChange={(e) => setReason(e.target.value)}
          rows={3}
          autoFocus
          placeholder="Why are you taking this action?"
          style={{ width: '100%', boxSizing: 'border-box', marginBottom: 'var(--mm-space-sm)' }}
        />
        <div className="dialog-actions">
          <button className="btn btn-ghost" onClick={onCancel} disabled={busy}>
            Cancel
          </button>
          <button
            className={`btn ${def.kind === 'action' && def.danger ? 'btn-danger' : 'btn-primary'}`}
            onClick={() => onConfirm(trimmed)}
            disabled={busy || trimmed.length === 0}
          >
            {busy ? 'Working...' : 'Confirm'}
          </button>
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

export function Moderation() {
  const [reports, setReports] = useState<ModerationReport[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [statusFilter, setStatusFilter] = useState<ModerationReportStatus | 'all'>('open');
  const [syncing, setSyncing] = useState(false);
  const [message, setMessage] = useState('');

  // Detail panel
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [detailActions, setDetailActions] = useState<ModerationAction[]>([]);
  const [detailReport, setDetailReport] = useState<ModerationReport | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  // By report, so that a slow answer never stands at another one.
  const [reported, setReported] = useState<Record<string, ReportedContent | Channel | Error>>({});

  // Action dialog
  const [pendingAction, setPendingAction] = useState<ModerationActionDef | null>(null);
  const [actionBusy, setActionBusy] = useState(false);

  const fetchReports = useCallback(async () => {
    try {
      const data = await listReports(statusFilter);
      data.sort(byUrgency);
      setReports(data);
      setError('');
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to fetch reports');
    } finally {
      setLoading(false);
    }
  }, [statusFilter]);

  useEffect(() => {
    setLoading(true);
    void fetchReports();
  }, [fetchReports]);

  const openDetail = useCallback(async (report: ModerationReport) => {
    setSelectedId(report.id);
    setDetailReport(report);
    setDetailActions([]);
    setReported(({ [report.id]: _, ...others }) => others);
    setDetailLoading(true);
    if (report.target_type === 'event' || report.target_type === 'room') {
      getReportedContent(report.id)
        .catch((err: unknown) => (err instanceof Error ? err : new Error('no answer')))
        .then((content) => setReported((all) => ({ ...all, [report.id]: content })));
    }
    try {
      const detail = await getReport(report.id);
      setDetailReport(detail.report);
      setDetailActions(detail.actions);
    } catch (err) {
      setMessage(err instanceof Error ? err.message : 'Failed to load report detail');
    } finally {
      setDetailLoading(false);
    }
  }, []);

  const closeDetail = useCallback(() => {
    setSelectedId(null);
    setDetailReport(null);
    setDetailActions([]);
  }, []);

  const handleSync = useCallback(async () => {
    setSyncing(true);
    setMessage('');
    try {
      const res = await syncReports();
      setMessage(syncWords(res.inserted));
      await fetchReports();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : 'Sync failed');
    } finally {
      setSyncing(false);
    }
  }, [fetchReports]);

  const confirmAction = useCallback(
    async (reason: string) => {
      if (!pendingAction || !detailReport || reason.length === 0) return;
      setActionBusy(true);
      setMessage('');
      try {
        let note: string | undefined;
        if (pendingAction.kind === 'action') {
          const answer = await applyAction({
            action_type: pendingAction.actionType,
            target_type: pendingAction.targetType,
            target_id: pendingAction.targetId,
            report_id: detailReport.id,
            reason,
          });
          note = answer.note;
        } else {
          const status = pendingAction.kind === 'done' ? 'actioned' : 'dismissed';
          await setReportStatus(detailReport.id, status, reason);
        }
        setMessage(note ?? 'Action applied.');
      } catch (err) {
        setMessage(err instanceof Error ? err.message : 'Action failed');
      }
      // Also after a failure: a part of it may have been done.
      setPendingAction(null);
      await fetchReports();
      await openDetail(detailReport);
      setActionBusy(false);
    },
    [pendingAction, detailReport, fetchReports, openDetail],
  );

  const rows = useMemo(() => reports.map(buildQueueRow), [reports]);
  const content = (detailReport && reported[detailReport.id]) ?? null;
  const shownContent = content instanceof Error ? null : content;
  const detailActionDefs = useMemo(
    () => (detailReport ? actionsForReport(detailReport, shownContent) : []),
    [detailReport, shownContent],
  );

  const COLS = 6;

  return (
    <div>
      <PageHeader
        title="Moderation"
        description="Abuse reports from Matrix and MatrixMedia. Triage the queue, then act on the reported message, channel, stream, recording, or user. Reports about the safety of a child come first. Every action records a reason."
      />

      {/* Toolbar: status tabs + sync */}
      <div
        style={{
          display: 'flex',
          gap: 'var(--mm-space-sm)',
          marginBottom: 'var(--mm-space-md)',
          flexWrap: 'wrap',
          alignItems: 'center',
        }}
      >
        <span style={{ color: 'var(--mm-color-text-secondary)', fontSize: '0.875rem' }}>
          Status:
        </span>
        {STATUS_TABS.map((s) => (
          <button
            key={s}
            className={`btn btn-sm ${statusFilter === s ? '' : 'btn-ghost'}`}
            onClick={() => setStatusFilter(s)}
          >
            {s}
          </button>
        ))}
        <button
          className="btn btn-sm btn-primary"
          style={{ marginLeft: 'auto' }}
          onClick={handleSync}
          disabled={syncing}
        >
          {syncing ? 'Syncing...' : 'Sync now'}
        </button>
      </div>

      {message && !selectedId && (
        <div className="card" style={{ marginBottom: 'var(--mm-space-md)' }}>
          {message}
        </div>
      )}

      {error && (
        <div
          className="card"
          style={{ marginBottom: 'var(--mm-space-lg)', color: 'var(--mm-color-error)' }}
        >
          {error}
        </div>
      )}

      {loading && !error && reports.length === 0 ? (
        <div className="table-container">
          <table>
            <thead>
              <tr>
                <th>Source</th><th>Target</th><th>Subject</th>
                <th>Reason</th><th>Status</th><th>Created</th>
              </tr>
            </thead>
            <tbody>
              {[1, 2, 3, 4, 5].map((i) => (
                <tr key={i}>
                  {Array.from({ length: COLS }, (_, j) => (
                    <td key={j}>
                      <div
                        className="skeleton"
                        style={{
                          height: '1em',
                          background: 'var(--mm-color-surface-elevated)',
                          borderRadius: '4px',
                          animation: 'pulse 1.5s ease-in-out infinite',
                        }}
                      />
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : rows.length === 0 ? (
        <div className="card" style={{ textAlign: 'center', padding: '2rem' }}>
          <p style={{ color: 'var(--mm-color-text-secondary)' }}>No reports</p>
        </div>
      ) : (
        <DataTable
          columns={['Source', 'Target', 'Subject', 'Reason', 'Status', 'Created']}
          emptyTitle="No reports"
        >
          {rows.map((row) => (
                <tr
                  key={row.id}
                  onClick={() => {
                    const r = reports.find((x) => x.id === row.id);
                    setMessage('');
                    if (r) void openDetail(r);
                  }}
                  style={{
                    cursor: 'pointer',
                    background: row.id === selectedId ? 'var(--mm-color-surface-elevated)' : undefined,
                  }}
                >
                  <td style={{ textTransform: 'uppercase', fontSize: '0.75rem' }}>{row.source}</td>
                  <td>
                    <StatusPill status={row.targetType} />
                  </td>
                  <td>
                    <span className="truncate" title={row.subject}>
                      {truncateId(row.subject)}
                    </span>
                  </td>
                  <td>
                    {row.childSafety && <ChildSafetyMark />}
                    {row.reason}
                  </td>
                  <td>
                    <StatusPill status={row.status} />
                  </td>
                  <td>{formatTimestamp(row.createdAt)}</td>
                </tr>
              ))}
        </DataTable>
      )}

      {/* Detail drawer */}
      {selectedId && detailReport && (
        <div className="dialog-overlay" onClick={closeDetail}>
          <div
            className="dialog"
            style={{ maxWidth: 620, width: '90%' }}
            onClick={(e) => e.stopPropagation()}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: '0.5rem' }}>
              <h2 style={{ margin: 0 }}>Report {truncateId(detailReport.id, 16)}</h2>
              <span className="mm-detail-status">
                <StatusPill status={detailReport.status} />
              </span>
              {detailReport.child_safety && <ChildSafetyMark />}
            </div>

            <dl
              style={{
                display: 'grid',
                gridTemplateColumns: 'auto 1fr',
                gap: '4px 12px',
                margin: 'var(--mm-space-md) 0',
                fontSize: '0.875rem',
              }}
            >
              <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Source</dt>
              <dd style={{ margin: 0, textTransform: 'uppercase' }}>{detailReport.source}</dd>
              <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Target</dt>
              <dd style={{ margin: 0 }}>
                {detailReport.target_type} · <code>{detailReport.target_id}</code>
              </dd>
              {detailReport.reported_user_id && (
                <>
                  <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Reported user</dt>
                  <dd style={{ margin: 0 }}><code>{detailReport.reported_user_id}</code></dd>
                </>
              )}
              {detailReport.room_id && (
                <>
                  <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Room</dt>
                  <dd style={{ margin: 0 }}><code>{detailReport.room_id}</code></dd>
                </>
              )}
              <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Reporter</dt>
              <dd style={{ margin: 0 }}><code>{truncateId(detailReport.reporter_id, 40)}</code></dd>
              <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Reason</dt>
              <dd style={{ margin: 0 }}>{detailReport.reason}</dd>
              {detailReport.details && (
                <>
                  <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Details</dt>
                  <dd style={{ margin: 0 }}>{detailReport.details}</dd>
                </>
              )}
              <dt style={{ color: 'var(--mm-color-text-secondary)' }}>Created</dt>
              <dd style={{ margin: 0 }}>{formatTimestamp(detailReport.created_at)}</dd>
            </dl>

            {detailReport.target_type === 'event' && (
              <ReportedMessage
                content={content && 'can_act' in content ? null : content}
                author={detailReport.reported_user_id}
              />
            )}
            {detailReport.target_type === 'room' && (
              <ReportedChannel channel={content && 'versions' in content ? null : content} />
            )}

            {/* The drawer covers the page, so what came of an action is said here. */}
            {message && (
              <p role="status" className="card mm-action-result">
                {message}
              </p>
            )}

            {/* Action buttons */}
            <div style={{ display: 'flex', gap: 'var(--mm-space-sm)', flexWrap: 'wrap', marginBottom: 'var(--mm-space-md)' }}>
              {detailActionDefs.map((def) => (
                <button
                  key={def.kind === 'action' ? def.actionType : def.kind}
                  className={`btn btn-sm ${def.kind === 'action' && def.danger ? 'btn-danger' : def.kind !== 'action' ? 'btn-ghost' : ''}`}
                  onClick={() => setPendingAction(def)}
                >
                  {def.label}
                </button>
              ))}
            </div>

            {/* Audit / action history */}
            <h3 style={{ fontSize: '0.9rem', marginBottom: 'var(--mm-space-xs)' }}>Action history</h3>
            {detailLoading ? (
              <p style={{ color: 'var(--mm-color-text-secondary)', fontSize: '0.85rem' }}>Loading...</p>
            ) : detailActions.length === 0 ? (
              <p style={{ color: 'var(--mm-color-text-secondary)', fontSize: '0.85rem' }}>
                No actions taken yet.
              </p>
            ) : (
              <ul style={{ margin: 0, padding: 0, listStyle: 'none', fontSize: '0.85rem' }}>
                {detailActions.map((a) => (
                  <li
                    key={a.id}
                    style={{
                      padding: '6px 0',
                      borderTop: '1px solid var(--mm-color-border)',
                      display: 'flex',
                      gap: '0.5rem',
                      flexWrap: 'wrap',
                    }}
                  >
                    <span style={{ fontWeight: 600 }}>{a.action_type}</span>
                    <span style={{ color: 'var(--mm-color-text-secondary)' }}>
                      by {truncateId(a.operator_id, 24)}
                    </span>
                    <span style={{ marginLeft: 'auto', color: 'var(--mm-color-text-secondary)' }}>
                      {formatTimestamp(a.created_at)}
                    </span>
                    <span className="mm-action-reason">
                      {a.reason}
                      {a.metadata?.kept_copy === true && ' (A copy of the message is kept.)'}
                    </span>
                    {Array.isArray(a.metadata?.unfinished) && (
                      <span className="mm-action-reason">
                        <strong>Not everything worked:</strong> {a.metadata.unfinished.join(' ')}
                      </span>
                    )}
                  </li>
                ))}
              </ul>
            )}

            <div className="dialog-actions">
              <button className="btn btn-ghost" onClick={closeDetail}>
                Close
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Action confirmation dialog (reason required) */}
      {pendingAction && (
        <ActionDialog
          def={pendingAction}
          busy={actionBusy}
          onCancel={() => setPendingAction(null)}
          onConfirm={confirmAction}
        />
      )}
    </div>
  );
}
