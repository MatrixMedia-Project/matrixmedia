// Framework-agnostic TypeScript REST client for MatrixMedia's mm-core client API.
//
// All endpoints live under /_mm/client/v1. Authorization is a Bearer token
// obtained from the injected `getToken` callback. Wire JSON is snake_case;
// methods return camelCase models (mapped in types.ts).

import {
  MMError,
  toErrorCode,
  mapAuthResult,
  mapStreamSummary,
  mapCreateStreamResponse,
  mapJoinStreamResponse,
  mapRecordingItem,
  mapTier,
  mapDonationResult,
  mapAdDecision,
  mapActiveStream,
  mapTurnCredentials,
  mapParticipant,
  mapStartRecordingResult,
  mapStopRecordingResult,
  mapRotateKeyResult,
  type MatrixOpenIdToken,
  type AuthResult,
  type StreamInfoChanges,
  type StreamSummary,
  type CreateStreamResponse,
  type CreateStreamOptions,
  type JoinStreamResponse,
  type RecordingItem,
  type Tier,
  type DonateOptions,
  type DonationResult,
  type AdDecision,
  type AdCompletePayload,
  type ActiveStream,
  type TurnCredentials,
  type Participant,
  type StartRecordingResult,
  type StopRecordingResult,
  type RotateKeyResult,
} from "./types";
import { formatClientHeader, isSameOrigin, X_MM_CLIENT, type ClientIdentity } from "./clientHeader";

/** The API path prefix every request is mounted under. */
const API_PREFIX = "/_mm/client/v1";

/** Upper bound on any single inter-retry wait, including a server retry hint. */
const MAX_RETRY_DELAY_MS = 30_000;

/** Configuration for an MMClient instance. */
export interface MMClientOptions {
  /** Base origin of the mm-core server, e.g. "https://matrix.example.com". */
  baseUrl: string;
  /** Returns the current MM session token (may be async). */
  getToken: () => Promise<string> | string;
  /** Custom fetch implementation; defaults to the global `fetch`. */
  fetch?: typeof fetch;
  /**
   * Per-request timeout in milliseconds. A request that produces no response
   * within this window is aborted and rejected with `MMError` code `"timeout"`.
   * `0` (or negative) disables the timeout. Default: 15000.
   */
  timeoutMs?: number;
  /**
   * Maximum number of automatic retries (in addition to the first attempt).
   * Retries apply only to safe cases: a `429` (any method, honoring the
   * server's `retryAfterMs`) and transient failures (network error, timeout,
   * `502/503/504`) on idempotent `GET` requests. Non-idempotent methods are
   * never retried on transport/5xx errors, so a POST can't double-submit.
   * `0` disables retries. Default: 2.
   */
  maxRetries?: number;
  /**
   * Base delay in milliseconds for exponential backoff between retries
   * (`retryBaseMs * 2^attempt`, plus jitter, capped at 5s). A `429` with a
   * server `retryAfterMs` overrides this. Default: 250.
   */
  retryBaseMs?: number;
  /**
   * How this app identifies itself to mm-core in the `X-MM-Client` header
   * (`<id>/<version> (<platform>; build <build>)`), which the server counts
   * to tell updated apps from old ones. Defaults to
   * `matrixmedia-web/<SDK_VERSION> (web; build 0)`; `false` sends none.
   */
  client?: ClientIdentity | false;
  /**
   * Send `X-MM-Client` to a server on another origin too. Off by default: an
   * mm-core older than ADR-0011 does not list the header in its CORS
   * allow-list, and a browser would block every request. Same-origin
   * requests, and every request outside a browser, always carry it.
   */
  sendClientHeaderCrossOrigin?: boolean;
}

/** The `X-MM-Client` value for `opts.client`, or `undefined` for none. */
export function clientHeader(client: MMClientOptions["client"]): string | undefined {
  return client === false ? undefined : formatClientHeader(client ?? {});
}

