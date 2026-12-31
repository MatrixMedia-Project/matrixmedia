/**
 * The last invoices this browser was given for a paid share link, kept until one is paid.
 *
 * On a phone the visitor leaves this page for the wallet app, and the browser may load it anew
 * when they come back. Without a memory they would be asked to pay a second time.
 */

import type { PaywallKind } from './paywallToken';

export interface PaywallClaim {
  claimId: string;
  bolt11: string;
  amountSats: number;
  /** Until when the invoice can be paid, in milliseconds of this computer's clock. */
  payableUntil: number;
  /** When the link ends, RFC 3339. */
  linkEndsAt: string;
  singleUse: boolean;
  /** The server can find out whether it is paid. */
  walletConfirms: boolean;
  isMock: boolean;
  /** Made here before paying: it opens the video as soon as the invoice is paid. */
  secret: string;
  /**
   * What the visitor sees of it:
   * `notice`: what to know before the wallet of the browser pays, maybe without asking;
   * `browser`: the wallet of the browser is asked to pay it;
   * `warning`: they have to read something first;
   * `open`: the invoice;
   * `hidden`: nothing, they did not want to pay. It is still looked after.
   */
  shown: 'notice' | 'browser' | 'warning' | 'open' | 'hidden';
  /** The wallet of the browser was asked and has not said no, so it may have paid. */
  maybePaid?: boolean;
  /** The proof of a payment that the server does not have yet. */
  preimage?: string;
}

/** An older invoice can still be paid; more than a few nobody has open. */
const KEPT = 5;

function storageKey(kind: PaywallKind, targetId: string, grantId: string): string {
  return `mm-paywall-claims:${kind}:${targetId}:${grantId}`;
}

/** 256 bits, as 64 hex digits. */
export function newPaywallSecret(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

function isClaim(value: unknown): value is PaywallClaim {
  const c = value as PaywallClaim | null;
  return (
    typeof c === 'object' &&
    c !== null &&
    typeof c.claimId === 'string' &&
    typeof c.bolt11 === 'string' &&
    typeof c.payableUntil === 'number' &&
    typeof c.secret === 'string' &&
    typeof c.shown === 'string'
  );
}

/** Oldest first; the last one is on the page. */
export function getPaywallClaims(kind: PaywallKind, targetId: string, grantId: string): PaywallClaim[] {
  try {
    const stored: unknown = JSON.parse(window.localStorage.getItem(storageKey(kind, targetId, grantId)) ?? '[]');
    return Array.isArray(stored) && stored.every(isClaim) ? stored : [];
  } catch {
    return [];
  }
}

/**
 * Store what this page knows. Another tab may have an invoice for the same link, so nothing it
 * stored is dropped; returns all of them.
 */
export function keepPaywallClaims(
  kind: PaywallKind,
  targetId: string,
  grantId: string,
  known: PaywallClaim[],
): PaywallClaim[] {
  const ids = new Set(known.map((c) => c.claimId));
  const others = getPaywallClaims(kind, targetId, grantId).filter((c) => !ids.has(c.claimId));
  const all = [...others, ...known].slice(-KEPT);
  try {
    window.localStorage.setItem(storageKey(kind, targetId, grantId), JSON.stringify(all));
  } catch {
    /* Private mode or no room: the page itself still knows them. */
  }
  return all;
}

export function clearPaywallClaims(kind: PaywallKind, targetId: string, grantId: string): void {
  try {
    window.localStorage.removeItem(storageKey(kind, targetId, grantId));
  } catch {
    /* ignore */
  }
}
