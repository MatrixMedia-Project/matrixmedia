/**
 * Reconnect policy for mm-switch viewers: when to try again, and when an
 * answer means "no". {@link StreamViewer} runs it.
 */

/**
 * After a lost connection: the wait before each try. The list's length
 * bounds the tries. Together they are two minutes, enough for a restart of the
 * media server.
 */
export const RECONNECT_DELAYS_MS: ReadonlyArray<number> = Object.freeze([
  500, 1_000, 2_000, 4_000, 8_000, 15_000, 30_000, 30_000, 30_000,
]);

/**
 * The random part of the first wait after a loss, at most. A restart of
 * mm-switch loses all its viewers at once; this spreads their return.
 */
export const FIRST_TRY_SPREAD_MS = 2_500;

/** A full stream is asked again this often, */
export const FULL_RETRY_MS = 30_000;
/** and for this long after the connection was lost. */
export const FULL_LIMIT_MS = 120_000;

/** The longest wait a server's "try again later" is followed for. */
export const MAX_SERVER_WAIT_MS = 30_000;

/**
 * `ms` plus a random part, so that many viewers do not all come back at once:
 * up to 30 %, or up to `spread` when that is more.
 */
export function withJitter(ms: number, spread = 500): number {
  return ms + Math.floor(Math.random() * Math.max(spread, ms * 0.3));
}

/** Why a viewer stopped reconnecting. */
export type ReconnectStop =
  /** This viewer may not watch (any more), or the link is used up. */
  | "refused"
  /** The stream has to be paid for first. */
  | "payment"
  /** Every seat was taken, for as long as the viewer kept asking. */
  | "full"
  /** Every try failed without a refusal. */
  | "gave-up";

/** The viewer offer was answered with an HTTP error. */
export class SwitchOfferError extends Error {
  constructor(
    readonly status: number,
    /** The API's error code (`MM_…`), or null when the answer had none. */
    readonly serverCode: string | null,
  ) {
    super(`mm-switch offer failed: HTTP ${status}`);
    this.name = "SwitchOfferError";
  }
}

/** `error` payload when a viewer stops reconnecting. */
export class StreamReconnectError extends Error {
  /** HTTP status of the last failed request; 0 when there was none. */
  readonly status: number;
  /** The API's error code of the last failed request, if it had one. */
  readonly serverCode: string | null;

  constructor(
    readonly reason: ReconnectStop,
    message: string,
    lastError: unknown,
  ) {
    super(message);
    this.name = "StreamReconnectError";
    this.status = httpStatusOf(lastError);
    this.serverCode = serverCodeOf(lastError);
  }
}

/** HTTP status carried by an SDK error; 0 for anything else. */
export function httpStatusOf(err: unknown): number {
  const status = (err as { status?: unknown } | null)?.status;
  return typeof status === "number" ? status : 0;
}

function serverCodeOf(err: unknown): string | null {
  const code = (err as { serverCode?: unknown } | null)?.serverCode;
  return typeof code === "string" ? code : null;
}

/**
 * What a failed join or offer means: a refusal, which is never retried, no
 * free seat, the end of the stream, or null for a failure that may pass (no network, no
 * answer, a busy or restarting server).
 */
export function refusalOf(err: unknown): "ended" | Exclude<ReconnectStop, "gave-up"> | null {
  const status = httpStatusOf(err);
  const code = serverCodeOf(err);
  switch (status) {
    case 410:
      return "ended";
    case 409:
      return "full";
    case 402:
      return code === "MM_PAYMENT_REQUIRED" ? "payment" : "refused";
    case 404:
      // A proxy whose backend is away also answers 404, without an API code.
      return code ? "refused" : null;
    case 400:
    case 401:
    case 403:
      return "refused";
    default:
      return null;
  }
}