type HttpMethod = "GET" | "POST" | "DELETE" | "PUT" | "PATCH";

/** Per-call options for the internal request helper. */
interface RequestOptions {
  /** `false`: a `429` rejects at once instead of being retried. Default `true`. */
  retryRateLimited?: boolean;
  /** Let the request finish after the page has closed. Default `false`. */
  keepalive?: boolean;
}

export class MMClient {
  private readonly baseUrl: string;
  private readonly getToken: () => Promise<string> | string;
  private readonly fetchImpl: typeof fetch;
  private readonly timeoutMs: number;
  private readonly maxRetries: number;
  private readonly retryBaseMs: number;
  private readonly clientHeader: string | undefined;
  private readonly clientHeaderCrossOrigin: boolean;

  constructor(opts: MMClientOptions) {
    // Strip trailing slashes so we don't produce "//_mm/...".
    this.baseUrl = opts.baseUrl.replace(/\/+$/, "");
    this.getToken = opts.getToken;
    // The native fetch must run with the global object as receiver:
    // calling a stored copy as `this.fetchImpl(...)` throws
    // ("'fetch' called on an object that does not implement interface
    // Window" / Illegal invocation) before any request leaves the page.
    // An injected fetch is used as provided (tests, custom agents).
    this.fetchImpl = opts.fetch ?? globalThis.fetch.bind(globalThis);
    this.timeoutMs = opts.timeoutMs ?? 15000;
    this.maxRetries = Math.max(0, opts.maxRetries ?? 2);
    this.retryBaseMs = Math.max(0, opts.retryBaseMs ?? 250);
    this.clientHeader = clientHeader(opts.client);
    this.clientHeaderCrossOrigin = opts.sendClientHeaderCrossOrigin ?? false;
  }

  // -------------------------------------------------------------------------
  // Auth
  // -------------------------------------------------------------------------

  /** Exchange a Matrix OpenID token for an MM session JWT. No prior token needed. */
  async exchangeOpenIdToken(token: MatrixOpenIdToken): Promise<AuthResult> {
    const body = await this.req<unknown>("POST", "/auth/token", {
      openid_token: token,
    });
    return mapAuthResult(body as Parameters<typeof mapAuthResult>[0]);
  }

  // -------------------------------------------------------------------------
  // Streams
  // -------------------------------------------------------------------------

  /** Create a new stream in a room. Returns the host's SFU credentials. */
  async createStream(
    roomId: string,
    opts: CreateStreamOptions = {},
  ): Promise<CreateStreamResponse> {
    const body = await this.req<unknown>("POST", "/streams", {
      room_id: roomId,
      media_type: opts.mediaType ?? "audio",
      title: opts.title,
      e2ee: opts.e2ee ?? false,
    });
    return mapCreateStreamResponse(
      body as Parameters<typeof mapCreateStreamResponse>[0],
    );
  }

  /** Fetch a single stream by id. */
  async getStream(streamId: string): Promise<StreamSummary> {
    const body = await this.req<unknown>(
      "GET",
      `/streams/${encodeURIComponent(streamId)}`,
    );
    return mapStreamSummary(body as Parameters<typeof mapStreamSummary>[0]);
  }

  /**
   * Edit a stream's title, category, tags and language. Only the keys given
   * are sent: an absent key keeps the current value, `null` clears
   * `category_id` / `language`, `[]` clears `tags`.
   *
   * A `429` (`MM_RATE_LIMITED`: too many edits to this stream) is not
   * retried: it rejects at once, with the server's `retryAfterMs`, so the
   * caller can tell the user.
   */
  async updateStreamInfo(
    streamId: string,
    changes: StreamInfoChanges,
  ): Promise<StreamSummary> {
    const body = await this.req<unknown>(
      "PATCH",
      `/streams/${encodeURIComponent(streamId)}`,
      changes,
      { retryRateLimited: false },
    );
    return mapStreamSummary(body as Parameters<typeof mapStreamSummary>[0]);
  }

