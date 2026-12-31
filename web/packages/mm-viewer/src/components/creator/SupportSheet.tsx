import { useState } from 'react';
import { support, type Invoice } from '../../api/creatorPage';
import { invoiceSats } from '../../api/lightningAmount';
import { QrCode } from '../QrCode';
import { Problem, Sheet, said } from './Sheet';

const dollars = (cents: number) =>
  `$${(cents / 100).toLocaleString('en-US', { minimumFractionDigits: cents % 100 ? 2 : 0 })}`;

/** Three sums that this server takes. */
export function sums(min: number, max: number): number[] {
  const fit = [200, 500, 2000, 5000, 10000].filter((cents) => cents >= min && cents <= max).slice(0, 3);
  return fit.length ? fit : [min];
}

/** Money from the visitor's wallet to the creator's. No account, and nothing opens by it. */
export function SupportSheet({
  name,
  creator,
  limits,
  onClose,
}: {
  /** The name in the address of the page. */
  name: string;
  creator: string;
  limits: { min_cents: number; max_cents: number };
  onClose: () => void;
}) {
  const choices = sums(limits.min_cents, limits.max_cents);
  const [cents, setCents] = useState(choices[1] ?? choices[0] ?? limits.min_cents);
  const [words, setWords] = useState('');
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState('');
  const [invoice, setInvoice] = useState<Invoice | null>(null);
  const [copied, setCopied] = useState('');

  async function onGive() {
    setBusy(true);
    setProblem('');
    try {
      const got = await support(name, cents, words.trim());
      // A wallet pays what the invoice says, so that has to be what is shown.
      if (invoiceSats(got.invoice) !== got.amount_sats) throw new Error('The invoice is wrong, and was not used.');
      setInvoice(got);
    } catch (e) {
      setProblem(said(e));
    } finally {
      setBusy(false);
    }
  }

  async function onCopy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopied('Copied.');
    } catch {
      setCopied('Your browser does not allow copying here.');
    }
  }

  if (invoice) {
    const code = `lightning:${invoice.invoice}`;
    return (
      // Another sheet, not the same one: the focus goes to it, and its name is read out.
      <Sheet key="pay" title="Pay with your Lightning wallet" onClose={onClose}>
        <div className="cp-qr">
          <QrCode text={code.toUpperCase()} label="The invoice as a code for your wallet" />
        </div>
        <p className="cp-quiet">
          {dollars(invoice.amount_cents)}, {invoice.amount_sats.toLocaleString('en-US')} sats at today&apos;s rate. The
          wallet of {creator} receives it, and your own wallet tells you when it has arrived.
        </p>
        <a className="cp-button cp-button--gift cp-button--wide" href={code}>
          Open my wallet
        </a>
        <button
          type="button"
          className="cp-button cp-button--soft cp-button--wide"
          onClick={() => void onCopy(invoice.invoice)}
        >
          Copy the invoice
        </button>
        <p role="status" className="cp-quiet">
          {copied}
        </p>
      </Sheet>
    );
  }

  return (
    <Sheet title={`Support ${creator}`} onClose={onClose}>
      <p className="cp-quiet">Your money goes straight to {creator}. It is a gift and opens nothing.</p>
      <div className="cp-sums" role="group" aria-label="How much">
        {choices.map((sum) => (
          <button
            key={sum}
            type="button"
            className={sum === cents ? 'cp-button' : 'cp-button cp-button--soft'}
            aria-pressed={sum === cents}
            onClick={() => setCents(sum)}
          >
            {dollars(sum)}
          </button>
        ))}
      </div>
      <label className="cp-label">
        A few words, if you like
        <input className="cp-field" maxLength={150} value={words} onChange={(e) => setWords(e.target.value)} />
      </label>
      <Problem text={problem} />
      <button
        type="button"
        className="cp-button cp-button--gift cp-button--wide"
        disabled={busy}
        onClick={() => void onGive()}
      >
        {busy ? 'Asking the wallet…' : `Support with ${dollars(cents)}`}
      </button>
    </Sheet>
  );
}
