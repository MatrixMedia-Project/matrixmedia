import { useEffect, useState } from 'react';
import { listActiveStreams, type ActiveStream } from '../../api/CreatorApiClient';
import { getUserId } from '../../auth/AdminAuth';
import { StatusPill } from '../../components/studio/StatusPill';
import { BroadcastTranscodeControl } from './BroadcastTranscodeControl';
import { BroadcastCaptionsControl } from './BroadcastCaptionsControl';
import { EditStreamInfo } from './EditStreamInfo';

/** The caller's own live broadcasts. `GET /streams/active-mine` returns every
 *  active stream on the server (capped at 100), so filter by host here. */
export function myBroadcasts(streams: ActiveStream[], userId: string | null): ActiveStream[] {
  if (!userId) return [];
  return streams.filter((s) => s.host_user_id === userId);
}

/**
 * "Live now" on Creator Studio Home: each of the creator's live broadcasts
 * with its per-broadcast GPU transcode setting (FR-314a/c) and live-captions
 * setting. Broadcasting itself happens in the apps or the widget; this is
 * where a web user changes the settings for a broadcast that is on air.
 */
export function LiveBroadcasts({ pollMs }: { pollMs?: number }) {
  const [streams, setStreams] = useState<ActiveStream[] | null>(null);
  const [error, setError] = useState('');
  const [editing, setEditing] = useState<string | null>(null);
  const [titles, setTitles] = useState<Record<string, string>>({});

  useEffect(() => {
    void (async () => {
      try {
        setStreams(myBroadcasts(await listActiveStreams(), getUserId()));
      } catch (e) {
        setError(e instanceof Error ? e.message : 'Failed to load live broadcasts');
        setStreams([]);
      }
    })();
  }, []);

  return (
    <section className="card" aria-labelledby="live-now-title" style={{ marginBottom: 'var(--mm-space-md)' }}>
      <h2 id="live-now-title" className="section-title">
        Live now
      </h2>
      {streams === null && <div className="loading">Loading…</div>}
      {error && (
        <div role="alert" style={{ color: 'var(--mm-color-error)' }}>
          {error}
        </div>
      )}
      {streams !== null && !error && streams.length === 0 && (
        <p className="page-desc" style={{ margin: 0 }}>
          You&rsquo;re not live right now. While you broadcast, you can change GPU transcoding
          and live captions for that broadcast here.
        </p>
      )}
      {streams?.map((s) => (
        <div
          key={s.stream_id}
          style={{ display: 'grid', gap: '0.5rem', paddingTop: 'var(--mm-space-sm)' }}
        >
          <div>
            <StatusPill status="live" label="Live" />{' '}
            {/* A save on an untitled stream reports '': it is still untitled. */}
            <strong>{titles[s.stream_id] || s.title || 'Live stream'}</strong>{' '}
            <span className="mono" style={{ color: 'var(--mm-color-text-secondary)', fontSize: '0.8rem' }}>
              {s.room_id}
            </span>
            {' '}
            <button
              type="button"
              className="btn btn-secondary"
              onClick={() => setEditing(editing === s.stream_id ? null : s.stream_id)}
            >
              Edit info
            </button>
          </div>
          {editing === s.stream_id && (
            <EditStreamInfo
              streamId={s.stream_id}
              onSaved={(title) => {
                setTitles((t) => ({ ...t, [s.stream_id]: title }));
                setEditing(null);
              }}
            />
          )}
          <BroadcastTranscodeControl streamId={s.stream_id} pollMs={pollMs} />
          <BroadcastCaptionsControl streamId={s.stream_id} pollMs={pollMs} />
        </div>
      ))}
    </section>
  );
}
