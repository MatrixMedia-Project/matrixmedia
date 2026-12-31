import { clientHeaders } from '@matrixmedia/client';
import { mapStreamInfo } from '../types';
import type {
  StreamInfo,
  RecordingInfo,
  CreateDonationRequest,
  CreateDonationResponse,
  LightningRate,
  PaywallInvoiceResponse,
  PaywallProofResponse,
  PaywallStatusResponse,
} from '../types';

const BASE = '/_mm/client/v1';

/**
 * Viewer-specific REST client for endpoints not (yet) covered by
 * `@matrixmedia/client`'s MMClient: public single-stream/recording info,
 * and the Lightning-aware donation flow (provider selection, BOLT11 invoice,
 * preimage proof).
 *
 * Stream join (`/streams/{id}/join`) now goes through MMClient.joinStream
 * (see src/api/mmClient.ts).
 */
export class ViewerApiClient {
  private token: string | null;

  constructor(token?: string) {
    this.token = token ?? null;
  }

  setToken(token: string | null): void {
    this.token = token;
  }

  private headers(): HeadersInit {
    const h: Record<string, string> = {
      'Content-Type': 'application/json',
      // Same origin (relative BASE): mm-core counts the viewer by version.
      ...clientHeaders(BASE, { platform: 'viewer' }),
    };
    if (this.token) {
      h['Authorization'] = `Bearer ${this.token}`;
    }
    return h;
  }

  /**
   * Get information about a stream.
   * Requires auth: the server only answers the stream's host or a member of
   * its room. Share-link holders use {@link getPublicStream} instead.
   */
  async getStream(streamId: string): Promise<StreamInfo> {
    const res = await fetch(`${BASE}/streams/${encodeURIComponent(streamId)}`, {
      headers: this.headers(),
    });
    if (res.status === 404) {
      throw new ApiError('Stream not found', 404);
    }
    if (!res.ok) {
      throw new ApiError(`Failed to fetch stream: ${res.statusText}`, res.status);
    }
    return mapStreamInfo((await res.json()) as Parameters<typeof mapStreamInfo>[0]);
  }

  /**
   * Get information about a stream as an anonymous share-link holder.
   * No auth required: the share grant id is the credential. An ended
   * stream is still returned (info only), so the page can show its
   * ended state.
   */
  async getPublicStream(streamId: string, grantId: string): Promise<StreamInfo> {
    const res = await fetch(
      `${BASE}/streams/${encodeURIComponent(streamId)}/public-view`,
      {
        method: 'POST',
        headers: this.headers(),
        body: JSON.stringify({ grant_id: grantId }),
      },
    );
    if (res.status === 404) {
      throw new ApiError('Stream not found', 404);
    }
    if (!res.ok) {
      throw new ApiError(`Failed to fetch stream: ${res.statusText}`, res.status);
    }
    return mapStreamInfo((await res.json()) as Parameters<typeof mapStreamInfo>[0]);
  }

  /**
   * Get information about a single recording (VoD).
   * This endpoint is public -- no auth required.
   */
  async getRecording(recordingId: string): Promise<RecordingInfo> {
    const res = await fetch(
      `${BASE}/recordings/${encodeURIComponent(recordingId)}`,
      { headers: this.headers() },
    );
    if (res.status === 404) {
      throw new ApiError('Recording not found', 404);
    }
    if (!res.ok) {
      throw new ApiError(
        `Failed to fetch recording: ${res.statusText}`,
        res.status,
      );
    }
    return res.json() as Promise<RecordingInfo>;
  }

  /**
   * Get information about a single recording (VoD) as an anonymous
   * share-link holder. No auth required: the share grant id is the
   * credential.
   */
  async getPublicRecording(
    recordingId: string,
    grantId: string,
    accessToken?: string | null,
  ): Promise<RecordingInfo> {
    const res = await fetch(
      `${BASE}/recordings/${encodeURIComponent(recordingId)}/public-view`,
      {
        method: 'POST',
        headers: this.headers(),
        body: JSON.stringify({
          grant_id: grantId,
          ...(accessToken ? { access_token: accessToken } : {}),
        }),
      },
    );
    if (res.status === 404) {
      throw new ApiError('Recording not found', 404);
    }
    if (!res.ok) {
      throw new ApiError(
        `Failed to fetch recording: ${res.statusText}`,
        res.status,
      );
    }
    return res.json() as Promise<RecordingInfo>;
  }

