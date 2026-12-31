import { useState } from 'react';
import { Problem, Sheet, said } from './Sheet';

/** A few words and one button: for asking to be let in, and for reporting. */
export function AskSheet({
  title,
  text,
  label,
  button,
  isRequired = false,
  maxLength,
  onSend,
  onClose,
}: {
  title: string;
  text: string;
  label: string;
  button: string;
  isRequired?: boolean;
  maxLength: number;
  /** Closes the sheet itself when it is done. */
  onSend: (words: string) => Promise<void>;
  onClose: () => void;
}) {
  const [words, setWords] = useState('');
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState('');

  async function onSubmit() {
    setBusy(true);
    setProblem('');
    try {
      await onSend(words.trim());
    } catch (e) {
      setProblem(said(e));
      setBusy(false);
    }
  }

  return (
    <Sheet title={title} onClose={onClose}>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void onSubmit();
        }}
      >
        <p className="cp-quiet">{text}</p>
        <label className="cp-label">
          {label}
          <textarea
            className="cp-field"
            rows={3}
            maxLength={maxLength}
            required={isRequired}
            value={words}
            onChange={(e) => setWords(e.target.value)}
          />
        </label>
        <Problem text={problem} />
        <button className="cp-button cp-button--wide" type="submit" disabled={busy}>
          {button}
        </button>
      </form>
    </Sheet>
  );
}
