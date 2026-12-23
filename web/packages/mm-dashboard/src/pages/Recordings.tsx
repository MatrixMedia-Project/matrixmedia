import { useState, useEffect, useCallback, useMemo } from 'react';
import type { Recording, RecordingStatus } from '../types';
import {
  AdminApiError,
  listRecordings,
  deleteRecording,
  cleanupRecordings,
  rerunRecordingCaptions,
} from '../api/AdminApiClient';
import { isAdmin } from '../auth/AdminAuth';
import { PageHeader } from '../components/PageHeader';
import { DataTable } from '../components/studio/DataTable';
import { StatusPill } from '../components/studio/StatusPill';
import { ConfirmDialog } from '../ui';
import { captionBadgeOf, rerunCaptionsErrorMessage, summaryPreview } from './captionStatus';

// `active` is a UI-only meta-filter meaning "all except deleted" — it's
// the default since deleted rows are noise for day-to-day operations.
// Server still only knows `status=value` or unspecified (= all), so we
// fetch with no filter and drop deleted rows on the client.
type StatusFilter = 'all' | 'active' | RecordingStatus;

const STATUS_OPTIONS: StatusFilter[] = [
  'active',
  'all',
  'ready',
  'processing',
  'recording',
  'paused',
  'failed',
  'deleted',
];

