/** Small pure helpers for the streamer accounts page and its dialogs. */
import type { AccountStanding } from '../../types';
import { money } from '../broadcast-servers/providers/model';

/** A plain amount in major units: digits, at most two decimals, optionally signed. */
const AMOUNT = /^(-?)(\d+)(?:\.(\d{1,2}))?$/;

/** Minor units of a matched amount, or null when it does not fit a safe integer. */
function toMinor(whole: string, fraction: string | undefined): number | null {
  const minor = Number(whole) * 100 + Number((fraction ?? '').padEnd(2, '0'));
  return Number.isSafeInteger(minor) ? minor : null;
}

/** Major units as typed (`"12.50"`) into minor units (`1250`); null for anything unreadable, and for zero. */
export function parseAmount(text: string): number | null {
  const m = AMOUNT.exec(text.trim());
  if (!m) return null;
  const minor = toMinor(m[2] ?? '', m[3]);
  if (minor === null || minor === 0) return null;
  return m[1] === '-' ? -minor : minor;
}

/**
 * The settings dialog's allowance field: empty = `null` (the server's setting), zero = `0` (no allowance),
 * a positive amount = minor units; anything else, negatives included, = `'invalid'`.
 */
export function parseAllowance(text: string): number | null | 'invalid' {
  const trimmed = text.trim();
  if (trimmed === '') return null;
  const m = AMOUNT.exec(trimmed);
  if (!m || m[1] === '-') return 'invalid';
  return toMinor(m[2] ?? '', m[3]) ?? 'invalid';
}

/** Minor units as money in the account's currency (`1250, "eur"` → `€12.50`). */
export function formatMinor(minor: number, currency: string): string {
  return money(minor / 100, currency.toUpperCase());
}

/** A Matrix user id as the server checks it: `@`, a `:`, no whitespace or control characters, at most 255 bytes. */
export function isMatrixUserId(text: string): boolean {
  return text.startsWith('@')
    && text.includes(':')
    && new TextEncoder().encode(text).length <= 255
    && !/[\s\u0000-\u001f\u007f-\u009f]/.test(text);
}

/** The label the table shows for each standing. */
export const STANDING_LABEL: Record<AccountStanding, string> = {
  served: 'OK',
  in_allowance: 'below zero',
  allowance_ended: 'relays stopped',
  unknown: 'unknown',
};

/** The statuses that carry the warning badge. */
export function standingWarns(standing: AccountStanding): boolean {
  return standing === 'in_allowance' || standing === 'allowance_ended';
}
