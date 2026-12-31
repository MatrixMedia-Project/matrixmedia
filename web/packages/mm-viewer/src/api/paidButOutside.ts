/**
 * A place in a broadcast is not held while somebody pays: unpaid invoices could fill it. So
 * whoever has paid can find every place taken, or the server in trouble, and waits here until
 * they get in. Only they ask again by themselves; a link lets in a limited number of viewers a
 * minute.
 */

export const JOIN_AGAIN_MS = 15_000;

const FULL =
  'You have paid. All places are taken at the moment; the video opens as soon as one is free.';
export const PAID_BUT_TROUBLE =
  'You have paid. The video does not start at the moment; we try again every few seconds.';

/** The link opens nothing any more: it ended, or its one viewing is over. */
export const PAID_BUT_GONE =
  'You have paid for this link, but it has ended or was only for one viewing. Ask the creator for a new one.';

/** The link is refused for good. */
export function whyGone(refusal: unknown): string | null {
  const { serverCode } = (refusal ?? {}) as { serverCode?: string };
  return serverCode === 'MM_NOT_FOUND' ? PAID_BUT_GONE : null;
}

/** What to say to somebody who has paid when this refusal will pass, else null. */
export function willPass(refusal: unknown): string | null {
  const { serverCode, status } = (refusal ?? {}) as { serverCode?: string; status?: number };
  if (serverCode === 'MM_ROOM_FULL') return FULL;
  // Without a status the server was not reached, or did not answer in time.
  return !status || status === 429 || status >= 500 ? PAID_BUT_TROUBLE : null;
}