function formatBytes(bytes: number | null): string {
  if (bytes === null || bytes === undefined) return '-';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatDuration(durationMs: number | null): string {
  if (durationMs === null || durationMs === undefined) return '-';
  const totalSec = Math.floor(durationMs / 1000);
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  const s = totalSec % 60;
  if (h > 0) return `${h}h ${m}m ${s}s`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
}

function formatTimestamp(iso: string): string {
  return new Date(iso).toLocaleString();
}

function truncateId(id: string, max = 12): string {
  if (id.length <= max) return id;
  return `${id.slice(0, max - 4)}...`;
}

/** For a dialog's title: what is deleted, and whose it is. */
function describe(r: Recording): string {
  const title = r.title?.trim();
  return `${title ? `“${title}”` : `recording ${r.id}`} by ${r.host_user_id}`;
}

/**
 * Running, or left open by a stream that ended without closing it. The list does not say which,
 * and only the server knows: it refuses to delete the first and deletes the second.
 */
function isUnfinished(r: Recording): boolean {
  return r.status === 'recording' || r.status === 'paused';
}

/** For deleting many at once: an unfinished one is deleted by itself, with the server's answer in view. */
function isSelectable(r: Recording): boolean {
  return r.status !== 'deleted' && !isUnfinished(r);
}

function deleteErrorMessage(err: unknown): string {
  if (err instanceof AdminApiError && err.status === 409 && !err.body?.message) {
    return 'This recording is still running. End the stream first, then delete it.';
  }
  return err instanceof Error ? err.message : 'Delete failed';
}

/**
 * Links are used exactly as sent, because a signature in the query part covers them. Only an
 * `mxc://` address, which no browser can open, becomes the homeserver's download link.
 */
function mediaUrl(url: string): string {
  const mxc = /^mxc:\/\/([^/]+)\/(.+)$/.exec(url);
  return mxc ? `/_matrix/client/v1/media/download/${mxc[1]}/${mxc[2]}` : url;
}

/**
 * Plays the MP4, which every browser can, or else the original. The browser goes to the next
 * source by itself; an error on the last one means that there is nothing it can play.
 */
function PreviewVideo({ recording }: { recording: Recording }) {
  const [failed, setFailed] = useState(false);
  const sources = [recording.mp4_url, recording.playback_url].filter((url) => !!url).map((url) => mediaUrl(url!));
  if (failed) {
    return (
      <div className="banner banner-danger" role="alert">
        This recording is empty or can’t be played in this browser.
      </div>
    );
  }
  return (
    <video className="rec-preview" controls autoPlay playsInline>
      {sources.map((url, i) => (
        <source key={url} src={url} onError={i === sources.length - 1 ? () => setFailed(true) : undefined} />
      ))}
    </video>
  );
}

export function Recordings() {
  const [recordings, setRecordings] = useState<Recording[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  // Apart from `error`, which the next refresh clears. `failed`: one line per recording.
  const [actionError, setActionError] = useState<{ text: string; failed?: string[] } | null>(null);
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('active');
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [confirmDelete, setConfirmDelete] = useState<Recording | null>(null);
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [confirmBulkDelete, setConfirmBulkDelete] = useState(false);
  const [confirmCleanup, setConfirmCleanup] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [previewRecording, setPreviewRecording] = useState<Recording | null>(null);
  const [rerunId, setRerunId] = useState<string | null>(null);

  const fetchRecordings = useCallback(async () => {
    try {
      // 'active' is a client-side meta-filter — fetch all then drop
      // the deleted rows. Server only knows specific statuses or all.
      const serverStatus =
        statusFilter === 'active' ? 'all' : statusFilter;
      const data = await listRecordings(200, serverStatus);
      const filtered =
        statusFilter === 'active'
          ? data.filter((r) => r.status !== 'deleted')
          : data;
      setRecordings(filtered);
      setError('');
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to fetch recordings');
    } finally {
      setLoading(false);
    }
  }, [statusFilter]);

  useEffect(() => {
    setLoading(true);
    void fetchRecordings();
    const interval = setInterval(() => void fetchRecordings(), 10_000);
    return () => clearInterval(interval);
  }, [fetchRecordings]);

  // Clear stale selection whenever the list shrinks.
  useEffect(() => {
    setSelected((prev) => {
      const next = new Set<string>();
      const ids = new Set(recordings.filter(isSelectable).map((r) => r.id));
      for (const id of prev) {
        if (ids.has(id)) next.add(id);
      }
      return next;
    });
  }, [recordings]);

  const selectable = useMemo(() => recordings.filter(isSelectable), [recordings]);
  const allSelected = selectable.length > 0 && selected.size === selectable.length;

  const toggleAll = () => {
    if (allSelected) {
      setSelected(new Set());
    } else {
      setSelected(new Set(selectable.map((r) => r.id)));
    }
  };

  const toggleOne = (id: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  /** What the last action said goes away when the next one starts. */
  const startAction = () => {
    setMessage('');
    setActionError(null);
  };

  const handleDeleteOne = async ({ id }: Recording) => {
    startAction();
    setBusy(true);
    setDeleteError(null);
    try {
      await deleteRecording(id);
      setConfirmDelete(null);
      setMessage(`Deleted recording ${truncateId(id)}`);
      await fetchRecordings();
    } catch (err) {
      setDeleteError(deleteErrorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleBulkDelete = async () => {
    startAction();
    setBusy(true);
    const chosen = recordings.filter((r) => selected.has(r.id));
    const failed: { id: string; line: string }[] = [];
    for (const r of chosen) {
      try {
        await deleteRecording(r.id);
      } catch (err) {
        failed.push({ id: r.id, line: `${describe(r)}: ${deleteErrorMessage(err)}` });
      }
    }
    setConfirmBulkDelete(false);
    // The failed ones stay selected, to try them again.
    setSelected(new Set(failed.map((f) => f.id)));
    const deleted = chosen.length - failed.length;
    if (deleted > 0) setMessage(`Deleted ${deleted} recording(s)`);
    if (failed.length > 0) {
      setActionError({
        text: `${failed.length} of ${chosen.length} recordings could not be deleted:`,
        failed: failed.map((f) => f.line),
      });
    }
    await fetchRecordings();
    setBusy(false);
  };

  const handleRerunCaptions = async (id: string) => {
    startAction();
    setRerunId(id);
    try {
      await rerunRecordingCaptions(id);
      setMessage(`Caption job re-run for recording ${truncateId(id)}`);
      await fetchRecordings();
    } catch (err) {
      setActionError({ text: rerunCaptionsErrorMessage(err) });
    } finally {
      setRerunId(null);
    }
  };

  const handleCleanup = async () => {
    startAction();
    setBusy(true);
    try {
      const resp = await cleanupRecordings();
      setConfirmCleanup(false);
      if (resp.retention_days === 0) {
        setMessage('Retention is disabled (retention_days = 0); nothing to do');
      } else {
        setMessage(
          `Cleanup complete: deleted ${resp.deleted} recording(s) older than ${resp.retention_days} days`,
        );
      }
      await fetchRecordings();
    } catch (err) {
      setConfirmCleanup(false);
      setActionError({ text: err instanceof Error ? err.message : 'Cleanup failed' });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div>
      <PageHeader
        title="Recordings"
        description="Stored recordings across all rooms — size, duration, and status. Auto-refreshes every 10 s."
        actions={
          <div className="mm-page-actions">
            {selected.size > 0 && (
              <button
                className="btn btn-danger"
                onClick={() => setConfirmBulkDelete(true)}
                disabled={busy || !isAdmin()}
              >
                Delete {selected.size} selected
              </button>
            )}
            <button
              className="btn btn-ghost"
              onClick={() => setConfirmCleanup(true)}
              disabled={busy || !isAdmin()}
            >
              Cleanup old recordings
            </button>
          </div>
        }
      />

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
          Filter:
        </span>
        {STATUS_OPTIONS.map((s) => (
          <button
            key={s}
            className={`btn btn-sm ${statusFilter === s ? '' : 'btn-ghost'}`}
            onClick={() => setStatusFilter(s)}
          >
            {s}
          </button>
        ))}
      </div>

      {error && (
        <div
          className="card"
          style={{ marginBottom: 'var(--mm-space-lg)', color: 'var(--mm-color-error)' }}
        >
          {error}
        </div>
      )}

      {actionError && (
        <div className="banner banner-danger rec-action-error" role="alert">
          {actionError.text}
          {actionError.failed && (
            <ul>
              {actionError.failed.map((line, i) => (
                <li key={i}>{line}</li>
              ))}
            </ul>
          )}
        </div>
      )}

      {message && (
        <div className="card" style={{ marginBottom: 'var(--mm-space-lg)' }}>
          {message}
        </div>
      )}

      {loading && !error ? (
        <div className="loading">Loading...</div>
      ) : recordings.length === 0 ? (
        <div className="card" style={{ textAlign: 'center', padding: '2rem' }}>
          <p style={{ color: 'var(--mm-color-text-secondary)' }}>No recordings</p>
        </div>
      ) : (
        <DataTable
          columns={['', 'ID', 'Title', 'Host', 'Type', 'Duration', 'Size', 'Status', 'Captions', 'Created', 'Actions']}
          headerCells={[
            <input
              type="checkbox"
              checked={allSelected}
              onChange={toggleAll}
              aria-label="Select all"
            />,
          ]}
          emptyTitle="No recordings"
        >
          {recordings.map((r) => (
                <tr key={r.id}>
                  <td>
                    {r.status !== 'deleted' && (
                      <input
                        type="checkbox"
                        checked={selected.has(r.id)}
                        onChange={() => toggleOne(r.id)}
                        disabled={isUnfinished(r)}
                        aria-label={`Select recording ${r.id}`}
                      />
                    )}
                  </td>
                  <td>
                    <span className="mono truncate" title={r.id}>
                      {truncateId(r.id)}
                    </span>
                  </td>
                  <td>
                    <span className="truncate" title={r.title ?? ''}>
                      {r.title ?? '-'}
                    </span>
                    {summaryPreview(r.summary) && (
                      <span
                        className="truncate cc-summary"
                        title={r.summary ?? ''}
                      >
                        {summaryPreview(r.summary)}
                      </span>
                    )}
                  </td>
                  <td>
                    <span className="truncate" title={r.host_user_id}>
                      {r.host_user_id}
                    </span>
                  </td>
                  <td>{r.media_type}</td>
                  <td>{formatDuration(r.duration_ms)}</td>
                  <td>{formatBytes(r.size_bytes)}</td>
                  <td>
                    <StatusPill status={r.status} />
                  </td>
                  <td>
                    {(() => {
                      const badge = captionBadgeOf(r);
                      return (
                        <span title={r.caption_error ?? undefined}>
                          <StatusPill status={badge.state} label={badge.label} />
                        </span>
                      );
                    })()}
                  </td>
                  <td>{formatTimestamp(r.created_at)}</td>
                  <td>
                    {r.status === 'deleted' && (
                      <span className="rec-note">Files deleted</span>
                    )}
                    {isUnfinished(r) && (
                      <span
                        className="rec-note"
                        title="It cannot be selected. Once its stream has ended, it can be deleted by itself."
                      >
                        Not finished
                      </span>
                    )}
                    {r.encrypted && r.status !== 'deleted' && (
                      <span
                        className="rec-note"
                        title="The stream was end-to-end encrypted, so only its viewers can play it"
                      >
                        Encrypted
                      </span>
                    )}
                    {!r.encrypted && (r.mp4_url || r.playback_url) && r.status === 'ready' && (
                      <button
                        className="btn btn-sm"
                        onClick={() => setPreviewRecording(r)}
                        style={{ marginRight: 6 }}
                      >
                        Preview
                      </button>
                    )}
                    {!r.encrypted && (r.status === 'ready' || r.status === 'failed') && (
                      <button
                        className="btn btn-ghost btn-sm cc-action-gap"
                        onClick={() => void handleRerunCaptions(r.id)}
                        disabled={rerunId !== null || !isAdmin()}
                        title="Re-run the caption job (source captions, translations, summary)"
                      >
                        {rerunId === r.id ? 'Re-running…' : 'Re-run captions'}
                      </button>
                    )}
                    {r.status !== 'deleted' && (
                      <button
                        className="btn btn-danger btn-sm"
                        onClick={() => {
                          setDeleteError(null);
                          setConfirmDelete(r);
                        }}
                        disabled={busy || !isAdmin()}
                      >
                        Delete
                      </button>
                    )}
                  </td>
                </tr>
              ))}
        </DataTable>
      )}

      {previewRecording && (
        <div className="dialog-overlay" onClick={() => setPreviewRecording(null)}>
          <div className="dialog" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 800 }}>
            <h3>{previewRecording.title ?? truncateId(previewRecording.id)}</h3>
            <PreviewVideo recording={previewRecording} />
            {previewRecording.summary && summaryPreview(previewRecording.summary, 500) && (
              <p className="cc-summary-full">
                {summaryPreview(previewRecording.summary, 500)}
              </p>
            )}
            {(() => {
              const badge = captionBadgeOf(previewRecording);
              return badge.state === 'ready' && previewRecording.caption_urls ? (
                <p className="cc-subs">
                  Subtitles: {Object.keys(previewRecording.caption_urls).join(', ')}
                </p>
              ) : null;
            })()}
            <div className="dialog-actions">
              <a
                className="btn btn-sm"
                href={mediaUrl(previewRecording.mp4_url || previewRecording.playback_url || '#')}
                target="_blank"
                rel="noopener noreferrer"
              >
                Open in new tab
              </a>
              <button className="btn btn-sm" onClick={() => setPreviewRecording(null)}>
                Close
              </button>
            </div>
          </div>
        </div>
      )}

      <ConfirmDialog
        open={confirmDelete !== null}
        title={confirmDelete ? `Delete ${describe(confirmDelete)}?` : ''}
        body={`${
          confirmDelete && isUnfinished(confirmDelete)
            ? 'This recording is not finished. If its stream is still live, end the stream first. '
            : ''
        }Its video, preview picture and captions are deleted for good. This cannot be undone.`}
        confirmLabel="Delete"
        tone="danger"
        busy={busy}
        error={deleteError}
        onConfirm={() => {
          if (confirmDelete) void handleDeleteOne(confirmDelete);
        }}
        onCancel={() => setConfirmDelete(null)}
      />

      {confirmBulkDelete && (
        <div className="dialog-overlay" onClick={() => setConfirmBulkDelete(false)}>
          <div className="dialog" onClick={(e) => e.stopPropagation()}>
            <h2>Delete {selected.size} recordings?</h2>
            <p>
              This will remove {selected.size} recording(s) from storage and mark
              them as deleted. This action cannot be undone.
            </p>
            <div className="dialog-actions">
              <button
                className="btn btn-ghost"
                onClick={() => setConfirmBulkDelete(false)}
                disabled={busy}
              >
                Cancel
              </button>
              <button
                className="btn btn-danger"
                onClick={handleBulkDelete}
                disabled={busy}
              >
                {busy ? 'Deleting...' : `Delete ${selected.size}`}
              </button>
            </div>
          </div>
        </div>
      )}

      {confirmCleanup && (
        <div className="dialog-overlay" onClick={() => setConfirmCleanup(false)}>
          <div className="dialog" onClick={(e) => e.stopPropagation()}>
            <h2>Run retention cleanup?</h2>
            <p>
              This will delete all recordings older than the configured
              retention window (<code>recording.retention_days</code>). Recordings
              are removed from storage and marked as deleted.
            </p>
            <div className="dialog-actions">
              <button
                className="btn btn-ghost"
                onClick={() => setConfirmCleanup(false)}
                disabled={busy}
              >
                Cancel
              </button>
              <button
                className="btn btn-danger"
                onClick={handleCleanup}
                disabled={busy}
              >
                {busy ? 'Running...' : 'Run Cleanup'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
