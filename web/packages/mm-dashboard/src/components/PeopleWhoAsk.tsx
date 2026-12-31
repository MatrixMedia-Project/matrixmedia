import { useCallback, useEffect, useState } from 'react';
import { answerTierRequest, listTierRequests, type TierRequest } from '../api/CreatorApiClient';

/**
 * Whoever asks to be let into a free tier, on My Tiers. `canBeAsked`: one of the tiers on that page
 * is for people let in. Without one, only what is waiting is shown: a room's own tier is not there.
 */
export function PeopleWhoAsk({ canBeAsked }: { canBeAsked: boolean }) {
  const [requests, setRequests] = useState<TierRequest[]>([]);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');

  const load = useCallback(async () => {
    try {
      setRequests(await listTierRequests());
    } catch (e) {
      // An older server has no such list.
      if (canBeAsked) setError(e instanceof Error ? e.message : 'Could not load who asks');
    }
  }, [canBeAsked]);

  useEffect(() => {
    void load();
  }, [load]);

  async function answer(r: TierRequest, yes: boolean) {
    setBusyId(r.id);
    setError('');
    setMessage('');
    try {
      await answerTierRequest(r.id, yes);
      setMessage(yes ? `${r.user_id} is in “${r.tier_name}”.` : `${r.user_id} was not let in, and is not told.`);
      await load();
    } catch (e) {
      // Taken back or answered elsewhere: the list says how it is now.
      await load();
      setError(e instanceof Error ? e.message : 'Could not answer');
    } finally {
      setBusyId(null);
    }
  }

  if (!canBeAsked && requests.length === 0 && !message && !error) return null;
  return (
    <section className="card cc-card form-card ask-card" aria-labelledby="people-who-ask-title">
      <h2 id="people-who-ask-title" className="section-title cc-card-title">
        People who ask
      </h2>
      {requests.length === 0 ? (
        <p className="cc-desc">Nobody is waiting for an answer.</p>
      ) : (
        <ul className="ask-list">
          {requests.map((r) => (
            <li key={r.id}>
              <div>
                <strong>{r.user_id}</strong> asks for “{r.tier_name}” (level {r.tier_level})
                {r.note && <div className="cc-desc">{r.note}</div>}
                <div className="cc-desc">{new Date(r.asked_at * 1000).toLocaleString()}</div>
              </div>
              <div className="cc-row">
                <button
                  className="btn btn-sm btn-primary"
                  aria-label={`Let ${r.user_id} in`}
                  disabled={busyId !== null}
                  onClick={() => void answer(r, true)}
                >
                  Let in
                </button>
                <button
                  className="btn btn-sm btn-ghost"
                  aria-label={`Do not let ${r.user_id} in`}
                  disabled={busyId !== null}
                  onClick={() => void answer(r, false)}
                >
                  No
                </button>
              </div>
            </li>
          ))}
        </ul>
      )}
      <div aria-live="polite" className="cc-status">
        {message && <span>{message}</span>}
        {error && (
          <span role="alert" className="cc-error">
            {error}
          </span>
        )}
      </div>
    </section>
  );
}
