// Public types for @matrixmedia/client.
//
// Wire JSON from mm-core's client API (/_mm/client/v1) is snake_case. This SDK
// exposes camelCase to consumers and maps at the network boundary (see the
// small `map*` helpers below). Keep all SDK types in this single file.

import { parseEventNamespaces, type EventNamespaces } from "./eventNamespaces";

import type { components } from "./generated/api-types";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/**
 * The SDK's error categories. Coarse on purpose: a caller branches on "is this a
 * paywall / an auth problem / a rate limit", not on thirty server codes. For the
 * precise code the server sent, read {@link MMError.serverCode}.
 *
 * `"unknown"` means the failure has no category here — either the server sent a
 * code with no SDK equivalent (e.g. `MM_ROOM_FULL`), or no code at all and an HTTP
 * status that says nothing more specific.
 */
export type ErrorCode =
  | "stream_ended"
  | "forbidden"
  | "not_found"
  | "unauthorized"
  | "rate_limited"
  | "content_gated"
  | "payment_required"
  | "invalid_request"
  // Client-synthesized (never sent by the server): the request exceeded the
  // configured timeout, or the transport failed before a response arrived.
  | "timeout"
  | "network"
  | "unknown";

/**
 * Every code the server can put in the error envelope's `error` field, from the
 * OpenAPI contract — which `crates/mm-api/tests/contract_error_codes.rs` pins to
 * mm-core's own enum plus the few codes individual routes send as plain strings.
 */
export type ServerErrorCode = components["schemas"]["ErrorCode"];

/**
 * What each server code means to an SDK caller.
 *
 * Typed `Record<ServerErrorCode, ErrorCode>`, so this is **exhaustive by
 * construction**: a code added to the contract without an entry here fails the
 * type-check (and CI), and an entry for a code the contract does not list fails it
 * too. The first version of this file mapped a lowercase vocabulary the server
 * never sends, so every real error reached callers as `"unknown"`; this is what
 * stops that happening again silently.
 */
