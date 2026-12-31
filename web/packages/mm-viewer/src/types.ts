/** Information about a live stream, returned by the stream info API. */
export interface StreamInfo {
  /** Unique stream identifier. */
  id: string;
  /** Human-readable stream title. */
  title: string;
  /** Display name of the stream host. */
  hostDisplayName: string;
  /** Matrix user ID of the host (e.g. @user:server). */
  hostUserId: string;
  /** Whether the stream is currently live. */
  active: boolean;
  /** ISO-8601 timestamp when the stream started, or null if not yet started. */
  startedAt: string | null;
  /** ISO-8601 timestamp when the stream ended, or null if still active. */
  endedAt: string | null;
  /** Current number of viewers. */
  viewerCount: number;
  /** SFU URL for LiveKit connection (only present when active). */
  sfuUrl?: string;
  /** Matrix room ID that the stream belongs to. */
  roomId?: string;
  /**
   * Anonymous share-link Lightning price in sats (V059), wire-named as the
   * API sends it. Null/absent = no anonymous paywall.
   */
  paywall_price_sats?: number | null;
  /**
   * False when the host turned "Allow Lightning tips" off at go-live (V079):
   * the server refuses Lightning tips, so don't offer them.
   */
  allowLightningTips?: boolean;
  /** Discovery category id, or null when none is set. */
  categoryId?: string | null;
  /** Discovery tags (empty when none). */
  tags?: string[];
  /** Language code, or null when none is set. */
  language?: string | null;
  /** Content rating, or null when none is set. */
  contentRating?: string | null;
}

/**
 * Wire shape of the API's `StreamResponse` (mm-api `StreamDetails` schema),
 * as served by `GET /streams/{id}` and `POST /streams/{id}/public-view`.
 * Exported so the mapper test pins it against a real server response.
 */
export interface StreamResponseWire {
  id: string;
  room_id: number;
  host_user_id: string;
  media_type: string;
  title?: string | null;
  status: string;
  participant_count: number;
  started_at: string;
  ended_at?: string | null;
  state_event_id?: string | null;
  min_tier_level?: number | null;
  paywall_price_sats?: number | null;
  /** Absent from servers older than V079, which means allowed. */
  allow_lightning_tips?: boolean;
  category_id?: string | null;
  tags?: string[] | null;
  language?: string | null;
  content_rating?: string | null;
}

/** Short display form of a Matrix user id (`@alice:hs` → `alice`). */
export function shortUserId(userId: string): string {
  const m = /^@?([^:]+)/.exec(userId);
  return m?.[1] ?? userId;
}

/**
 * Map the API wire shape to the camelCase {@link StreamInfo} the pages
 * render. The client must never cast the raw JSON: the wire is
 * snake_case with `status`, while the UI reads `active`, `viewerCount`,
 * `hostDisplayName`, `startedAt` — an unmapped cast renders a live
 * stream as "No active stream" and never joins it.
 */
export function mapStreamInfo(w: StreamResponseWire): StreamInfo {
  return {
    id: w.id,
    title: w.title ?? '(untitled)',
    hostDisplayName: shortUserId(w.host_user_id),
    hostUserId: w.host_user_id,
    active: w.status === 'active',
    startedAt: w.started_at ?? null,
    endedAt: w.ended_at ?? null,
    viewerCount: w.participant_count ?? 0,
    roomId: w.room_id != null ? String(w.room_id) : undefined,
    paywall_price_sats: w.paywall_price_sats ?? null,
    allowLightningTips: w.allow_lightning_tips ?? true,
    categoryId: w.category_id ?? null,
    tags: w.tags ?? [],
    language: w.language ?? null,
    contentRating: w.content_rating ?? null,
  };
}

/** Payment provider supported by the donation flow. */
export type PaymentProvider = 'stripe' | 'lightning';

/** Lightning invoice metadata returned in a Lightning donation response. */
export interface LightningInvoice {
  /** BOLT11 invoice string (e.g. `lnbc500m1...`). */
  bolt11: string;
  /** Payment hash (hex), used for status polling. */
  payment_hash: string;
  /** Optional QR code as `data:image/svg+xml;base64,...` (server-rendered, future PR). */
  qr_data_url?: string;
  /** What the invoice asks for. Absent from servers without `GET /lightning/rate`. */
  amount_sats?: number;
}

