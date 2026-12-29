import { useEffect, useState } from 'react';

import {
  clearPairing,
  getPairing,
  parsePairingUri,
  payInvoice as nwcPayInvoice,
  setPairing,
  type NwcPairing,
} from '../api/NwcClient';
import { invoiceSats, OLD_SERVER_SATS_PER_USD, satsFor } from '../api/lightningAmount';
import { ApiError, viewerApi } from '../api/ViewerApiClient';
import type {
  CreateDonationResponse,
  LightningInvoice,
  PaymentProvider,
} from '../types';

interface TipModalProps {
  /** Stream the tip is directed to. */
  streamId: string;
  /** False when the host turned Lightning tips off: card only. */
  allowLightning?: boolean;
  /** Called when the user dismisses the modal. */
  onClose: () => void;
}

/** What is known about the price of a dollar in sats. */
type RateState =
  | { kind: 'loading' }
  | { kind: 'known'; satsPerUsd: number }
  /** A server that has no rate route and counts in its own way. */
  | { kind: 'old-server' }
  /** Lightning cannot be offered now. */
  | { kind: 'unknown'; message: string };

const RATE_UNKNOWN =
  'The price for Lightning is not known at the moment. You can tip by card, or try again later.';
const RATE_CHANGED =
  'The rate has changed. Please look at the new number of sats and press Continue again.';
const WRONG_INVOICE =
  'The invoice asks for another number of sats than the one shown here, so it was not used. Nothing was paid.';

function rateProblem(e: unknown): RateState {
  const signIn = e instanceof ApiError && e.status === 401;
  return { kind: 'unknown', message: signIn ? e.message : RATE_UNKNOWN };
}

const dollars = (cents: number) => `$${(cents / 100).toFixed(2)}`;
const inSats = (sats: number) => `${sats.toLocaleString('en-US')} sats`;

type FlowState =
  | { kind: 'pick'; notice?: string }
  | { kind: 'creating' }
  | { kind: 'lightning'; invoice: LightningInvoice; sats: number; donationId: string; preimageDraft: string; submitting: boolean; submitError?: string }
  | { kind: 'stripe-redirect'; checkoutUrl: string }
  | { kind: 'sent' }
  | { kind: 'error'; message: string };

/// Minimal WebLN type — declared inline so we don't drag a new dep.
type WebLN = {
  enable: () => Promise<void>;
  sendPayment: (bolt11: string) => Promise<{ preimage: string }>;
};

declare global {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  interface Window { webln?: WebLN }
}

const PRESET_AMOUNTS_CENTS = [100, 500, 1000, 2500];

/**
 * Donor-facing tip flow. Renders amount picker + provider selector,
 * calls `POST /donations`, and surfaces the response (Stripe redirect
 * or Lightning BOLT11 + proof of payment).
 *
 * Per `m1-pilot-kickoff.md` WEB-03 / WEB-04. Damus-shape framing: tip
 * goes to the host's profile (the stream owner), not "this stream" —
 * keeps the App Store pattern intact when ported to native.
 *
 * Intentional minimal version for M1 pilot:
 * - Raw BOLT11 with copy button (QR generation deferred to follow-up PR)
 * - Settlement is proved by the wallet's preimage (WebLN, or pasted by hand);
 *   richer animation is M1.5
 */