const FROM_SERVER: Record<ServerErrorCode, ErrorCode> = {
  MM_NOT_FOUND: "not_found",
  MM_STREAM_ENDED: "stream_ended",
  MM_RATE_LIMITED: "rate_limited",
  M_LIMIT_EXCEEDED: "rate_limited",

  MM_INVALID_TOKEN: "unauthorized",
  // Ambiguous on the wire. mm-core sends it, always with HTTP 401, both for "not
  // allowed" ("only the host can end the stream") and for a missing, invalid or
  // expired session or refresh token. Only `message` tells the two apart.
  MM_FORBIDDEN: "forbidden",
  // A tier that does not permit an ACTION (as opposed to viewing content).
  MM_PERMISSION_DENIED: "forbidden",

  // Paywalls: the content needs a higher tier or a purchase.
  MM_CONTENT_GATED: "content_gated",
  MM_TIER_TOO_LOW: "content_gated",
  MM_INSUFFICIENT_TIER: "content_gated",

  MM_PAYMENT_FAILED: "payment_required",
  // A share-link viewer must pay the target's Lightning paywall price;
  // the viewer opens its paywall sheet on this code.
  MM_PAYMENT_REQUIRED: "payment_required",
  // The broadcaster's balance does not cover the broadcast; the remedy is to pay.
  MM_BALANCE_TOO_LOW: "payment_required",

  MM_INVALID_REQUEST: "invalid_request",
  MM_INVALID_AMOUNT: "invalid_request",
  MM_WEBHOOK_INVALID: "invalid_request",
  MM_INVALID_PAYMENT_PROVIDER: "invalid_request",
  MM_INVALID_LIGHTNING_ADDRESS: "invalid_request",
  M_USERNAME_INVALID: "invalid_request",
  M_HONEYPOT_FILLED: "invalid_request",
  // Admin settings: a key that cannot be set from the API, or values rejected.
  MM_SETTINGS_READ_ONLY: "invalid_request",
  MM_SETTINGS_INVALID: "invalid_request",

  // No SDK category. Callers who care read `serverCode`.
  MM_STREAM_ACTIVE: "unknown",
  MM_ROOM_FULL: "unknown",
  MM_TIER_LIMIT_REACHED: "unknown",
  // A live subscription to this creator already exists; manage it, don't retry.
  MM_ALREADY_SUBSCRIBED: "unknown",
  // Lightning tips: show the new number of sats, or offer the card.
  MM_RATE_CHANGED: "unknown",
  MM_RATE_UNAVAILABLE: "unknown",
  // A repeated tip: it is paid, or a new one is needed. Never pay again without asking.
  MM_TIP_ALREADY_PAID: "unknown",
  MM_TIP_NOT_PAYABLE: "unknown",
  MM_TV_STOPPED: "unknown",
  MM_TV_NO_ACCESS: "unknown",
  MM_TV_ENDED: "unknown",
  MM_TV_CANNOT_SHOW: "unknown",
  M_USERNAME_RESERVED: "unknown",
  M_USERNAME_TAKEN: "unknown",
  MM_SFU_UNAVAILABLE: "unknown",
  MM_HOMESERVER_UNREACHABLE: "unknown",
  MM_INTERNAL: "unknown",
  MM_FEATURE_DISABLED: "unknown",
  MM_MONETIZATION_DISABLED: "unknown",
  MM_SUBSCRIPTIONS_DISABLED: "unknown",
  MM_CREATOR_NOT_ONBOARDED: "unknown",
  // 409s: the request conflicts with the current state (stale revision, a change
  // that would lock the admin out, a deleted ad). Reload or rethink, not retry.
  MM_AD_CONFLICT: "unknown",
  MM_SETTINGS_CONFLICT: "unknown",
  MM_SETTINGS_LOCKOUT: "unknown",
  MM_SETTINGS_REENTER_SECRETS: "unknown",
  // The server has no settings encryption key; nothing in the request can fix that.
  MM_SETTINGS_NO_KEY: "unknown",
  // Sent with 413/415 (the file) and 507 (the server's disk), so it is not always
  // the caller's fault; `data.hint` says which.
  MM_AD_UPLOAD_REJECTED: "unknown",
  // A server-side 408. The SDK's own "timeout" means the CLIENT gave up waiting.
  MM_AD_UPLOAD_TIMEOUT: "unknown",
};

/**
 * Codes the SDK itself uses, accepted verbatim on the wire. No mm-core sends them;
 * kept so that existing test doubles written against the SDK's documented names
 * keep working.
 */
const SDK_CODES: ReadonlySet<string> = new Set<ErrorCode>([
  "stream_ended",
  "forbidden",
  "not_found",
  "unauthorized",
  "rate_limited",
  "content_gated",
  "payment_required",
  "invalid_request",
  "unknown",
]);

/**
 * When the body carries no recognisable code — a proxy's HTML error page, Axum's
 * plain-text rejection of a malformed body, or a code newer than this SDK — the HTTP
 * status is still meaningful.
 */
function fromStatus(status: number | undefined): ErrorCode {
  switch (status) {
    case 400:
    case 422:
      return "invalid_request";
    case 401:
      return "unauthorized";
    case 402:
      return "payment_required";
    case 403:
      return "forbidden";
    case 404:
      return "not_found";
    case 410:
      return "stream_ended";
    case 429:
      return "rate_limited";
    default:
      return "unknown";
  }
}

/** Typed error thrown by every MMClient method on a non-2xx response. */
export class MMError extends Error {
  /** The SDK's category for this failure. See {@link ErrorCode}. */
  readonly code: ErrorCode;
  /** HTTP status code of the failing response. */
  readonly status: number;
  /** Optional server-provided retry hint, in milliseconds. */
  readonly retryAfterMs: number | null;
  /** Raw error body, for callers that need extra fields (e.g. paywall info). */
  readonly data: Record<string, unknown>;
  /**
   * The exact code the server sent (e.g. `"MM_ROOM_FULL"`), or `null` when the body
   * had none. Use it when {@link code}'s category is too coarse.
   */
  readonly serverCode: string | null;

