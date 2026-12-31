import { useEffect, useRef, useState } from 'react';

import {
  clearPaywallClaims,
  getPaywallClaims,
  keepPaywallClaims,
  newPaywallSecret,
  type PaywallClaim,
} from '../api/paywallClaims';
import {
  getPaywallToken,
  paywallTokenKey,
  setPaywallToken,
  type PaywallKind,
} from '../api/paywallToken';
import { ApiError, viewerApi } from '../api/ViewerApiClient';
import { QrCode } from './QrCode';

interface PaywallSheetProps {
  kind: PaywallKind;
  /** Stream or recording id the price unlocks. */
  targetId: string;
  /** Share grant id from the `?grant=` link. */
  grantId: string;
  /** Price in sats, from the stream/recording info. */
  priceSats: number;
  /** Called once, with the bearer access token, when payment settles. */
  onPaid: (accessToken: string) => void;
}

/** How often the server is asked; less often once the invoice is over or half an hour has passed. */
const ASK_MS = 2_500;
const ASK_LATE_MS = 15_000;
const ASK_OFTEN_FOR_MS = 30 * 60_000;
/** A link that ends sooner than this is worth a word before a browser wallet pays by itself. */
const ENDS_SOON_MS = 60 * 60_000;
/** After this long without an answer the visitor may have paid and wonder. */
const LONG_MS = 60_000;

type WebLnProvider = {
  enable: () => Promise<void>;
  /** Whatever the extension answers; it should have the preimage as text. */
  sendPayment: (bolt11: string) => Promise<{ preimage?: unknown } | undefined>;
};

function webln(): WebLnProvider | undefined {
  if (typeof window === 'undefined') return undefined;
  return (window as unknown as { webln?: WebLnProvider }).webln;
}

function api(kind: PaywallKind) {
  return kind === 'stream'
    ? {
        invoice: viewerApi.createStreamPaywallInvoice.bind(viewerApi),
        proof: viewerApi.submitStreamPaywallProof.bind(viewerApi),
        status: viewerApi.pollStreamPaywallStatus.bind(viewerApi),
      }
    : {
        invoice: viewerApi.createRecordingPaywallInvoice.bind(viewerApi),
        proof: viewerApi.submitRecordingPaywallProof.bind(viewerApi),
        status: viewerApi.pollRecordingPaywallStatus.bind(viewerApi),
      };
}

const statusOf = (e: unknown) => (e instanceof ApiError ? e.status : undefined);

/** Why nothing can be paid over this link any more, when the server's answer says so. */
function deadLink(e: unknown): string | null {
  const status = statusOf(e);
  if (status === 404) return 'This link does not work any more.';
  if (status === 402) return 'This is only for subscribers now.';
  if (status === 403) return 'This link is for one viewer, and it is already paid.';
  return null;
}

/** The server has read the proof and does not take it, so sending it again is no use. */
function refusesProof(e: unknown): boolean {
  const status = statusOf(e);
  return status === 400 || status === 422;
}

/** Without a wallet window: the page was loaded again while the browser wallet was asked. */
function afterReload(claims: PaywallClaim[]): PaywallClaim[] {
  return claims.map((c) => (c.shown === 'browser' ? { ...c, shown: withoutBrowser(c) } : c));
}

/** What the visitor sees when no browser wallet pays. */
function withoutBrowser(c: PaywallClaim): PaywallClaim['shown'] {
  return c.walletConfirms ? 'open' : 'warning';
}

/**
 * Anonymous Lightning paywall for a priced share link (slice 2).
 *
 * The money goes from the visitor's wallet to the creator's; neither this page nor the server
 * sees it. The server learns of it from the creator's wallet service, when that can be asked,
 * and otherwise from the payment preimage: a browser wallet (WebLN) brings it, any other
 * visitor has to copy it. So a visitor is warned before paying when only that will help, and
 * the page never claims that nothing was paid.
 *
 * The invoices given to this browser are kept and looked after until one is paid, whatever is
 * on the page (see paywallClaims).
 */
