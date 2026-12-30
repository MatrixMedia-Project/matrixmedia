import { useCallback, useEffect, useState } from 'react';
import { getIngestRecording, putIngestRecording, type IngestRecording } from '../../api/CreatorApiClient';
import { classifyCaptionsDefaultFailure } from './captionsModel';

type Phase = 'loading' | 'unavailable' | 'failed' | 'ready';

export const INGEST_RECORDING_COPY = {
  title: 'Record my OBS broadcasts',
  loadFailed: 'Could not load this setting.',
  saveFailed: 'Could not save. Your choice has not changed.',
  unavailable: 'This server cannot record OBS broadcasts by itself yet.',
};

/** Why the last broadcast was not recorded, and what to do about it. */
export function problemText(code: string): string {
  switch (code) {
    case 'b_frames':
      return 'the encoder sends B-frames. Set B-frames to 0 (in OBS: Settings, Output, Streaming) and start the broadcast again.';
    case 'unsupported_codec':
      return 'its video format cannot be recorded. Use an H.264 encoder.';
    case 'balance_too_low':
      return 'your balance was too low.';
    default:
      return 'the server could not start the recording.';
  }
}

/**
 * Whether the server records what the creator broadcasts with OBS or another encoder, on
 * Profile → Defaults beside the stream keys: an encoder has no record button. Like the cards
 * above it saves on change through its own endpoint and flips back if the save fails.
 */
export function IngestRecordingCard() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [choice, setChoice] = useState<IngestRecording>({ enabled: false, problem: null });
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');

  const load = useCallback(async () => {
    setPhase('loading');
    setError('');
    try {
      setChoice(await getIngestRecording());
      setPhase('ready');
    } catch (e) {
      if (classifyCaptionsDefaultFailure(e) === 'unavailable') {
        setPhase('unavailable');
      } else {
        setPhase('failed');
        setError(INGEST_RECORDING_COPY.loadFailed);
      }
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function onToggle(enabled: boolean) {
    if (saving) return;
    const previous = choice;
    setChoice({ ...choice, enabled });
    setSaving(true);
    setError('');
    setMessage('');
    try {
      const saved = await putIngestRecording(enabled);
      setChoice(saved);
      setMessage(saved.enabled ? 'Saved. Your next broadcast will be recorded.' : 'Saved. Your next broadcast will not be recorded.');
    } catch {
      setChoice(previous);
      setError(INGEST_RECORDING_COPY.saveFailed);
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="card cc-card" aria-labelledby="ingest-recording-title" data-testid="ingest-recording-card">
      <h2 id="ingest-recording-title" className="section-title cc-card-title">
        {INGEST_RECORDING_COPY.title}
      </h2>
      <p className="cc-desc">
        Recording starts by itself when OBS or another encoder connects with your stream key or one of your labelled
        keys. Who can watch it is your default recording minimum tier above. It appears under past broadcasts, a
        little after the end.
      </p>

      {phase === 'loading' && <div className="loading">Loading…</div>}

      {phase === 'unavailable' && <div role="status">{INGEST_RECORDING_COPY.unavailable}</div>}

      {phase === 'failed' && (
        <div className="cc-row">
          <span role="alert" className="cc-error">
            {error}
          </span>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {phase === 'ready' && (
        <>
          <label className="cc-row">
            <input
              type="checkbox"
              role="switch"
              checked={choice.enabled}
              disabled={saving}
              aria-describedby="ingest-recording-status"
              onChange={(e) => void onToggle(e.target.checked)}
            />
            <span>Record every broadcast from an encoder</span>
          </label>
          {choice.problem && (
            <p className="cc-status cc-error">
              Your broadcast of {new Date(choice.problem.at).toLocaleString()} was not recorded:{' '}
              {problemText(choice.problem.code)}
            </p>
          )}
          <div id="ingest-recording-status" aria-live="polite" className="cc-status">
            {saving && <span>Saving…</span>}
            {!saving && message && <span>{message}</span>}
            {!saving && error && (
              <span role="alert" className="cc-error">
                {error}
              </span>
            )}
          </div>
        </>
      )}
    </section>
  );
}