  constructor(
    code: ErrorCode,
    status: number,
    message: string,
    retryAfterMs: number | null = null,
    data: Record<string, unknown> = {},
    serverCode: string | null = null,
  ) {
    super(message);
    this.name = "MMError";
    this.code = code;
    this.status = status;
    this.retryAfterMs = retryAfterMs;
    this.data = data;
    this.serverCode = serverCode;
  }
}

/**
 * Normalize the envelope's `error` field into an SDK {@link ErrorCode}.
 *
 * Server codes (`MM_*`, `M_*`) are translated; the SDK's own names pass through;
 * anything else falls back to what the HTTP `status` says, when one is given.
 */
export function toErrorCode(raw: unknown, status?: number): ErrorCode {
  if (typeof raw === "string") {
    if (Object.prototype.hasOwnProperty.call(FROM_SERVER, raw)) {
      return FROM_SERVER[raw as ServerErrorCode];
    }
    if (SDK_CODES.has(raw)) {
      return raw as ErrorCode;
    }
  }
  return fromStatus(status);
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

/** Matrix OpenID token returned by the homeserver. */
export interface MatrixOpenIdToken {
  access_token: string;
  token_type: string;
  matrix_server_name: string;
  expires_in: number;
}

/** Result of exchanging a Matrix OpenID token for an MM session JWT. */
export interface AuthResult {
  mmToken: string;
  refreshToken: string;
  userId: string;
  /** Token lifetime in seconds. */
  expiresIn: number;
  /**
   * The server's event names (ADR-0011), validated. A server that announces
   * nothing yields the default: built-in names, write legacy.
   */
  eventNamespaces: EventNamespaces;
}

interface AuthResponseWire {
  mm_token: string;
  refresh_token: string;
  user_id: string;
  expires_in: number;
  /** Absent from servers older than ADR-0011. */
  event_namespaces?: unknown;
}

export function mapAuthResult(w: AuthResponseWire): AuthResult {
  return {
    mmToken: w.mm_token,
    refreshToken: w.refresh_token,
    userId: w.user_id,
    expiresIn: w.expires_in,
    eventNamespaces: parseEventNamespaces(w.event_namespaces),
  };
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

export type MediaType = "audio" | "video" | "screen";
/**
 * Stream status as emitted by the server (`mm_core::types::StreamStatus`:
 * `Active | Ended`). An earlier SDK version also declared `"ending"`, but the
 * server has never emitted that value.
 */
export type StreamStatus = "active" | "ended";

/** E2EE key material returned by create/join for encrypted streams. */
export interface E2eeStreamInfo {
  enabled: boolean;
  algorithm: string;
  keyId: string;
  keyGeneration: number;
  keyB64: string;
}

interface E2eeStreamInfoWire {
  enabled: boolean;
  algorithm: string;
  key_id: string;
  key_generation: number;
  key_b64: string;
}

function mapE2eeRequired(w: E2eeStreamInfoWire): E2eeStreamInfo {
  return {
    enabled: w.enabled,
    algorithm: w.algorithm,
    keyId: w.key_id,
    keyGeneration: w.key_generation,
    keyB64: w.key_b64,
  };
}

function mapE2ee(w?: E2eeStreamInfoWire): E2eeStreamInfo | undefined {
  return w ? mapE2eeRequired(w) : undefined;
}

/**
 * Summary of an active or recently-ended stream. Mirrors mm-api's
 * `StreamResponse` (returned by `getStream`, and as array items by
 * `listRoomStreams`). Note `listActiveMine` returns the narrower
 * {@link ActiveStream} instead.
 */
export interface StreamSummary {
  id: string;
  /** Stringified from the numeric `room_id` on the wire. */
  roomId: string;
  hostUserId: string;
  mediaType: MediaType;
  title?: string;
  status: StreamStatus;
  participantCount: number;
  startedAt: string;
  endedAt?: string;
  stateEventId?: string;
  /** Per-content tier gate. Absent/undefined = free. */
  minTierLevel?: number;
  /**
   * Anonymous share-link Lightning price in sats (V059).
   * Absent/undefined = no anonymous paywall.
   */
  paywallPriceSats?: number;
  /**
   * False when the host turned "Allow Lightning tips" off at go-live (V079).
   * Absent/undefined (older servers) = allowed.
   */
  allowLightningTips?: boolean;
  /** Discovery category id. Absent = none. */
  categoryId?: string;
  /** Discovery tags. Empty = none. */
  tags?: string[];
  /** Spoken language code. Absent = none. */
  language?: string;
  /** Convenience: true when the stream is currently active. */
  isLive: boolean;
}

/**
 * Wire shape of mm-api's `StreamResponse` (spec schema `StreamDetails`).
 * Exported so the generated-types parity test can assert it stays in lockstep
 * with `contracts/api/mm_api_v1.yaml` (see `__tests__/types-parity.test-d.ts`).
 */
export interface StreamSummaryWire {
  id: string;
  room_id: number;
  host_user_id: string;
  media_type: MediaType;
  title?: string | null;
  status: StreamStatus;
  participant_count: number;
  started_at: string;
  ended_at?: string | null;
  state_event_id?: string | null;
  min_tier_level?: number | null;
  paywall_price_sats?: number | null;
  allow_lightning_tips?: boolean;
  tv_way?: "live" | "none";
  category_id?: string | null;
  tags?: string[];
  language?: string | null;
}

/**
 * Changes for `updateStreamInfo`. An absent key keeps the current value;
 * `null` clears `category_id` / `language`; `[]` clears `tags`.
 */
export type StreamInfoChanges = {
  title?: string;
  category_id?: string | null;
  tags?: string[];
  language?: string | null;
};

export function mapStreamSummary(w: StreamSummaryWire): StreamSummary {
  return {
    id: w.id,
    roomId: String(w.room_id),
    hostUserId: w.host_user_id,
    mediaType: w.media_type,
    title: w.title ?? undefined,
    status: w.status,
    participantCount: w.participant_count,
    startedAt: w.started_at,
    endedAt: w.ended_at ?? undefined,
    // "" when the stream's marker write failed: no anchor, same as absent.
    stateEventId: w.state_event_id || undefined,
    minTierLevel: w.min_tier_level ?? undefined,
    paywallPriceSats: w.paywall_price_sats ?? undefined,
    allowLightningTips: w.allow_lightning_tips,
    categoryId: w.category_id ?? undefined,
    tags: w.tags,
    language: w.language ?? undefined,
    isLive: w.status === "active",
  };
}

/**
 * Response from creating (or resuming) a stream. Mirrors mm-api's
 * `CreateStreamResponse` — this is NOT a {@link StreamSummary} superset; it
 * carries the host's SFU (and optional mm-switch) connection credentials.
 */
export interface CreateStreamResponse {
  streamId: string;
  sfuUrl: string;
  sfuToken: string;
  stateEventId: string;
  e2ee?: E2eeStreamInfo;
  /** mm-switch HTTP base URL, when the host should publish to mm-switch. */
  switchUrl?: string;
  /** The source id the host should publish as. */
  switchSourceId?: string;
  /** HMAC-signed publisher token for mm-switch authentication. */
  switchPublisherToken?: string;
}

/** Wire shape of mm-api's `CreateStreamResponse` (exported for the parity test). */
export interface CreateStreamResponseWire {
  stream_id: string;
  sfu_url: string;
  sfu_token: string;
  state_event_id: string;
  e2ee?: E2eeStreamInfoWire | null;
  switch_url?: string | null;
  switch_source_id?: string | null;
  switch_publisher_token?: string | null;
}

export function mapCreateStreamResponse(
  w: CreateStreamResponseWire,
): CreateStreamResponse {
  return {
    streamId: w.stream_id,
    sfuUrl: w.sfu_url,
    sfuToken: w.sfu_token,
    stateEventId: w.state_event_id,
    e2ee: mapE2ee(w.e2ee ?? undefined),
    switchUrl: w.switch_url ?? undefined,
    switchSourceId: w.switch_source_id ?? undefined,
    switchPublisherToken: w.switch_publisher_token ?? undefined,
  };
}

/** Options for creating a stream. */
export interface CreateStreamOptions {
  title?: string;
  mediaType?: MediaType;
  e2ee?: boolean;
}

/** Response from joining a stream as a viewer (subscribe-only). */
export interface JoinStreamResponse {
  sfuUrl: string;
  sfuToken: string;
  participantId: string;
  e2ee?: E2eeStreamInfo;
  /**
   * mm-switch HTTP base URL. When present the server prefers that the viewer
   * receive media directly from mm-switch (`POST {switchUrl}/api/viewers/offer`)
   * instead of the LiveKit SFU. Absent when mm-switch is not configured.
   */
  switchUrl?: string;
  /** The mm-switch source id this stream publishes as. */
  switchSourceId?: string;
  /**
   * Server-assigned viewer id. Clients MUST use this exact value as `id` when
   * calling `POST {switchUrl}/api/viewers/offer`; mm-core uses the same id to
   * route server-side operations (ad switching, cleanup) to this viewer.
   */
  switchViewerId?: string;
  /**
   * HMAC-signed viewer token for mm-switch authentication. Present only when
   * both mm-switch and its auth secret are configured on the server.
   */
  switchViewerToken?: string;
}

/** Wire shape of mm-api's `JoinStreamResponse` (exported for the parity test). */
export interface JoinResponseWire {
  sfu_url: string;
  sfu_token: string;
  participant_id: string;
  e2ee?: E2eeStreamInfoWire;
  switch_url?: string | null;
  switch_source_id?: string | null;
  switch_viewer_id?: string | null;
  switch_viewer_token?: string | null;
}

export function mapJoinStreamResponse(w: JoinResponseWire): JoinStreamResponse {
  return {
    sfuUrl: w.sfu_url,
    sfuToken: w.sfu_token,
    participantId: w.participant_id,
    e2ee: mapE2ee(w.e2ee),
    switchUrl: w.switch_url ?? undefined,
    switchSourceId: w.switch_source_id ?? undefined,
    switchViewerId: w.switch_viewer_id ?? undefined,
    switchViewerToken: w.switch_viewer_token ?? undefined,
  };
}

// ---------------------------------------------------------------------------
// Recordings (VoD)
// ---------------------------------------------------------------------------

/**
 * Recording status domain (`mm_db::models::RecordingStatus`). The client API
 * filters `deleted` rows out of its responses (list returns `ready` only; the
 * single-recording GET 404s deleted rows), but the value is part of the shared
 * `RecordingStatus` contract enum, so it is declared here defensively.
 */
export type RecordingStatus =
  | "recording"
  | "processing"
  | "ready"
  | "failed"
  | "deleted";

/**
 * A recorded stream available for VoD playback. Mirrors mm-api's
 * `RecordingResponse`.
 */
export interface RecordingItem {
  id: string;
  streamId: string;
  hostUserId: string;
  mediaType: MediaType;
  title?: string;
  status: RecordingStatus;
  durationMs?: number;
  sizeBytes?: number;
  /** Preferred URL to actually play the VoD (CDN, then MXC, then local). */
  playbackUrl?: string;
  mxcUrl?: string;
  thumbnailUrl?: string;
  /** H264/AAC faststart MP4 sibling. Present only when ready. */
  mp4Url?: string;
  /** Caption tracks by language code. Never a URL that 404s. */
  captionUrls?: Record<string, string>;
  /** Per-language summaries. */
  summaries?: Record<string, string>;
  /** Source-language summary convenience. */
  summary?: string;
  createdAt: string;
  /** Per-content tier gate. Absent/undefined = free. */
  minTierLevel?: number;
  /**
   * Anonymous share-link Lightning price in sats (V059).
   * Absent/undefined = no anonymous paywall.
   */
  paywallPriceSats?: number;
  /** Ad policy for VoD playback (pre-roll/mid-rolls/post-roll). */
  adPolicy?: Record<string, unknown>;
}

/**
 * Wire shape of mm-api's `RecordingResponse` (spec schema `Recording`).
 * Exported for the parity test.
 */
export interface RecordingItemWire {
  id: string;
  stream_id: string;
  host_user_id: string;
  media_type: MediaType;
  title?: string | null;
  status: RecordingStatus;
  duration_ms?: number | null;
  size_bytes?: number | null;
  playback_url?: string | null;
  mxc_url?: string | null;
  thumbnail_url?: string | null;
  mp4_url?: string | null;
  caption_urls?: Record<string, string>;
  summaries?: Record<string, string>;
  summary?: string | null;
  created_at: string;
  min_tier_level?: number | null;
  paywall_price_sats?: number | null;
  ad_policy?: Record<string, unknown> | null;
}

export function mapRecordingItem(w: RecordingItemWire): RecordingItem {
  return {
    id: w.id,
    streamId: w.stream_id,
    hostUserId: w.host_user_id,
    mediaType: w.media_type,
    title: w.title ?? undefined,
    status: w.status,
    durationMs: w.duration_ms ?? undefined,
    sizeBytes: w.size_bytes ?? undefined,
    playbackUrl: w.playback_url ?? undefined,
    mxcUrl: w.mxc_url ?? undefined,
    thumbnailUrl: w.thumbnail_url ?? undefined,
    mp4Url: w.mp4_url ?? undefined,
    captionUrls: w.caption_urls,
    summaries: w.summaries,
    summary: w.summary ?? undefined,
    createdAt: w.created_at,
    minTierLevel: w.min_tier_level ?? undefined,
    paywallPriceSats: w.paywall_price_sats ?? undefined,
    adPolicy: w.ad_policy ?? undefined,
  };
}

// ---------------------------------------------------------------------------
// Tiers
// ---------------------------------------------------------------------------

/**
 * Per-tier permissions object. Mirrors mm-core's `TierPermissions`. Passed
 * through as-is from the wire (already camel-free booleans on both sides).
 */
export interface TierPermissions {
  can_read: boolean;
  can_send: boolean;
  can_react: boolean;
  can_comment: boolean;
  can_watch_recordings: boolean;
  can_join_live: boolean;
  can_tip: boolean;
  can_manage_room: boolean;
}

/**
 * A subscription tier offered by a creator (public listing). Mirrors mm-api's
 * `TierResponse`.
 */
export interface Tier {
  id: string;
  creatorUserId?: string;
  roomId?: string;
  name: string;
  description?: string;
  tierLevel: number;
  priceCents: number;
  currency: string;
  stripePriceId?: string;
  perks: string[];
  permissions: TierPermissions;
  active: boolean;
  createdAt: string;
}

interface TierWire {
  id: string;
  creator_user_id?: string | null;
  room_id?: string | null;
  name: string;
  description?: string | null;
  tier_level: number;
  price_cents: number;
  currency: string;
  stripe_price_id?: string | null;
  perks: string[];
  permissions: TierPermissions;
  active: boolean;
  created_at: string;
}

export function mapTier(w: TierWire): Tier {
  return {
    id: w.id,
    creatorUserId: w.creator_user_id ?? undefined,
    roomId: w.room_id ?? undefined,
    name: w.name,
    description: w.description ?? undefined,
    tierLevel: w.tier_level,
    priceCents: w.price_cents,
    currency: w.currency,
    stripePriceId: w.stripe_price_id ?? undefined,
    perks: w.perks,
    permissions: w.permissions,
    active: w.active,
    createdAt: w.created_at,
  };
}

// ---------------------------------------------------------------------------
// Donations
// ---------------------------------------------------------------------------

/** Options for creating a donation against a stream. */
export interface DonateOptions {
  amountCents: number;
  message?: string;
}

/** Visual donation tier based on amount. Mirrors mm-payment's tier names. */
export type DonationTier =
  | "blue"
  | "green"
  | "yellow"
  | "orange"
  | "magenta"
  | "red"
  | "gold";

/**
 * Lightning invoice metadata returned for `payment_provider == "lightning"`.
 * Wire shape of mm-api's `LightningInvoice` (exported for the parity test).
 */
export interface LightningInvoiceWire {
  /** BOLT11 invoice string (e.g. `lnbc500m1...`). */
  bolt11: string;
  /** Payment hash (hex), used for status polling. */
  payment_hash: string;
  /** The sats the invoice asks for; missing when that is no whole number. */
  amount_sats?: number;
  /** QR code as `data:image/svg+xml;base64,...`. */
  qr_data_url?: string | null;
}

/** Result of initiating a donation (checkout). */
export interface DonationResult {
  donationId: string;
  checkoutUrl: string;
}

/**
 * Wire shape of mm-api's `CreateDonationResponse` (exported for the parity
 * test). `checkout_url` is a Stripe Checkout URL for `payment_provider ==
 * "stripe"` and the BOLT11 invoice string for `"lightning"`.
 */
export interface DonationResultWire {
  donation_id: string;
  checkout_url: string;
  invoice?: LightningInvoiceWire | null;
  tier: DonationTier;
  pin_duration_secs: number;
}

export function mapDonationResult(w: DonationResultWire): DonationResult {
  return {
    donationId: w.donation_id,
    checkoutUrl: w.checkout_url,
  };
}

// ---------------------------------------------------------------------------
// Advertising
// ---------------------------------------------------------------------------

/** Ad metadata returned inside a `serve_ad` decision. Mirrors `AdDecisionAd`. */
export interface AdCreative {
  id: string;
  title: string;
  mediaUrl: string;
  durationSecs: number;
  /** Where a click on the ad leads: an `https` link, or null. */
  clickThroughUrl: string | null;
  ownerType: string;
}

/**
 * Ad decision returned for an upcoming ad slot. mm-ads' `AdDecision` is a
 * serde internally-tagged enum (`tag = "type"`), so this is a discriminated
 * union on `type`.
 */
export type AdDecision =
  | {
      type: "serve_ad";
      ad: AdCreative;
      impressionToken: string;
      challenge: string;
      viewerSecret: string;
      slot: string;
      enforcement: string;
      skipAfterSecs: number;
    }
  | { type: "no_ad"; reason: string };

interface AdCreativeWire {
  ad_id: string;
  title: string;
  media_url: string;
  duration_secs: number;
  click_through_url: string | null;
  owner_type: string;
}

type AdDecisionWire =
  | {
      type: "serve_ad";
      ad: AdCreativeWire;
      impression_token: string;
      challenge: string;
      viewer_secret: string;
      slot: string;
      enforcement: string;
      skip_after_secs: number;
    }
  | { type: "no_ad"; reason: string };

/**
 * An ad's link when it is an absolute `https` link, else null. The advertiser
 * types it in, and some other schemes can run code in the page.
 */
function httpsLink(link: string | null | undefined): string | null {
  if (!link) return null;
  try {
    return new URL(link).protocol === "https:" ? link : null;
  } catch {
    return null;
  }
}

export function mapAdDecision(w: AdDecisionWire): AdDecision {
  if (w.type === "no_ad") {
    return { type: "no_ad", reason: w.reason };
  }
  return {
    type: "serve_ad",
    ad: {
      id: w.ad.ad_id,
      title: w.ad.title,
      mediaUrl: w.ad.media_url,
      durationSecs: w.ad.duration_secs,
      clickThroughUrl: httpsLink(w.ad.click_through_url),
      ownerType: w.ad.owner_type,
    },
    impressionToken: w.impression_token,
    challenge: w.challenge,
    viewerSecret: w.viewer_secret,
    slot: w.slot,
    enforcement: w.enforcement,
    skipAfterSecs: w.skip_after_secs,
  };
}

/** Proof submitted when an ad finishes playing (HMAC challenge-response). */
export interface AdCompletePayload {
  impressionToken: string;
  challengeResponse: string;
  timestamp: number;
}

// ---------------------------------------------------------------------------
// Server-parity models: endpoints mm-core exposes under /_mm/client/v1 that
// predate these bindings. Wire shapes mirror crates/mm-api/src/client.rs.
// ---------------------------------------------------------------------------

/**
 * A currently-live stream from `GET /streams/active-mine`.
 *
 * Deliberately NOT a {@link StreamSummary}: mm-api's `ActiveStreamEntry` is a
 * narrower row that carries no `media_type` or `status`, and names the id
 * `stream_id`. Modelling it honestly beats fabricating the missing fields.
 */
export interface ActiveStream {
  id: string;
  roomId: string;
  hostUserId: string;
  title?: string;
  participantCount: number;
  startedAt: string;
}

export interface ActiveStreamWire {
  stream_id: string;
  room_id: string;
  title?: string | null;
  host_user_id: string;
  participant_count: number;
  started_at: string;
  tv_way?: "live" | "none";
}

export function mapActiveStream(w: ActiveStreamWire): ActiveStream {
  return {
    id: w.stream_id,
    roomId: String(w.room_id),
    hostUserId: w.host_user_id,
    title: w.title ?? undefined,
    participantCount: w.participant_count,
    startedAt: w.started_at,
  };
}

/** Short-lived coturn REST credentials from `GET /turn-credentials`. */
export interface TurnCredentials {
  /**
   * ICE server URIs the credential is valid for. Empty when the server has no
   * `MM_TURN_URLS` configured — there is then no TURN to use: connect with
   * STUN only.
   */
  urls: string[];
  /** coturn REST username: `"<unix_expiry>[:<opaque_id>]"`. */
  username: string;
  /** `base64(HMAC-SHA1(shared_secret, username))`. */
  credential: string;
  /** Seconds until expiry (also encoded in `username`). */
  ttlSecs: number;
}

export interface TurnCredentialsWire {
  urls: string[];
  username: string;
  credential: string;
  ttl_secs: number;
}

export function mapTurnCredentials(w: TurnCredentialsWire): TurnCredentials {
  return {
    urls: w.urls ?? [],
    username: w.username,
    credential: w.credential,
    ttlSecs: w.ttl_secs,
  };
}

/** One row of `GET /streams/{id}/participants`. */
export interface Participant {
  id: string;
  userId: string;
  role: string;
  joinedAt: string;
}

export interface ParticipantWire {
  id: string;
  user_id: string;
  role: string;
  joined_at: string;
}

export function mapParticipant(w: ParticipantWire): Participant {
  return {
    id: w.id,
    userId: w.user_id,
    role: w.role,
    joinedAt: w.joined_at,
  };
}

/** Result of `POST /streams/{id}/record` (host only). */
export interface StartRecordingResult {
  recordingId: string;
  egressId: string;
  status: string;
  segment: number;
}

export interface StartRecordingWire {
  recording_id: string;
  egress_id: string;
  status: string;
  segment: number;
}

export function mapStartRecordingResult(
  w: StartRecordingWire,
): StartRecordingResult {
  return {
    recordingId: w.recording_id,
    egressId: w.egress_id,
    status: w.status,
    segment: w.segment,
  };
}

/** Result of `DELETE /streams/{id}/record` (host only). */
export interface StopRecordingResult {
  ok: boolean;
  /** Absent when the stream had no active egress to stop. */
  egressId?: string;
  status: string;
}

export interface StopRecordingWire {
  ok: boolean;
  egress_id?: string | null;
  status: string;
}

export function mapStopRecordingResult(
  w: StopRecordingWire,
): StopRecordingResult {
  return {
    ok: w.ok,
    egressId: w.egress_id ?? undefined,
    status: w.status,
  };
}

/** Result of `POST /streams/{id}/rotate-key` (host only). */
export interface RotateKeyResult {
  streamId: string;
  /** The new key material; `keyGeneration` is the previous one plus 1. */
  e2ee: E2eeStreamInfo;
}

export interface RotateKeyWire {
  stream_id: string;
  e2ee: E2eeStreamInfoWire;
}

export function mapRotateKeyResult(w: RotateKeyWire): RotateKeyResult {
  return {
    streamId: w.stream_id,
    e2ee: mapE2eeRequired(w.e2ee),
  };
}