  /** Join an active stream as a viewer (subscribe-only). */
  async joinStream(streamId: string): Promise<JoinStreamResponse> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/join`,
      {},
    );
    return mapJoinStreamResponse(
      body as Parameters<typeof mapJoinStreamResponse>[0],
    );
  }

  /**
   * Join an active stream as an anonymous share-link holder
   * (subscribe-only). No session token is required server-side: the grant
   * id from the share link is the credential. For a Lightning-priced
   * stream, pass the `accessToken` a settled paywall claim minted.
   */
  async publicJoinStream(
    streamId: string,
    grantId: string,
    accessToken?: string,
  ): Promise<JoinStreamResponse> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/public-join`,
      {
        grant_id: grantId,
        ...(accessToken ? { access_token: accessToken } : {}),
      },
    );
    return mapJoinStreamResponse(
      body as Parameters<typeof mapJoinStreamResponse>[0],
    );
  }

  /**
   * Give back the seat of a {@link publicJoinStream}, so that somebody else can
   * have it at once. Pass the `switchViewerToken` that join returned; it proves
   * whose seat it is and may have expired. Without it the server frees the seat
   * about five minutes after the viewer is gone. Servers up to 0.13 answer 404.
   *
   * On `pagehide` pass `closing: true`: the browser then takes the request over
   * within the call (`navigator.sendBeacon`), and nobody learns the answer. An
   * ordinary request, `keepalive` or not, is sometimes lost there. A server on
   * another origin gets the ordinary request in both cases.
   */
  async publicLeaveStream(
    streamId: string,
    viewerToken: string,
    opts: { closing?: boolean } = {},
  ): Promise<void> {
    const path = `/streams/${encodeURIComponent(streamId)}/public-leave`;
    const body = { viewer_token: viewerToken };
    // No `await` before this: a page that is going does not get to the rest.
    if (opts.closing && this.beacon(path, body)) return;
    await this.req<void>("POST", path, body, { keepalive: true });
  }

  /**
   * Fetch a single stream as an anonymous share-link holder. Info only:
   * unlike {@link publicJoinStream}, an ended stream is still returned
   * (so the viewer can show its ended state), and the call takes no seat.
   */
  async publicViewStream(
    streamId: string,
    grantId: string,
  ): Promise<StreamSummary> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/public-view`,
      { grant_id: grantId },
    );
    return mapStreamSummary(body as Parameters<typeof mapStreamSummary>[0]);
  }

  /** Leave a stream. */
  async leaveStream(streamId: string): Promise<void> {
    await this.req<void>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/leave`,
      {},
    );
  }

  /** End a stream (host only). */
  async endStream(streamId: string): Promise<void> {
    await this.req<void>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/end`,
      {},
    );
  }

  /**
   * Resume a previously-disconnected stream as the host. Returns a
   * CreateStream-shaped session with fresh SFU credentials.
   */
  async resumeStream(streamId: string): Promise<CreateStreamResponse> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/resume`,
      {},
    );
    return mapCreateStreamResponse(
      body as Parameters<typeof mapCreateStreamResponse>[0],
    );
  }

  /** List all streams (one row per broadcast/host) for a room. */
  async listRoomStreams(roomId: string): Promise<StreamSummary[]> {
    const body = await this.req<unknown>(
      "GET",
      `/rooms/${encodeURIComponent(roomId)}/streams`,
    );
    return extractArray(body, "streams").map((row) =>
      mapStreamSummary(row as Parameters<typeof mapStreamSummary>[0]),
    );
  }

  /**
   * List currently-active streams visible to the caller.
   *
   * The server wraps these in `{ active_streams: [...] }` and each row is a
   * narrower `ActiveStreamEntry`, not a full `StreamResponse` — hence
   * {@link ActiveStream} rather than {@link StreamSummary}.
   */
  async listActiveMine(): Promise<ActiveStream[]> {
    const body = await this.req<unknown>("GET", "/streams/active-mine");
    return extractArray(body, "active_streams").map((row) =>
      mapActiveStream(row as Parameters<typeof mapActiveStream>[0]),
    );
  }

  /** List the current participants of a stream. */
  async listParticipants(streamId: string): Promise<Participant[]> {
    const body = await this.req<unknown>(
      "GET",
      `/streams/${encodeURIComponent(streamId)}/participants`,
    );
    return extractArray(body, "participants").map((row) =>
      mapParticipant(row as Parameters<typeof mapParticipant>[0]),
    );
  }

  /**
   * Rotate a stream's E2EE key (host only). Returns the new key material so the
   * caller can immediately re-key; the server also publishes the updated
   * stream E2EE key state event (`dev.matrixmedia.stream.e2ee_key`, and the
   * legacy `com.matrixmedia.stream.e2ee_key` while its legacy contract is active).
   */
  async rotateStreamKey(streamId: string): Promise<RotateKeyResult> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/rotate-key`,
      {},
    );
    return mapRotateKeyResult(body as Parameters<typeof mapRotateKeyResult>[0]);
  }

  // -------------------------------------------------------------------------
  // Server-side recording control (host only)
  // -------------------------------------------------------------------------

  /** Start server-side recording of an active stream. */
  async startRecording(streamId: string): Promise<StartRecordingResult> {
    const body = await this.req<unknown>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/record`,
      {},
    );
    return mapStartRecordingResult(
      body as Parameters<typeof mapStartRecordingResult>[0],
    );
  }

  /** Stop the active server-side recording for a stream. */
  async stopRecording(streamId: string): Promise<StopRecordingResult> {
    const body = await this.req<unknown>(
      "DELETE",
      `/streams/${encodeURIComponent(streamId)}/record`,
    );
    return mapStopRecordingResult(
      body as Parameters<typeof mapStopRecordingResult>[0],
    );
  }

  // -------------------------------------------------------------------------
  // TURN
  // -------------------------------------------------------------------------

  /**
   * Mint short-lived TURN credentials for the caller, for this deployment's
   * own TURN servers.
   *
   * Fetch this just before creating an `RTCPeerConnection` (or hand it to
   * `StreamViewer` as `turnCredentials`). The endpoint needs a signed-in user
   * and is opt-in server-side: it answers 404 when the server has no TURN
   * configured. Treat any failure as "connect with STUN only" — never fall
   * back to a TURN host of your own. `streamId` ties the credential to that
   * stream, so a server that issues per-call credentials can revoke it when
   * the stream ends.
   */
  async getTurnCredentials(streamId?: string): Promise<TurnCredentials> {
    const path = streamId
      ? `/turn-credentials?stream_id=${encodeURIComponent(streamId)}`
      : "/turn-credentials";
    const body = await this.req<unknown>("GET", path);
    return mapTurnCredentials(
      body as Parameters<typeof mapTurnCredentials>[0],
    );
  }

  // -------------------------------------------------------------------------
  // Recordings (VoD)
  // -------------------------------------------------------------------------

  /** List recordings for a room, most recent first. */
  async listRoomRecordings(roomId: string): Promise<RecordingItem[]> {
    const body = await this.req<unknown>(
      "GET",
      `/rooms/${encodeURIComponent(roomId)}/recordings`,
    );
    return extractArray(body, "recordings").map((row) =>
      mapRecordingItem(row as Parameters<typeof mapRecordingItem>[0]),
    );
  }

  // -------------------------------------------------------------------------
  // Tiers
  // -------------------------------------------------------------------------

  /** List a creator's subscription tiers (public listing). */
  async listCreatorTiers(creatorUserId: string): Promise<Tier[]> {
    const body = await this.req<unknown>(
      "GET",
      `/creators/${encodeURIComponent(creatorUserId)}/tiers`,
    );
    return extractArray(body, "tiers").map((row) =>
      mapTier(row as Parameters<typeof mapTier>[0]),
    );
  }

  // -------------------------------------------------------------------------
  // Monetization
  // -------------------------------------------------------------------------

  /** Create a donation against a stream. Returns checkout/payment details. */
  async donate(streamId: string, opts: DonateOptions): Promise<DonationResult> {
    const body = await this.req<unknown>("POST", "/donations", {
      stream_id: streamId,
      amount_cents: opts.amountCents,
      message: opts.message ?? null,
    });
    return mapDonationResult(body as Parameters<typeof mapDonationResult>[0]);
  }

  /** Get an ad decision for a stream slot (pre-roll, mid-roll, etc.). */
  async adDecision(streamId: string, slot = "pre_roll"): Promise<AdDecision> {
    const body = await this.req<unknown>(
      "GET",
      `/streams/${encodeURIComponent(streamId)}/ad-decision?slot=${encodeURIComponent(slot)}`,
    );
    return mapAdDecision(body as Parameters<typeof mapAdDecision>[0]);
  }

  /** Submit ad completion proof (HMAC challenge-response). */
  async submitAdComplete(
    streamId: string,
    payload: AdCompletePayload,
  ): Promise<void> {
    await this.req<void>(
      "POST",
      `/streams/${encodeURIComponent(streamId)}/ad-complete`,
      {
        impression_token: payload.impressionToken,
        challenge_response: payload.challengeResponse,
        timestamp: payload.timestamp,
      },
    );
  }

  // -------------------------------------------------------------------------
  // Internal
  // -------------------------------------------------------------------------

  private async req<T>(
    method: HttpMethod,
    path: string,
    body?: unknown,
    opts: RequestOptions = {},
  ): Promise<T> {
    const url = `${this.baseUrl}${API_PREFIX}${path}`;
    const bodyJson = body !== undefined ? JSON.stringify(body) : undefined;
    const maxAttempts = this.maxRetries + 1;
    let lastError: MMError | undefined;

    for (let attempt = 0; attempt < maxAttempts; attempt++) {
      const isLastAttempt = attempt === maxAttempts - 1;
      // Re-read the token each attempt: it may have been refreshed between
      // a 401-adjacent failure and the retry.
      const token = await this.getToken();
      const headers: Record<string, string> = { Accept: "application/json" };
      if (token) headers.Authorization = `Bearer ${token}`;
      if (this.clientHeader && (this.clientHeaderCrossOrigin || isSameOrigin(url))) {
        headers[X_MM_CLIENT] = this.clientHeader;
      }
      const init: RequestInit = { method, headers };
      if (opts.keepalive) init.keepalive = true;
      if (bodyJson !== undefined) {
        headers["Content-Type"] = "application/json";
        init.body = bodyJson;
      }

      // Per-attempt timeout via an AbortController.
      let timedOut = false;
      const controller = new AbortController();
      const timer =
        this.timeoutMs > 0
          ? setTimeout(() => {
              timedOut = true;
              controller.abort();
            }, this.timeoutMs)
          : undefined;
      init.signal = controller.signal;

      let res: Response;
      try {
        res = await this.fetchImpl(url, init);
      } catch (cause) {
        // Transport failure (network down, DNS, or our timeout abort).
        const err = timedOut
          ? new MMError(
              "timeout",
              0,
              `Request timed out after ${this.timeoutMs}ms`,
              null,
              {},
            )
          : new MMError(
              "network",
              0,
              cause instanceof Error ? cause.message : "Network request failed",
              null,
              {},
            );
        lastError = err;
        if (!isLastAttempt && isRetryable(method, err.status, true)) {
          await sleep(this.backoff(attempt));
          continue;
        }
        throw err;
      } finally {
        if (timer !== undefined) clearTimeout(timer);
      }

      if (!res.ok) {
        const err = await toMMError(res);
        lastError = err;
        const retryable =
          res.status === 429 && opts.retryRateLimited === false
            ? false
            : isRetryable(method, res.status, false);
        if (!isLastAttempt && retryable) {
          // A 429 with a server hint takes precedence over local backoff, but
          // is capped so a large (or hostile) retry_after_ms can't strand the
          // caller far longer than the local backoff ceiling would.
          const hinted = err.retryAfterMs ?? this.backoff(attempt);
          await sleep(Math.min(hinted, MAX_RETRY_DELAY_MS));
          continue;
        }
        throw err;
      }

      // 204 No Content (or any empty body) -> undefined.
      if (res.status === 204) {
        return undefined as T;
      }
      const text = await res.text();
      if (!text) return undefined as T;
      return JSON.parse(text) as T;
    }

    // Unreachable: the loop either returns or throws on the last attempt.
    throw (
      lastError ?? new MMError("unknown", 0, "Request failed", null, {})
    );
  }

  /** Hand a POST to the browser to send after the page; `false`: it did not take it. */
  private beacon(path: string, body: unknown): boolean {
    const url = `${this.baseUrl}${API_PREFIX}${path}`;
    const nav = (globalThis as { navigator?: Partial<Navigator> }).navigator;
    if (typeof nav?.sendBeacon !== "function" || !isSameOrigin(url)) return false;
    return nav.sendBeacon(url, new Blob([JSON.stringify(body)], { type: "application/json" }));
  }

  /** Exponential backoff with full jitter, capped at 5s. */
  private backoff(attempt: number): number {
    const base = Math.min(this.retryBaseMs * 2 ** attempt, 5000);
    return base + Math.floor(Math.random() * this.retryBaseMs);
  }
}

