import { useState, type FormEvent } from 'react';
import { signIn } from '../../api/creatorPage';
import { Problem, Sheet, said } from './Sheet';

/** Who somebody is. It does nothing else: whatever was tapped before is asked again after it. */
export function SignInSheet({
  creator,
  server,
  onIn,
  onClose,
}: {
  creator: string;
  server: string;
  onIn: (userId: string) => void;
  onClose: () => void;
}) {
  const [name, setName] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState('');
  const [elsewhere, setElsewhere] = useState(false);

  async function onSubmit(e: FormEvent) {
    e.preventDefault();
    setBusy(true);
    setProblem('');
    try {
      onIn(await signIn(name.trim(), password));
    } catch (error) {
      setProblem(said(error));
      setPassword('');
      setBusy(false);
    }
  }

  return (
    <Sheet title="Who are you?" onClose={onClose}>
      <form onSubmit={(e) => void onSubmit(e)}>
        <p className="cp-quiet">
          What {creator} lets you see belongs to your Matrix account. Take the one you use in the app.
        </p>
        <label className="cp-label">
          Matrix name
          <input
            className="cp-field"
            autoComplete="username"
            autoCapitalize="none"
            spellCheck={false}
            placeholder={`@name:${server}`}
            required
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
        </label>
        <label className="cp-label">
          Password
          <input
            className="cp-field"
            type="password"
            autoComplete="current-password"
            required
            value={password}
            onChange={(e) => setPassword(e.target.value)}
          />
        </label>
        <Problem text={problem} />
        <button className="cp-button cp-button--wide" type="submit" disabled={busy}>
          {busy ? 'Signing in…' : 'Sign in'}
        </button>
        {elsewhere ? (
          <p className="cp-quiet" role="status">
            This page knows only accounts of {server} so far. Do not type the password of another server here.
          </p>
        ) : (
          <button type="button" className="cp-button cp-button--soft cp-button--wide" onClick={() => setElsewhere(true)}>
            My account is on another server
          </button>
        )}
      </form>
    </Sheet>
  );
}