export function TipModal({ streamId, allowLightning = true, onClose }: TipModalProps) {
  const [amountCents, setAmountCents] = useState<number>(500);
  const [provider, setProvider] = useState<PaymentProvider>(
    allowLightning ? 'lightning' : 'stripe',
  );
  const [message, setMessage] = useState<string>('');
  const [flow, setFlow] = useState<FlowState>({ kind: 'pick' });
  const [rate, setRate] = useState<RateState>({ kind: 'loading' });
  const [pairing, setPairingState] = useState<NwcPairing | null>(() => getPairing());
  const [showPairing, setShowPairing] = useState(false);
  const [pairingUri, setPairingUri] = useState('');
  const [pairingError, setPairingError] = useState('');

  useEffect(() => {
    if (!allowLightning) return;
    let open = true;
    viewerApi
      .getLightningRate()
      .then<RateState, RateState>(
        (r) => (r ? { kind: 'known', satsPerUsd: r.sats_per_usd } : { kind: 'old-server' }),
        rateProblem,
      )
      .then((known) => {
        if (open) setRate(known);
      });
    return () => {
      open = false;
    };
  }, [allowLightning]);

  /** The sats shown for the chosen amount, and sent; undefined when none are shown. */
  const shownSats =
    provider === 'lightning' && rate.kind === 'known'
      ? satsFor(amountCents, rate.satsPerUsd)
      : undefined;
  const lightningBlocked =
    provider === 'lightning' && (rate.kind === 'loading' || rate.kind === 'unknown');

  async function handleSubmit() {
    setFlow({ kind: 'creating' });
    try {
      const resp: CreateDonationResponse = await viewerApi.createDonation({
        stream_id: streamId,
        amount_cents: amountCents,
        message: message.trim() === '' ? undefined : message.trim(),
        payment_provider: provider,
        ...(shownSats === undefined ? {} : { amount_sats: shownSats }),
      });

      if (provider === 'lightning' && resp.invoice) {
        // Before the invoice is shown or a wallet opens: it must ask for the sats the
        // person has seen, or, from an older server, for what such a server always asks.
        const expected = shownSats ?? satsFor(amountCents, OLD_SERVER_SATS_PER_USD);
        const asked = resp.is_mock
          ? (resp.invoice.amount_sats ?? expected)
          : invoiceSats(resp.invoice.bolt11);
        if (asked !== expected) {
          setFlow({ kind: 'error', message: WRONG_INVOICE });
          return;
        }
        setFlow({
          kind: 'lightning',
          invoice: resp.invoice,
          sats: asked,
          donationId: resp.donation_id,
          preimageDraft: '',
          submitting: false,
        });
        // Try WebLN first — Alby / Bitcoin Connect / any wallet that
        // implements webln.sendPayment will return the preimage on
        // settlement, and we POST it straight to /lightning-proof.
        // Without WebLN (`lightning:` URI handoff users: Phoenix, WoS)
        // the donor pastes the preimage into the manual field below.
        if (typeof window !== 'undefined' && window.webln) {
          void tryWebLNAutoConfirm(window.webln, resp.invoice.bolt11, resp.donation_id);
        }
      } else if (provider === 'stripe') {
        setFlow({ kind: 'stripe-redirect', checkoutUrl: resp.checkout_url });
        // Auto-open Stripe checkout in a new tab.
        window.open(resp.checkout_url, '_blank', 'noopener,noreferrer');
      } else {
        setFlow({
          kind: 'error',
          message: 'Provider returned an unexpected response shape',
        });
      }
    } catch (e) {
      const code = e instanceof ApiError ? e.code : undefined;
      if (e instanceof ApiError && code === 'MM_RATE_CHANGED' && e.satsPerUsd !== undefined) {
        // Never on to the new number without another click.
        setRate({ kind: 'known', satsPerUsd: e.satsPerUsd });
        setFlow({ kind: 'pick', notice: RATE_CHANGED });
        return;
      }
      if (code === 'MM_RATE_UNAVAILABLE') {
        setRate(rateProblem(e));
        setFlow({ kind: 'pick' });
        return;
      }
      const msg = e instanceof ApiError ? e.message : (e as Error).message;
      setFlow({ kind: 'error', message: msg });
    }
  }

  /// Run a WebLN auto-confirm sequence:
  ///   1. webln.enable() — prompts user to grant access (one-time per origin)
  ///   2. webln.sendPayment(bolt11) — wallet pops up; on settlement returns
  ///      { preimage }
  ///   3. POST the preimage to /donations/{id}/lightning-proof
  ///   4. Server verifies SHA256(preimage) == payment_hash → status flips
  ///      to Succeeded → flow goes to 'sent'.
  /// Falls back silently to the manual-paste UI on any failure.
  async function tryWebLNAutoConfirm(
    webln: WebLN,
    bolt11: string,
    donationId: string,
  ) {
    try {
      await webln.enable();
      const result = await webln.sendPayment(bolt11);
      if (!result?.preimage) return;
      await viewerApi.submitLightningProof(donationId, result.preimage);
      setFlow({ kind: 'sent' });
    } catch {
      // User declined, wallet error, network — keep the manual-paste UI
      // visible so they can finish out-of-band.
    }
  }

  /// Manually-pasted preimage path. Phoenix / WoS / Alby etc all show the
  /// preimage in the payment receipt screen; user copies + pastes.
  async function submitProof(donationId: string, preimage: string) {
    setFlow((prev) =>
      prev.kind === 'lightning' ? { ...prev, submitting: true, submitError: undefined } : prev,
    );
    try {
      await viewerApi.submitLightningProof(donationId, preimage.trim());
      setFlow({ kind: 'sent' });
    } catch (e) {
      const msg = e instanceof ApiError ? e.message : (e as Error).message;
      setFlow((prev) =>
        prev.kind === 'lightning' ? { ...prev, submitting: false, submitError: msg } : prev,
      );
    }
  }

  function copyBolt11(bolt11: string) {
    void navigator.clipboard.writeText(bolt11).catch(() => {
      /* clipboard may be blocked in some browsers — no-op fallback */
    });
  }

  function handlePair() {
    setPairingError('');
    try {
      const parsed = parsePairingUri(pairingUri);
      setPairing(parsed);
      setPairingState(parsed);
      setShowPairing(false);
      setPairingUri('');
    } catch (e) {
      setPairingError(e instanceof Error ? e.message : 'Invalid pairing URI');
    }
  }

  function handleUnpair() {
    clearPairing();
    setPairingState(null);
  }

  return (
    <div className="mm-tip-modal-backdrop" role="dialog" aria-modal="true">
      <div className="mm-tip-modal">
        <button
          type="button"
          className="mm-tip-modal-close"
          onClick={onClose}
          aria-label="Close tip dialog"
        >
          ×
        </button>

        {pairing && (
          <div className="mm-tip-wallet-pill" title={`Paired with ${pairing.walletHint}`}>
            <span aria-hidden="true">⚡</span>
            <span>{pairing.walletHint} connected</span>
            <button
              type="button"
              className="mm-tip-wallet-disconnect"
              onClick={handleUnpair}
              aria-label="Disconnect paired wallet"
            >
              Disconnect
            </button>
          </div>
        )}

        {showPairing && (
          <div className="mm-tip-pairing-card">
            <h3>Pair a Lightning wallet</h3>
            <p className="mm-tip-pairing-help">
              Open Phoenix / Wallet of Satoshi / Alby → Settings → Nostr Wallet
              Connect, copy the connection string, and paste it below. Paired
              data lives in your browser only.
            </p>
            <textarea
              className="mm-tip-pairing-input"
              rows={3}
              placeholder="nostr+walletconnect://..."
              value={pairingUri}
              onChange={(e) => setPairingUri(e.target.value)}
            />
            {pairingError && (
              <p className="mm-tip-pairing-error">{pairingError}</p>
            )}
            <div className="mm-tip-pairing-actions">
              <button type="button" onClick={handlePair}>
                Pair
              </button>
              <button
                type="button"
                onClick={() => {
                  setShowPairing(false);
                  setPairingError('');
                }}
              >
                Cancel
              </button>
            </div>
          </div>
        )}

        {flow.kind === 'pick' && (
          <>
            <h2>Send a tip</h2>
            <fieldset className="mm-tip-amount-grid">
              <legend>Amount</legend>
              {PRESET_AMOUNTS_CENTS.map((cents) => (
                <label key={cents}>
                  <input
                    type="radio"
                    name="mm-tip-amount"
                    checked={amountCents === cents}
                    onChange={() => setAmountCents(cents)}
                  />
                  {dollars(cents)}
                </label>
              ))}
            </fieldset>

            <fieldset>
              <legend>Pay with</legend>
              {allowLightning && (
                <label>
                  <input
                    type="radio"
                    name="mm-tip-provider"
                    checked={provider === 'lightning'}
                    onChange={() => setProvider('lightning')}
                  />
                  Lightning ⚡
                </label>
              )}
              <label>
                <input
                  type="radio"
                  name="mm-tip-provider"
                  checked={provider === 'stripe'}
                  onChange={() => setProvider('stripe')}
                />
                Card (Stripe)
              </label>
            </fieldset>

            <label className="mm-tip-message-row">
              <span>Message (optional)</span>
              <input
                type="text"
                value={message}
                maxLength={150}
                onChange={(e) => setMessage(e.target.value)}
                placeholder="Hi from a fan!"
              />
            </label>

            {flow.notice && (
              <p className="mm-tip-notice" role="alert">
                {flow.notice}
              </p>
            )}
            {shownSats !== undefined && (
              <p className="mm-tip-sats">{`${dollars(amountCents)} = ${inSats(shownSats)}`}</p>
            )}
            {provider === 'lightning' && rate.kind === 'unknown' && (
              <p className="mm-tip-notice" role="alert">
                {rate.message}
              </p>
            )}

            <button
              type="button"
              className="mm-tip-submit"
              onClick={handleSubmit}
              disabled={lightningBlocked}
            >
              Continue
            </button>
          </>
        )}

        {flow.kind === 'creating' && <p>Creating donation…</p>}

        {flow.kind === 'lightning' && (
          <>
            <h2>Pay with Lightning</h2>
            <p>{`This invoice asks for ${inSats(flow.sats)} (${dollars(amountCents)}).`}</p>
            {pairing ? (
              <>
                <p>
                  Tap the button below to confirm the payment in{' '}
                  <strong>{pairing.walletHint}</strong>.
                </p>
                <button
                  type="button"
                  className="mm-tip-wallet-pay"
                  onClick={() => nwcPayInvoice(flow.invoice.bolt11)}
                >
                  ⚡ Pay with {pairing.walletHint}
                </button>
                <details className="mm-tip-bolt11-fallback">
                  <summary>Use a different wallet</summary>
                  <textarea
                    readOnly
                    className="mm-tip-bolt11"
                    value={flow.invoice.bolt11}
                    rows={4}
                    onFocus={(e) => e.currentTarget.select()}
                  />
                  <button
                    type="button"
                    onClick={() => copyBolt11(flow.invoice.bolt11)}
                  >
                    Copy invoice
                  </button>
                </details>
              </>
            ) : (
              <>
                <p>Scan this invoice with your Lightning wallet:</p>
                <textarea
                  readOnly
                  className="mm-tip-bolt11"
                  value={flow.invoice.bolt11}
                  rows={4}
                  onFocus={(e) => e.currentTarget.select()}
                />
                <div className="mm-tip-bolt11-actions">
                  <button
                    type="button"
                    onClick={() => copyBolt11(flow.invoice.bolt11)}
                  >
                    Copy invoice
                  </button>
                  <button
                    type="button"
                    className="mm-tip-pair-cta"
                    onClick={() => setShowPairing(true)}
                  >
                    Pair a wallet
                  </button>
                </div>
              </>
            )}
            <div className="mm-tip-proof-section">
              <details>
                <summary>Confirm payment manually (paste preimage)</summary>
                <p className="mm-tip-proof-hint">
                  After your wallet confirms the payment, copy the
                  <strong> payment preimage</strong> (Phoenix / WoS / Alby
                  show this in the "payment sent" details) and paste it
                  here. The server hashes it to prove the payment settled.
                </p>
                <input
                  type="text"
                  className="mm-tip-proof-input"
                  placeholder="64-character hex preimage"
                  value={flow.preimageDraft}
                  onChange={(e) =>
                    setFlow((prev) =>
                      prev.kind === 'lightning'
                        ? { ...prev, preimageDraft: e.target.value }
                        : prev,
                    )
                  }
                  disabled={flow.submitting}
                />
                {flow.submitError && (
                  <p className="mm-tip-proof-error">{flow.submitError}</p>
                )}
                <button
                  type="button"
                  className="mm-tip-submit"
                  disabled={
                    flow.submitting || flow.preimageDraft.trim().length < 2
                  }
                  onClick={() => submitProof(flow.donationId, flow.preimageDraft)}
                >
                  {flow.submitting ? 'Verifying…' : 'Confirm payment'}
                </button>
              </details>
            </div>
            <p className="mm-tip-status">
              Waiting for payment… (auto-confirms via WebLN if your wallet
              supports it; otherwise paste the preimage above)
            </p>
          </>
        )}

        {flow.kind === 'stripe-redirect' && (
          <>
            <h2>Complete on Stripe</h2>
            <p>
              We opened Stripe checkout in a new tab. If it didn't open,{' '}
              <a
                href={flow.checkoutUrl}
                target="_blank"
                rel="noopener noreferrer"
              >
                click here
              </a>
              .
            </p>
          </>
        )}

        {flow.kind === 'sent' && (
          <>
            <h2>⚡ Tip sent!</h2>
            <p>Thanks for supporting the host.</p>
            <button type="button" onClick={onClose}>
              Close
            </button>
          </>
        )}

        {flow.kind === 'error' && (
          <>
            <h2>Something went wrong</h2>
            <p>{flow.message}</p>
            <button type="button" onClick={() => setFlow({ kind: 'pick' })}>
              Try again
            </button>
          </>
        )}
      </div>
    </div>
  );
}