/** Pause for `ms` milliseconds (no-op for ms <= 0). */
function sleep(ms: number): Promise<void> {
  if (ms <= 0) return Promise.resolve();
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Decide whether a failed attempt should be retried.
 *
 * - `429` is retryable on any method: a conformant rate limiter rejects the
 *   request before the handler runs, so resending a POST is normally safe.
 *   (A limiter that counts *after* acting could in theory still duplicate; the
 *   common case does not.) Honors the server's retry hint.
 * - Transient transport failures (network error, timeout) and gateway/
 *   unavailable statuses (`502/503/504`) are retryable only for idempotent
 *   `GET` — a non-idempotent method could have reached the handler, so
 *   resending risks a duplicate side effect (e.g. a double donation). These
 *   are never retried on a POST.
 * - Everything else (including plain `500`, which is usually deterministic)
 *   is not retried.
 */
function isRetryable(
  method: HttpMethod,
  status: number,
  isTransport: boolean,
): boolean {
  if (status === 429) return true;
  if (method !== "GET") return false;
  if (isTransport) return true;
  return status === 502 || status === 503 || status === 504;
}

/** Accept either `{ <key>: [...] }` or a bare array. */
function extractArray(body: unknown, key: string): unknown[] {
  if (Array.isArray(body)) return body;
  if (body && typeof body === "object") {
    const val = (body as Record<string, unknown>)[key];
    if (Array.isArray(val)) return val;
  }
  return [];
}

/** Build an MMError from a non-2xx response, mapping the body `error` to a code. */
async function toMMError(res: Response): Promise<MMError> {
  let data: Record<string, unknown> = {};
  try {
    const parsed = (await res.json()) as unknown;
    if (parsed && typeof parsed === "object") {
      data = parsed as Record<string, unknown>;
    }
  } catch {
    /* non-JSON body; fall through with empty data */
  }

  const code = toErrorCode(data.error, res.status);
  const message =
    typeof data.message === "string" && data.message
      ? data.message
      : typeof data.error === "string" && data.error
        ? data.error
        : res.statusText || `HTTP ${res.status}`;
  const retryAfterMs =
    typeof data.retry_after_ms === "number" ? data.retry_after_ms : null;

  const serverCode = typeof data.error === "string" ? data.error : null;
  return new MMError(code, res.status, message, retryAfterMs, data, serverCode);
}