export function PaywallSheet({ kind, targetId, grantId, priceSats, onPaid }: PaywallSheetProps) {
  const [claims, setClaims] = useState(() => afterReload(getPaywallClaims(kind, targetId, grantId)));
  const [creating, setCreating] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const [dead, setDead] = useState<string | null>(null);
  /** A link for one viewer was opened in another tab of this browser. */
  const [elsewhere, setElsewhere] = useState(false);
  /** This tab was open at the offer meanwhile. */
  const [paidInAnotherTab, setPaidInAnotherTab] = useState(false);
  const [long, setLong] = useState(false);
  const [over, setOver] = useState(false);
  const latest = useRef(claims);
  const done = useRef(false);
  const ended = useRef(false);
  const heading = useRef<HTMLHeadingElement>(null);
  const pressed = useRef(false);

  const what = kind === 'stream' ? 'stream' : 'recording';
  // Whoever does not want to pay a second invoice may still have paid the first.
  const claim = [...claims].reverse().find((c) => c.shown !== 'hidden');

  /** Nothing can be paid over this link any more. */
  function end(why: string) {
    ended.current = true;
    setDead(why);
  }

  /** Change what is known of one invoice, or add it. */
  function keep(changed: PaywallClaim) {
    const known = latest.current.some((c) => c.claimId === changed.claimId)
      ? latest.current.map((c) => (c.claimId === changed.claimId ? changed : c))
      : [...latest.current, changed];
    latest.current = keepPaywallClaims(kind, targetId, grantId, known);
    setClaims(latest.current);
  }

  function open(token: string) {
    if (done.current) return;
    done.current = true;
    setPaywallToken(kind, targetId, grantId, token);
    clearPaywallClaims(kind, targetId, grantId);
    onPaid(token);
  }

  /** Bring the proof of a payment to the server; throws when it does not take it. */
  async function prove(paid: PaywallClaim, preimage: string) {
    const proof = await api(kind).proof(targetId, grantId, paid.claimId, preimage);
    open(proof.access_token ?? paid.secret);
  }

  /** The browser wallet says it has paid, and there is no proof that the server takes. */
  function withoutProof(paid: PaywallClaim) {
    keep({ ...paid, preimage: undefined, maybePaid: true, shown: 'open' });
  }

  // Look after every invoice until one is paid: bring its proof when there is one, otherwise
  // ask whether it is paid. One question at a time.
  const ids = claims.map((c) => c.claimId).join();
  useEffect(() => {
    if (!ids || dead) return;
    let stopped = false;
    let asking = false;
    let timer: number | undefined;
    const since = Date.now();
    const askedAt = new Map<string, number>();

    /** Why nothing can be paid with this invoice any more, or null. */
    async function lookAfter(c: PaywallClaim, always: boolean): Promise<string | null> {
      try {
        if (c.preimage) {
          await prove(c, c.preimage);
          return null;
        }
        // Nobody but the visitor can prove a payment to a silent wallet, so this only tells
        // whether the link still lives, and whether a proof has arrived whose answer got lost.
        const last = askedAt.get(c.claimId);
        const early = last !== undefined && Date.now() - last < ASK_LATE_MS;
        if (!c.walletConfirms && early && !always) return null;
        askedAt.set(c.claimId, Date.now());
        const answer = await api(kind).status(targetId, grantId, c.claimId);
        if (!stopped && answer.status === 'succeeded') open(answer.access_token ?? c.secret);
        return null;
      } catch (e) {
        if (c.preimage && refusesProof(e) && !stopped) withoutProof(c);
        // Anything but a dead link passes; again in a moment.
        return deadLink(e);
      }
    }

    async function ask() {
      if (stopped || asking || done.current) return;
      window.clearTimeout(timer);
      // A link for one viewer opens once, so not in a tab that nobody looks at. It asks when
      // the visitor comes back to it.
      if (document.visibilityState === 'hidden' && latest.current.some((c) => c.singleUse)) return;
      asking = true;
      // A link for one viewer is refused for every invoice but the paid one, and that can be an
      // older invoice of this visitor. So the link is dead only when all of them are refused.
      const all = [...latest.current].reverse();
      const refused: string[] = [];
      for (const c of all) {
        const why = await lookAfter(c, refused.length > 0);
        if (stopped || done.current) return;
        if (why) refused.push(why);
      }
      if (refused.length === all.length && refused[0]) {
        end(refused[0]);
        return;
      }
      asking = false;
      const now = Date.now();
      const often = latest.current.some(
        (c) => c.preimage || (now - since < ASK_OFTEN_FOR_MS && now < c.payableUntil),
      );
      timer = window.setTimeout(ask, often ? ASK_MS : ASK_LATE_MS);
    }
    const whenBack = () => {
      if (document.visibilityState === 'visible') void ask();
    };

    void ask();
    document.addEventListener('visibilitychange', whenBack);
    return () => {
      stopped = true;
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', whenBack);
    };
    // The functions only use props and refs that belong to the same link.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ids, dead, kind, targetId, grantId]);

  // Another tab with the same link has paid.
  useEffect(() => {
    const key = paywallTokenKey(kind, targetId, grantId);
    const other = (e: StorageEvent) => {
      if (e.key !== key || !e.newValue || done.current) return;
      if (latest.current.some((c) => c.singleUse)) {
        done.current = true;
        setElsewhere(true);
      } else if (latest.current.length > 0) {
        open(e.newValue);
      } else {
        // Without an invoice this tab does not know whether the link opens only once, and must
        // not take the video away from the tab that somebody has paid in.
        setPaidInAnotherTab(true);
      }
    };
    window.addEventListener('storage', other);
    return () => window.removeEventListener('storage', other);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind, targetId, grantId]);

  const onPage = useRef(true);
  useEffect(() => {
    onPage.current = true;
    return () => void (onPage.current = false);
  }, []);

  // What the visitor is told changes with time, not only with answers.
  const shownId = claim?.claimId;
  const payableUntil = claim?.payableUntil;
  useEffect(() => {
    setLong(false);
    setOver(false);
    if (payableUntil === undefined) return;
    const left = Math.max(payableUntil - Date.now(), 0);
    const timers = [
      window.setTimeout(() => setLong(true), LONG_MS),
      window.setTimeout(() => setOver(true), Math.min(left, 2 ** 31 - 1)),
    ];
    return () => timers.forEach((t) => window.clearTimeout(t));
  }, [shownId, payableUntil]);

  // The button that was pressed is gone, so the focus goes to what came instead.
  const shown = claim?.shown;
  useEffect(() => {
    if (pressed.current) heading.current?.focus();
    pressed.current = false;
  }, [shownId, shown]);

  async function pay() {
    const owned = getPaywallToken(kind, targetId, grantId);
    if (owned) {
      open(owned);
      return;
    }
    setCreating(true);
    setProblem(null);
    const secret = newPaywallSecret();
    try {
      const invoice = await api(kind).invoice(targetId, grantId, secret);
      // Meanwhile an older invoice was paid, here or in another tab, or the link or the broadcast
      // has ended: nothing to pay any more.
      const paidMeanwhile = done.current || getPaywallToken(kind, targetId, grantId) !== null;
      if (paidMeanwhile || ended.current || !onPage.current) return;
      const wallet = webln();
      // An older server sends only the time of day.
      const payableFor =
        invoice.payable_for_secs ?? (Date.parse(invoice.expires_at) - Date.now()) / 1000;
      const next: PaywallClaim = {
        claimId: invoice.claim_id,
        bolt11: invoice.bolt11,
        amountSats: invoice.amount_sats,
        payableUntil: Date.now() + payableFor * 1000,
        linkEndsAt: invoice.link_ends_at ?? '',
        singleUse: invoice.single_use ?? false,
        walletConfirms: invoice.wallet_confirms,
        isMock: invoice.is_mock,
        secret,
        shown: 'open',
      };
      const notice = next.singleUse || Date.parse(next.linkEndsAt) - Date.now() < ENDS_SOON_MS;
      pressed.current = true;
      if (wallet && !notice) void payInBrowser(next);
      else keep({ ...next, shown: wallet ? 'notice' : withoutBrowser(next) });
    } catch (e) {
      const full = e instanceof ApiError && e.code === 'MM_ROOM_FULL';
      setProblem(
        full
          ? 'All places are taken. Try again later.'
          : statusOf(e) === 429
            ? 'Many people are paying at the moment. Try again in a minute.'
            : (e as Error).message,
      );
    } finally {
      setCreating(false);
    }
  }

  async function payInBrowser(unpaid: PaywallClaim) {
    const wallet = webln();
    if (!wallet) {
      keep({ ...unpaid, shown: withoutBrowser(unpaid) });
      return;
    }
    const paying: PaywallClaim = { ...unpaid, shown: 'browser', maybePaid: true };
    keep(paying);
    let preimage: unknown;
    try {
      await wallet.enable();
      preimage = (await wallet.sendPayment(paying.bolt11))?.preimage;
    } catch {
      // The visitor said no, or it cannot pay: any other wallet can.
      const now = latest.current.find((c) => c.claimId === paying.claimId) ?? paying;
      keep({
        ...now,
        maybePaid: false,
        shown: now.shown === 'browser' ? withoutBrowser(now) : now.shown,
      });
      return;
    }
    if (typeof preimage !== 'string' || !preimage) {
      withoutProof(paying);
      return;
    }
    // It has paid. Whatever goes wrong now, the proof is kept and sent again.
    const paid: PaywallClaim = { ...paying, preimage };
    keep(paid);
    try {
      await prove(paid, preimage);
    } catch (e) {
      // Anything else is sent again with the next round of questions.
      if (refusesProof(e)) withoutProof(paid);
    }
  }

  /** A code belongs to one of the invoices of this browser, not always to the newest. */
  async function enterCode(code: string) {
    const refused: string[] = [];
    const all = [...latest.current].reverse();
    for (const c of all) {
      try {
        await prove(c, code);
        return;
      } catch (e) {
        const why = deadLink(e);
        if (why) refused.push(why);
        else if (!refusesProof(e)) throw e;
      }
    }
    if (refused.length === all.length && refused[0]) {
      end(refused[0]);
      return;
    }
    throw new ApiError(
      'This code does not belong to the invoice. Look for the payment proof or preimage, not the payment hash.',
      400,
    );
  }

  const paid = claims.some((c) => c.preimage);
  const code = claim && (long || over || !claim.walletConfirms);
  const h3 = (text: string) => (
    <h3 ref={heading} tabIndex={-1}>
      {text}
    </h3>
  );
  /** What can disappoint somebody after paying, said before. */
  const goodToKnow = (c: PaywallClaim) => {
    const kept = getPaywallClaims(kind, targetId, grantId).some((k) => k.claimId === c.claimId);
    const end = new Date(c.linkEndsAt);
    const when = Number.isNaN(end.getTime())
      ? null
      : end.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
    return (
      <p className="mm-paywall__text">
        {!kept &&
          'Your browser does not let this page remember the payment: keep this page open until the video starts. '}
        {c.singleUse
          ? 'This link opens only once: do not close or reload the page while you watch. '
          : kept && 'This browser remembers your payment. '}
        {kind === 'stream' && 'You can watch until the broadcast ends. '}
        {when &&
          (kind === 'stream'
            ? `The link lets you in until ${when}.`
            : `You can watch until ${when}; then the link ends.`)}
      </p>
    );
  };
  const mayHavePaid = claim?.maybePaid && claim.shown !== 'browser' && (
    <p className="mm-paywall__note">
      Your browser wallet may have paid this already. Look there before you pay again.
    </p>
  );

  return (
    <div className="mm-paywall" role="region" aria-label="Pay to watch">
      <h2 className="mm-paywall__title">
        This {what} costs {priceSats} sats
      </h2>

      {problem && (
        <p className="mm-paywall__error" role="alert">
          {problem}
        </p>
      )}

      {elsewhere ? (
        <p className="mm-paywall__status" role="status">
          You have paid, and the {what} is open in another tab of this browser. This link opens
          only once.
        </p>
      ) : dead ? (
        <>
          <p className="mm-paywall__error" role="alert">
            {dead} If you have paid, show{' '}
            {claims.length > 1 ? 'the invoice you paid' : 'this invoice'} to the creator.
          </p>
          {[...claims].reverse().map((c) => (
            <InvoiceText key={c.claimId} bolt11={c.bolt11} />
          ))}
        </>
      ) : paid ? (
        <p className="mm-paywall__status" role="status">
          You have paid. The {what} opens in a moment.
        </p>
      ) : paidInAnotherTab ? (
        <>
          <p className="mm-paywall__status" role="status">
            You have paid for this link in another tab of this browser.
          </p>
          <button type="button" className="mm-btn mm-paywall__pay" onClick={pay}>
            Watch here
          </button>
        </>
      ) : !claim ? (
        <>
          <p className="mm-paywall__text">
            Pay with a Lightning wallet. You need no account.
          </p>
          <button type="button" className="mm-btn mm-paywall__pay" onClick={pay} disabled={creating}>
            {creating ? 'One moment…' : `Pay ${priceSats} sats`}
          </button>
        </>
      ) : claim.shown === 'notice' || claim.shown === 'browser' ? (
        <>
          {h3(
            claim.shown === 'notice'
              ? 'Read this before you pay'
              : 'Confirm the payment in your browser wallet',
          )}
          {goodToKnow(claim)}
          {claim.shown === 'notice' && (
            <button
              type="button"
              className="mm-btn"
              onClick={() => {
                pressed.current = true;
                void payInBrowser(claim);
              }}
            >
              Pay with the browser wallet
            </button>
          )}
          <button
            type="button"
            className="mm-btn mm-btn--secondary"
            onClick={() => {
              pressed.current = true;
              keep({ ...claim, shown: withoutBrowser(claim) });
            }}
          >
            Use another wallet
          </button>
        </>
      ) : claim.shown === 'warning' ? (
        <div className="mm-paywall__warning">
          {h3('Read this before you pay')}
          {mayHavePaid}
          <p>
            The creator’s wallet does not tell us that you have paid. After paying you need a code
            from <strong>your own wallet</strong>: the payment proof, also called preimage, 64
            letters and digits. Not every wallet shows it. Without the code the {what} stays
            closed, and we cannot give the money back.
          </p>
          <div className="mm-paywall__actions">
            <button
              type="button"
              className="mm-btn"
              onClick={() => {
                pressed.current = true;
                keep({ ...claim, shown: 'open' });
              }}
            >
              My wallet shows it, show the invoice
            </button>
            <button
              type="button"
              className="mm-btn mm-btn--secondary"
              onClick={() => keep({ ...claim, shown: 'hidden' })}
            >
              Don’t pay
            </button>
          </div>
        </div>
      ) : (
        <>
          {h3('Pay with your Lightning wallet')}
          {claim.isMock && (
            <p className="mm-paywall__mock">Sandbox invoice: test money, not real sats.</p>
          )}
          {mayHavePaid}
          {claim.amountSats !== priceSats && (
            <p className="mm-paywall__note">
              This invoice is for {claim.amountSats} sats. The price has changed since.
            </p>
          )}
          {goodToKnow(claim)}
          <p className="mm-paywall__text">Scan this, or copy the invoice:</p>
          {/* Capital letters make a smaller code, and wallets read them the same. */}
          <QrCode
            text={`LIGHTNING:${claim.bolt11.toUpperCase()}`}
            label="QR code of the invoice"
          />
          <InvoiceText bolt11={claim.bolt11} payable />
          <p className="mm-paywall__status" role="status">
            {!claim.walletConfirms
              ? over
                ? 'The time to pay this invoice is over. Paid already? Put the code from your wallet in here. Not paid? Get a new invoice.'
                : 'After paying, put the code from your wallet in here.'
              : over
                ? `The time to pay this invoice is over. Paid already? Then the ${what} opens as soon as the payment is confirmed. Not paid? Get a new invoice.`
                : long
                  ? `No confirmation yet. If you have paid, the code from your wallet opens the ${what}.`
                  : `Waiting for your payment. The ${what} opens by itself.`}
          </p>
          {code && (
            <CodeField
              hint={
                claim.walletConfirms
                  ? 'The code is the payment proof, also called preimage, 64 letters and digits. Not every wallet shows it. Without it, keep this page open; we go on checking.'
                  : 'The payment proof, also called preimage, 64 letters and digits. Your wallet shows it in the details of the payment.'
              }
              onCode={enterCode}
            />
          )}
          {(over || claim.amountSats !== priceSats) && (
            <button type="button" className="mm-btn mm-btn--secondary" onClick={pay} disabled={creating}>
              Get a new invoice
            </button>
          )}
        </>
      )}
    </div>
  );
}

function InvoiceText({ bolt11, payable = false }: { bolt11: string; payable?: boolean }) {
  function copy() {
    void navigator.clipboard?.writeText(bolt11).catch(() => {
      /* clipboard may be blocked — the textarea is selectable by hand */
    });
  }
  return (
    <>
      <textarea
        readOnly
        className="mm-paywall__bolt11"
        aria-label="Invoice"
        value={bolt11}
        rows={4}
        onFocus={(e) => e.currentTarget.select()}
      />
      <div className="mm-paywall__actions">
        <button type="button" className="mm-btn" onClick={copy}>
          Copy invoice
        </button>
        {payable && (
          <a className="mm-btn mm-btn--secondary" href={`lightning:${bolt11}`}>
            Open in wallet
          </a>
        )}
      </div>
    </>
  );
}

function CodeField({ hint, onCode }: { hint: string; onCode: (code: string) => Promise<void> }) {
  const [code, setCode] = useState('');
  const [checking, setChecking] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  async function check() {
    setChecking(true);
    setProblem(null);
    try {
      await onCode(code.trim());
    } catch (e) {
      setProblem(e instanceof ApiError ? e.message : 'No connection. Try again in a moment.');
      setChecking(false);
    }
  }

  return (
    <div className="mm-paywall__proof">
      <p className="mm-paywall__hint" id="mm-paywall-code-hint">
        {hint}
      </p>
      <input
        type="text"
        className="mm-paywall__proof-input"
        aria-label="Code from your wallet"
        aria-describedby="mm-paywall-code-hint"
        placeholder="64-character payment preimage"
        autoComplete="off"
        spellCheck={false}
        value={code}
        onChange={(e) => setCode(e.target.value)}
        disabled={checking}
      />
      {problem && (
        <p className="mm-paywall__error" role="alert">
          {problem}
        </p>
      )}
      <button type="button" className="mm-btn" disabled={checking || !code.trim()} onClick={check}>
        {checking ? 'Checking…' : 'Check the code'}
      </button>
    </div>
  );
}