/** Answer of `GET /lightning/rate`. */
export interface LightningRate {
  /** Whole sats for one US dollar. */
  sats_per_usd: number;
  /** When the server learned this rate (RFC 3339). */
  as_of: string;
  /** For how many seconds asking again brings nothing newer. */
  valid_secs: number;
}

/** Request body for `POST /donations`. */
export interface CreateDonationRequest {
  stream_id: string;
  amount_cents: number;
  message?: string;
  /** "stripe" (default) or "lightning". Omitting keeps backward-compat with v0 clients. */
  payment_provider?: PaymentProvider;
  /** Lightning only: the number of sats the person has seen. The invoice asks for exactly it. */
  amount_sats?: number;
}

/** Response body for `POST /donations`. */
export interface CreateDonationResponse {
  donation_id: string;
  /** For Stripe: hosted checkout URL. For Lightning: BOLT11 string (also surfaced in `invoice`). */
  checkout_url: string;
  /** Lightning-only metadata; omitted for Stripe responses. */
  invoice?: LightningInvoice;
  tier: string;
  pin_duration_secs: number;
  /** A test account: the invoice is simulated and no wallet can read it. */
  is_mock?: boolean;
}

/**
 * A recording as mm-core sends it (`RecordingResponse` in
 * `contracts/api/generated/mm_api_gen.yaml`): optional values are `null`.
 */
export interface RecordingInfo {
  /** Unique recording identifier. */
  id: string;
  /** Stream this recording belongs to. */
  stream_id: string;
  /** Matrix user ID of the stream host. */
  host_user_id: string;
  /** Type of media in the recording. */
  media_type: 'audio' | 'video' | 'screen';
  /** Optional title. */
  title?: string | null;
  /** Duration in milliseconds; null when not known. */
  duration_ms?: number | null;
  /** File size in bytes. */
  size_bytes?: number | null;
  /** Processing status. */
  status: 'recording' | 'processing' | 'ready' | 'failed';
  /**
   * Link to the recording: a file, an HLS manifest or an `mxc://` address.
   * It can carry a signature (`?exp=…&sig=…`): use it exactly as sent.
   */
  playback_url?: string | null;
  /** Link to the MP4 copy, once there is one. Preferred: every browser plays it. */
  mp4_url?: string | null;
  thumbnail_url?: string | null;
  /** Subscription tier needed to watch; the links are missing without it. */
  min_tier_level?: number | null;
  /** Caption tracks by BCP-47 language (e.g. `{ en: "…/rec.en.vtt" }`). */
  caption_urls?: Record<string, string>;
  /** AI-generated summary of the recording, in the source language. */
  summary?: string | null;
  /** Matrix content URI. */
  mxc_url?: string | null;
  /** ISO-8601 creation timestamp. */
  created_at: string;
  /** Display name of the host (if resolved). */
  host_display_name?: string;
  /**
   * Anonymous share-link Lightning price in sats (V059). Null/absent = no
   * anonymous paywall. While priced and unpaid, public-view withholds the
   * playable URLs (playback_url, mp4_url, mxc_url and caption_urls).
   */
  paywall_price_sats?: number | null;
}

/** Response body for `POST /streams/{id}/paywall/invoice` (and recordings). */
export interface PaywallInvoiceResponse {
  claim_id: string;
  /** BOLT11 invoice for exactly `amount_sats`. */
  bolt11: string;
  payment_hash: string;
  amount_sats: number;
  /** Until when it can be paid, RFC 3339. */
  expires_at: string;
  /** The same in seconds from now. This and the next two are missing on older servers. */
  payable_for_secs?: number;
  /** When the link ends, RFC 3339; afterwards it opens nothing, paid or not. */
  link_ends_at?: string;
  /** The link is for one viewer and opens once. */
  single_use?: boolean;
  /** The server can find out whether it is paid; if not, only the preimage helps. */
  wallet_confirms: boolean;
  /** Sandbox invoice from a mock provider; badge it, never show as real. */
  is_mock: boolean;
}

/** Response body for the paywall proof endpoints. */
export interface PaywallProofResponse {
  claim_id: string;
  status: string;
  /**
   * Only when the invoice was asked for without a token of our own: the
   * one the server made, sent once.
   */
  access_token?: string;
}

/** Response body for the paywall status endpoints. */
export interface PaywallStatusResponse {
  claim_id: string;
  /** "pending" | "succeeded" | "expired" */
  status: string;
  amount_sats: number;
  expires_at: string;
  /** As in the proof's answer. */
  access_token?: string;
}