  /**
   * List recordings for a room.
   * This endpoint is public -- no auth required.
   */
  async getRoomRecordings(roomId: string): Promise<RecordingInfo[]> {
    const res = await fetch(
      `${BASE}/rooms/${encodeURIComponent(roomId)}/recordings`,
      { headers: this.headers() },
    );
    if (res.status === 404) {
      return [];
    }
    if (!res.ok) {
      throw new ApiError(
        `Failed to fetch recordings: ${res.statusText}`,
        res.status,
      );
    }
    const body = await res.json();
    // Accept both {recordings: [...]} and a bare array, for flexibility.
    if (Array.isArray(body)) return body as RecordingInfo[];
    if (body && Array.isArray(body.recordings)) {
      return body.recordings as RecordingInfo[];
    }
    return [];
  }

  /**
   * What a dollar is worth in sats. `null` from an older server that does not have the
   * route; an {@link ApiError} (`MM_RATE_UNAVAILABLE`) when the server does not know it.
   *
   * Auth required, like {@link createDonation}.
   */
  async getLightningRate(): Promise<LightningRate | null> {
    const res = await fetch(`${BASE}/lightning/rate`, { headers: this.headers() });
    if (res.status === 404) return null;
    if (res.status === 401) {
      throw new ApiError('Authentication required to donate', 401);
    }
    if (!res.ok) throw await refusal(res, 'The Lightning rate is not known');
    const rate = (await res.json()) as LightningRate;
    if (!isRate(rate.sats_per_usd)) {
      throw new ApiError('The server sent no usable Lightning rate', res.status);
    }
    return rate;
  }

  /**
   * Create a donation. Provider chosen via `payment_provider` field
   * (defaults to "stripe" if omitted, for backward compat with v0 callers).
   *
   * Lightning responses include an `invoice` object containing the BOLT11
   * string + payment_hash; the donor's wallet settles it and the caller
   * proves it with `submitLightningProof`. Stripe responses give a
   * `checkout_url` to redirect to.
   *
   * With `amount_sats` the server refuses when the rate has moved away from it (409,
   * `MM_RATE_CHANGED`, with the current rate in `satsPerUsd`) or is not known (503,
   * `MM_RATE_UNAVAILABLE`). Then there is no tip.
   *
   * Auth required (caller must have set a token).
   */
  async createDonation(req: CreateDonationRequest): Promise<CreateDonationResponse> {
    const res = await fetch(`${BASE}/donations`, {
      method: 'POST',
      headers: this.headers(),
      body: JSON.stringify(req),
    });
    if (res.status === 401) {
      throw new ApiError('Authentication required to donate', 401);
    }
    if (res.status === 412) {
      // The server says why (a host with no Lightning Address, or no Stripe
      // account): show that, not a guess.
      const body = await res.json().catch(() => ({}));
      throw new ApiError(
        body.message ?? 'Stream host has not completed payment onboarding',
        412,
      );
    }
    if (res.status === 400) {
      const body = await res.json().catch(() => ({}));
      throw new ApiError(body.message ?? `Donation rejected: ${res.statusText}`, 400);
    }
    if (res.status === 409 || res.status === 503) {
      throw await refusal(res, `Failed to create donation: ${res.statusText}`);
    }
    if (!res.ok) {
      throw new ApiError(`Failed to create donation: ${res.statusText}`, res.status);
    }
    return res.json() as Promise<CreateDonationResponse>;
  }

  /**
   * Submit a Lightning payment proof — the BOLT11 preimage the donor's
   * wallet returns when settlement completes.
   *
   * The server hashes it with SHA-256 and compares to the payment_hash it
   * extracted from the BOLT11 at /donations time. On match → flips the
   * donation row to `succeeded` and fires the same downstream effects
   * Stripe webhooks already trigger.
   *
   * Auth required (only the donor or recipient can submit).
   */
  async submitLightningProof(
    donationId: string,
    preimage: string,
  ): Promise<{ donation_id: string; status: string; confirmed_at: string }> {
    const res = await fetch(
      `${BASE}/donations/${encodeURIComponent(donationId)}/lightning-proof`,
      {
        method: 'POST',
        headers: { ...this.headers(), 'content-type': 'application/json' },
        body: JSON.stringify({ preimage }),
      },
    );
    if (res.status === 401) throw new ApiError('Authentication required', 401);
    if (!res.ok) {
      let msg = `Failed to submit proof: ${res.statusText}`;
      try {
        const body = await res.json();
        if (body?.message) msg = body.message;
      } catch {
        /* ignore */
      }
      throw new ApiError(msg, res.status);
    }
    return res.json();
  }

  // ---------------------------------------------------------------------------
  // Share-link Lightning paywall (slice 2). All anonymous: the share grant
  // id is the only credential. `kindPath` is `streams/{id}` or
  // `recordings/{id}`.
  // ---------------------------------------------------------------------------

