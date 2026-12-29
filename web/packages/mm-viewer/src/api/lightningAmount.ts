/** Counting sats for a Lightning tip. Whole numbers only: this is money. */

/**
 * What a server without `GET /lightning/rate` asks for a dollar, always. The viewer
 * neither shows it nor counts with it: it only recognises the invoice such a server may
 * send. Newer servers name the real rate.
 */
export const OLD_SERVER_SATS_PER_USD = 1500;

/** The sats that `cents` are worth, rounded to a whole number. */
export function satsFor(cents: number, satsPerUsd: number): number {
  return Math.round((cents * satsPerUsd) / 100);
}

/** What one unit of each BOLT 11 multiplier is, in thousandths of a millisatoshi. */
const UNIT: Record<string, bigint> = {
  '': 100_000_000_000_000n,
  m: 100_000_000_000n,
  u: 100_000_000n,
  n: 100_000n,
  p: 100n,
};
const ONE_SAT = 1_000_000n;

/**
 * The sats a BOLT 11 invoice asks for, read from the invoice itself, because that is what
 * a wallet pays. `null` when it names no amount or no whole number of sats.
 */
export function invoiceSats(bolt11: string): number | null {
  const text = bolt11.trim().toLowerCase().replace(/^lightning:/, '');
  // The last `1` ends the part people can read; the data after it has none.
  const readable = text.slice(0, Math.max(text.lastIndexOf('1'), 0));
  const found = /^ln(?:bcrt|bc|tbs|tb)([1-9]\d{0,17})([munp]?)$/.exec(readable);
  if (!found) return null;
  const amount = BigInt(found[1] ?? '') * (UNIT[found[2] ?? ''] ?? 0n);
  return amount > 0n && amount % ONE_SAT === 0n ? Number(amount / ONE_SAT) : null;
}