  private async paywallPost<T>(
    kindPath: string,
    action: 'invoice' | 'proof' | 'status',
    body: Record<string, unknown>,
  ): Promise<T> {
    // A phone that changes networks can leave a request open for ever, and the page asks
    // nothing else meanwhile. An invoice takes two answers of a wallet service, 8 s each.
    const tooLong = new AbortController();
    const timer = setTimeout(() => tooLong.abort(), action === 'invoice' ? 20_000 : 10_000);
    try {
      const res = await fetch(`${BASE}/${kindPath}/paywall/${action}`, {
        method: 'POST',
        headers: this.headers(),
        body: JSON.stringify(body),
        signal: tooLong.signal,
      });
      if (!res.ok) {
        let msg = `Paywall request failed: ${res.statusText}`;
        let code: string | undefined;
        try {
          const errBody = await res.json();
          if (errBody?.message) msg = errBody.message;
          code = errBody?.error;
        } catch {
          /* ignore */
        }
        throw new ApiError(msg, res.status, { code });
      }
      return (await res.json()) as T;
    } finally {
      clearTimeout(timer);
    }
  }

  private static streamPaywallPath(streamId: string): string {
    return `streams/${encodeURIComponent(streamId)}`;
  }

  private static recordingPaywallPath(recordingId: string): string {
    return `recordings/${encodeURIComponent(recordingId)}`;
  }

  /** An invoice for a priced stream. `accessToken` is made here and opens it once paid. */
  async createStreamPaywallInvoice(
    streamId: string,
    grantId: string,
    accessToken: string,
  ): Promise<PaywallInvoiceResponse> {
    return this.paywallPost(
      ViewerApiClient.streamPaywallPath(streamId),
      'invoice',
      { grant_id: grantId, access_token: accessToken },
    );
  }

  /** An invoice for a priced recording. `accessToken` is made here and opens it once paid. */
  async createRecordingPaywallInvoice(
    recordingId: string,
    grantId: string,
    accessToken: string,
  ): Promise<PaywallInvoiceResponse> {
    return this.paywallPost(
      ViewerApiClient.recordingPaywallPath(recordingId),
      'invoice',
      { grant_id: grantId, access_token: accessToken },
    );
  }

  /** Prove a stream paywall invoice settled (BOLT11 preimage). */
  async submitStreamPaywallProof(
    streamId: string,
    grantId: string,
    claimId: string,
    preimage: string,
  ): Promise<PaywallProofResponse> {
    return this.paywallPost(
      ViewerApiClient.streamPaywallPath(streamId),
      'proof',
      { grant_id: grantId, claim_id: claimId, preimage },
    );
  }

  /** Prove a recording paywall invoice settled (BOLT11 preimage). */
  async submitRecordingPaywallProof(
    recordingId: string,
    grantId: string,
    claimId: string,
    preimage: string,
  ): Promise<PaywallProofResponse> {
    return this.paywallPost(
      ViewerApiClient.recordingPaywallPath(recordingId),
      'proof',
      { grant_id: grantId, claim_id: claimId, preimage },
    );
  }

  /** Ask whether a stream paywall invoice is paid. */
  async pollStreamPaywallStatus(
    streamId: string,
    grantId: string,
    claimId: string,
  ): Promise<PaywallStatusResponse> {
    return this.paywallPost(
      ViewerApiClient.streamPaywallPath(streamId),
      'status',
      { grant_id: grantId, claim_id: claimId },
    );
  }

  /** Poll a recording paywall claim. */
  async pollRecordingPaywallStatus(
    recordingId: string,
    grantId: string,
    claimId: string,
  ): Promise<PaywallStatusResponse> {
    return this.paywallPost(
      ViewerApiClient.recordingPaywallPath(recordingId),
      'status',
      { grant_id: grantId, claim_id: claimId },
    );
  }
}

/** What the server's error envelope says besides its message. */
export interface ApiErrorDetails {
  /** The server's error code, e.g. `MM_RATE_CHANGED`. */
  code?: string;
  /** With `MM_RATE_CHANGED`: the rate now. */
  satsPerUsd?: number;
}

export class ApiError extends Error {
  status: number;
  code?: string;
  satsPerUsd?: number;

  constructor(message: string, status: number, details: ApiErrorDetails = {}) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = details.code;
    this.satsPerUsd = details.satsPerUsd;
  }
}

function isRate(value: unknown): value is number {
  return Number.isSafeInteger(value) && (value as number) > 0;
}

/** The error in the server's envelope, or `fallback` when the answer has none. */
async function refusal(res: Response, fallback: string): Promise<ApiError> {
  const body = await res.json().catch(() => null);
  return new ApiError(body?.message ?? fallback, res.status, {
    code: body?.error,
    satsPerUsd: isRate(body?.sats_per_usd) ? body.sats_per_usd : undefined,
  });
}

/** Singleton instance for convenience. */
export const viewerApi = new ViewerApiClient();
