import { dashboardClientHeaders } from './clientHeader';
// Creator self-service endpoints under /_mm/client/v1/creator/me/*.
// All calls use the same session token as the admin API; the backend scopes
// every action to the authenticated Matrix user.

const CREATOR_BASE = '/_mm/client/v1/creator/me';

function getToken(): string | null {
  return sessionStorage.getItem('mm_admin_token');
}

/**
 * A non-2xx answer from the creator/client API. `message` is the server's
 * human-readable message (or `HTTP <status>`), so existing `e.message`
 * callers are unchanged; `status` and `code` (the `error` field, e.g.
 * `MM_FEATURE_DISABLED`) let callers branch on what mm-core said.
 */
export class CreatorApiError extends Error {
  /**
   * `serverMessage`: the message is the server's own `message` from a JSON
   * error body, written for people. Otherwise it is `HTTP <status>`, e.g. from
   * a proxy that answered in its own words.
   */
  constructor(
    public readonly status: number,
    message: string,
    public readonly code: string | null = null,
    public readonly serverMessage: boolean = false,
  ) {
    super(message);
    this.name = 'CreatorApiError';
  }
}

async function errorFrom(res: Response): Promise<CreatorApiError> {
  let msg = `HTTP ${res.status}`;
  let code: string | null = null;
  let serverMessage = false;
  try {
    const body = await res.json();
    if (body?.message) {
      msg = body.message;
      serverMessage = typeof body.message === 'string';
    }
    if (typeof body?.error === 'string') code = body.error;
  } catch {
    /* swallow */
  }
  return new CreatorApiError(res.status, msg, code, serverMessage);
}

async function request<T>(path: string, options: RequestInit = {}): Promise<T> {
  const headers: Record<string, string> = {
    Accept: 'application/json',
    ...dashboardClientHeaders(),
    ...(options.headers as Record<string, string> | undefined),
  };
  const token = getToken();
  if (token) headers['Authorization'] = `Bearer ${token}`;
  if (options.body && typeof options.body === 'string') {
    headers['Content-Type'] = 'application/json';
  }

  const res = await fetch(`${CREATOR_BASE}${path}`, { ...options, headers });
  if (!res.ok) throw await errorFrom(res);
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

// ---- Profile ----

export interface CreatorProfile {
  id: string;
  user_id: string;
  display_name: string;
  onboarding_complete: boolean;
  platform_fee_pct: number;
  /** LUD-16 Lightning Address (e.g. "alice@phoenix.acinq.co"). Absent when unset. */
  lightning_address?: string;
  created_at: string;
  /** Present on GET /creator/profile only. */
  stripe?: CreatorStripeStatus;
  /** The mode a creator who connects now would get. GET only. */
  server_mode?: ChargeMode;
}

export type ChargeMode = 'direct' | 'destination';

export interface CreatorStripeStatus {
  connected: boolean;
  mode: ChargeMode | null;
  charges_enabled: boolean;
  tax_collection_active: boolean;
  reconnect_pending: boolean;
  disconnected: boolean;
}

/**
 * Start (or restart) Stripe onboarding. `reconnect` asks for a new account
 * that replaces the current one once Stripe enables charges on it.
 */
export function connectStripe(reconnect: boolean): Promise<{ onboarding_url: string }> {
  return clientRequest<{ onboarding_url: string }>('/creator/onboard', {
    method: 'POST',
    body: JSON.stringify({ reconnect }),
  });
}

export function getCreatorProfile(): Promise<CreatorProfile> {
  return clientRequest<CreatorProfile>('/creator/profile');
}

/** Operator-published terms links (public, unauthenticated). */
export interface LegalLinks {
  creator_terms_url: string | null;
  subscriber_terms_url: string | null;
}

export function getLegalLinks(): Promise<LegalLinks> {
  return clientRequest<LegalLinks>('/legal');
}

/**
 * Update the authenticated user's creator profile.
 *
 * Pass `{lightning_address: "..."}` to set, `{lightning_address: ""}` or
 * `{lightning_address: null}` to clear. Server validates LUD-16 format
 * and returns 400 MM_INVALID_LIGHTNING_ADDRESS on bad input.
 */
export function updateCreatorProfile(
  body: { lightning_address?: string | null },
): Promise<CreatorProfile> {
  return clientRequest<CreatorProfile>('/creator/profile', {
    method: 'PUT',
    body: JSON.stringify(body),
  });
}

// ---- Web page ----

/** The page a person names for themselves. `site` is its name as people see it. */
export interface WebPage {
  url: string;
  site: string;
}

/** Null when there is none. Works on a server without payments, too. */
export async function getMyWebPage(): Promise<WebPage | null> {
  return (await clientRequest<{ web_page: WebPage | null }>('/me/web-page')).web_page;
}

/** An empty address removes the page. 400 with a reason for people when it is refused. */
export async function putMyWebPage(url: string): Promise<WebPage | null> {
  const saved = await clientRequest<{ web_page: WebPage | null }>('/me/web-page', {
    method: 'PUT',
    body: JSON.stringify({ url }),
  });
  return saved.web_page;
}

/** My page that everybody can open. `address` is null when the server does not know its own. */
export interface MyPage {
  shown: boolean;
  /** Whoever opens it may also watch what I have shared with a link for everybody. */
  watch_links: boolean;
  about: string;
  address: string | null;
}

export async function getMyPage(): Promise<MyPage> {
  return clientRequest<MyPage>('/me/page');
}

/** What is left out stays as it is. */
export async function putMyPage(change: Partial<Omit<MyPage, 'address'>>): Promise<MyPage> {
  return clientRequest<MyPage>('/me/page', { method: 'PUT', body: JSON.stringify(change) });
}

// ---- Defaults ----

export interface CreatorDefaults {
  default_stream_min_tier: number;
  default_recording_min_tier: number;
  ads_enabled: boolean;
}

export function getMyDefaults(): Promise<CreatorDefaults> {
  return request<CreatorDefaults>('/defaults');
}

export function putMyDefaults(d: CreatorDefaults): Promise<CreatorDefaults> {
  return request<CreatorDefaults>('/defaults', {
    method: 'PUT',
    body: JSON.stringify(d),
  });
}

// ---- Ingest key (stream key) ----
//
// One durable key per creator for external encoders (OBS/WHIP). The full
// key is returned exactly once, by create/rotate; every other response
// carries only the masked form. Never persist the full key client-side.

export interface IngestKeyView {
  has_key: boolean;
  masked_key: string | null;
  default_room_id: string | null;
  created_at: string | null;
  last_used_at: string | null;
  revoked: boolean;
}

export interface IngestKeyReveal extends IngestKeyView {
  /** The full key, shown once at create/rotate. Absent otherwise. */
  key?: string;
}

export function getMyIngestKey(): Promise<IngestKeyView> {
  return request<IngestKeyView>('/ingest-key');
}

export function createMyIngestKey(defaultRoomId?: string): Promise<IngestKeyReveal> {
  return request<IngestKeyReveal>('/ingest-key', {
    method: 'POST',
    body: JSON.stringify({ default_room_id: defaultRoomId ?? null }),
  });
}

export function rotateMyIngestKey(): Promise<IngestKeyReveal> {
  return request<IngestKeyReveal>('/ingest-key/rotate', {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

export function revokeMyIngestKey(): Promise<{ revoked: boolean }> {
  return request<{ revoked: boolean }>('/ingest-key/revoke', {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

export function putMyIngestDefaultRoom(defaultRoomId: string | null): Promise<IngestKeyView> {
  return request<IngestKeyView>('/ingest-key/default-room', {
    method: 'PUT',
    body: JSON.stringify({ default_room_id: defaultRoomId }),
  });
}

// ---- Labelled scoped keys (Plugin Platform) ----
//
// Extra keys beside the primary stream key, each with a label and scopes,
// for tools and bridges. Like the stream key, the full key is returned
// exactly once, by create/rotate; list rows carry only the masked form.
// Never persist the full key client-side. There is no delete: a revoked
// key stays listed as `revoked`.

/** The scopes this server mints. `analytics.read` authenticates nothing yet. */
export const CREATOR_KEY_SCOPES = ['ingest.publish', 'analytics.read'] as const;

export type CreatorKeyState = 'active' | 'revoked' | 'expired';

export interface CreatorKeyView {
  id: string;
  label: string;
  masked_key: string;
  scopes: string[];
  default_room_id: string | null;
  plugin_id: string | null;
  created_at: string;
  last_used_at: string | null;
  expires_at: string | null;
  revoked: boolean;
  /** Derived server-side: `expired` once `expires_at` passes on an unrevoked key. */
  state: CreatorKeyState;
}

export interface CreatorKeyReveal extends CreatorKeyView {
  /** The full key, shown once at create/rotate. Absent otherwise. */
  key?: string;
}

/** `POST /keys` body. The server rejects unknown fields, so send only these. */
export interface CreateCreatorKeyRequest {
  label: string;
  scopes: string[];
  /** Required with `ingest.publish`; must be null for any other key. */
  default_room_id?: string | null;
  /** RFC 3339, in the future; null or omitted = no expiry. */
  expires_at?: string | null;
}

export function getMyKeys(): Promise<{ keys: CreatorKeyView[] }> {
  return request<{ keys: CreatorKeyView[] }>('/keys');
}

export function createMyKey(body: CreateCreatorKeyRequest): Promise<CreatorKeyReveal> {
  return request<CreatorKeyReveal>('/keys', {
    method: 'POST',
    body: JSON.stringify(body),
  });
}

export function rotateMyKey(id: string): Promise<CreatorKeyReveal> {
  return request<CreatorKeyReveal>(`/keys/${encodeURIComponent(id)}/rotate`, {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

export function revokeMyKey(id: string): Promise<{ revoked: boolean }> {
  return request<{ revoked: boolean }>(`/keys/${encodeURIComponent(id)}/revoke`, {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

// ---- OBS overlay token ----
//
// One token per creator for the OBS browser-source overlay. The full token
// is returned exactly once, by create/rotate; every other response carries
// only the masked form. Never persist the full token client-side.

export interface OverlaySettings {
  theme?: string;
  sound?: boolean;
  min_amount_cents?: number;
  goal_label?: string;
  goal_amount_cents?: number;
  goal_current_cents?: number;
}

export interface OverlayTokenView {
  has_token: boolean;
  masked_token: string | null;
  room_id: string | null;
  kinds: string[];
  settings: OverlaySettings;
  created_at: string | null;
  last_used_at: string | null;
  revoked: boolean;
}

export interface OverlayTokenReveal extends OverlayTokenView {
  /** The full token, shown once at create/rotate. Absent otherwise. */
  token?: string;
  /** Viewer-relative overlay path, e.g. /overlay/mm_overlay_… */
  overlay_path?: string;
}

export function getMyOverlayToken(): Promise<OverlayTokenView> {
  return request<OverlayTokenView>('/overlay-token');
}

export function createMyOverlayToken(roomId?: string): Promise<OverlayTokenReveal> {
  return request<OverlayTokenReveal>('/overlay-token', {
    method: 'POST',
    body: JSON.stringify({ room_id: roomId ?? null }),
  });
}

export function rotateMyOverlayToken(): Promise<OverlayTokenReveal> {
  return request<OverlayTokenReveal>('/overlay-token/rotate', {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

export function revokeMyOverlayToken(): Promise<{ revoked: boolean }> {
  return request<{ revoked: boolean }>('/overlay-token/revoke', {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

export function putMyOverlayConfig(body: {
  kinds?: string[];
  settings?: OverlaySettings;
  room_id?: string | null;
}): Promise<OverlayTokenView> {
  return request<OverlayTokenView>('/overlay-token/config', {
    method: 'PUT',
    body: JSON.stringify(body),
  });
}

export function sendMyOverlayTestAlert(): Promise<{ queued: boolean; event_id: number }> {
  return request<{ queued: boolean; event_id: number }>('/overlay-token/test', {
    method: 'POST',
    body: JSON.stringify({}),
  });
}

/** Absolute OBS browser-source URL for a revealed overlay path. */
export function overlayUrl(overlayPath: string): string {
  return `${window.location.origin}/_mm/viewer${overlayPath}`;
}

// ---- GPU transcode opt-in (FR-314a/c) ----
//
// The broadcaster's default lives on its own endpoint, not on /defaults: PUT
// /defaults replaces the whole row, so folding the field in there would let
// an older client reset it. A server without a Postgres backend answers 501
// (MM_FEATURE_DISABLED) on all four calls.

export interface TranscodeDefault {
  default_opt_in: boolean;
}

export function getTranscodeDefault(): Promise<TranscodeDefault> {
  return request<TranscodeDefault>('/transcode');
}

export function putTranscodeDefault(defaultOptIn: boolean): Promise<TranscodeDefault> {
  return request<TranscodeDefault>('/transcode', {
    method: 'PUT',
    body: JSON.stringify({ default_opt_in: defaultOptIn }),
  });
}

// ---- Recording of encoder broadcasts ----
//
// On its own endpoint for the same reason as the defaults above. A server from before it
// answers 404.

export interface IngestRecording {
  enabled: boolean;
  /** Why the last broadcast that was to be recorded was not; null when it was. */
  problem: { code: string; at: string } | null;
}

export function getIngestRecording(): Promise<IngestRecording> {
  return request<IngestRecording>('/ingest-recording');
}

export function putIngestRecording(enabled: boolean): Promise<IngestRecording> {
  return request<IngestRecording>('/ingest-recording', {
    method: 'PUT',
    body: JSON.stringify({ enabled }),
  });
}

// ---- Live captions opt-in (captions P1) ----
//
// Mirrors the GPU transcode opt-in above: the broadcaster's default lives on
// its own endpoint, not on /defaults, and a server without a Postgres backend
// answers 501 (MM_FEATURE_DISABLED) on all four calls.
//
// Contract with the platform slice: GET/PUT /streams/{id}/captions answers
// StreamCaptions; GET/PUT /captions answers CaptionsDefault.

/** A broadcast's captions setting. `inherit` follows the broadcaster's default. */
export type CaptionsOptIn = 'inherit' | 'on' | 'off';

/** Live STT worker state for a broadcast that is on air. Absent (null) when
 *  the worker never reported — e.g. captions off, or an older server. */
export interface CaptionsSttState {
  state: 'listening' | 'idle' | 'error';
  /** Final segments published per minute, over the worker's recent window. */
  segments_per_min: number | null;
  /** The worker's last error, if it is in `error` state. */
  last_error: string | null;
}

/** `GET/PUT /streams/{id}/captions` response (host only). */
export interface StreamCaptions {
  opt_in: CaptionsOptIn;
  default_opt_in: boolean;
  /** Necessary, not sufficient: captions publish only while this is on. */
  wants_captions: boolean;
  stt: CaptionsSttState | null;
}

/** Host only: a non-host gets 401 (MM_FORBIDDEN), an unknown stream 404. */
export function getStreamCaptions(streamId: string): Promise<StreamCaptions> {
  return clientRequest<StreamCaptions>(`/streams/${encodeURIComponent(streamId)}/captions`);
}

/** Host only, and only while the stream is active (410 once it ended). */
export function putStreamCaptions(streamId: string, optIn: CaptionsOptIn): Promise<StreamCaptions> {
  return clientRequest<StreamCaptions>(`/streams/${encodeURIComponent(streamId)}/captions`, {
    method: 'PUT',
    body: JSON.stringify({ opt_in: optIn }),
  });
}

/** The broadcaster's captions default + default translation targets. */
export interface CaptionsDefault {
  default_opt_in: boolean;
  /** BCP-47 tags (e.g. `["de", "fr"]`) produced for every captioned video. */
  default_target_langs: string[];
}

export function getCaptionsDefault(): Promise<CaptionsDefault> {
  return request<CaptionsDefault>('/captions');
}

export function putCaptionsDefault(body: {
  default_opt_in?: boolean;
  default_target_langs?: string[];
}): Promise<CaptionsDefault> {
  return request<CaptionsDefault>('/captions', {
    method: 'PUT',
    body: JSON.stringify(body),
  });
}

// ---- Tiers ----

export interface CreatorTier {
  id: string;
  creator_user_id: string | null;
  is_platform_default: boolean;
  name: string;
  description: string | null;
  tier_level: number;
  price_cents: number;
  currency: string;
  perks: string[] | unknown;
  /** Chat badge image for subscribers of this tier (TWITCH-65). */
  badge_url: string | null;
  /** The creator lets people in. Only a tier that costs nothing has it. Missing on an older server. */
  needs_approval?: boolean;
  active: boolean;
}

/** Set a tier's chat badge image URL (https only), or clear it with ''. */
export function updateMyTierBadge(
  tierId: string,
  badgeUrl: string,
): Promise<unknown> {
  return clientRequest(`/creator/tiers/${encodeURIComponent(tierId)}`, {
    method: 'PUT',
    body: JSON.stringify({ badge_url: badgeUrl }),
  });
}

/** The server refuses a tier badge image larger than this (256 KiB). */
export const BADGE_IMAGE_MAX_BYTES = 262_144;

/** Upload a PNG, JPEG, WebP or GIF as the tier's badge; returns the hosted URL. */
export function uploadMyTierBadgeImage(
  tierId: string,
  file: File,
): Promise<{ badge_url: string }> {
  const form = new FormData();
  form.append('file', file);
  // A FormData body gets no JSON Content-Type, so the browser sets the boundary.
  return clientRequest(`/creator/tiers/${encodeURIComponent(tierId)}/badge`, {
    method: 'POST',
    body: form,
  });
}

export async function listMyTiers(): Promise<CreatorTier[]> {
  const r = await request<{ tiers: CreatorTier[] }>('/tiers');
  return r.tiers;
}

/**
 * A tier that costs nothing, for all rooms. Whoever has it can do everything a member can.
 * 409 with a reason when the level has, or had, a tier; 400 when a tier that anybody can get
 * would stand above one that the creator lets people into.
 */
export function createFreeTier(tier: {
  level: number;
  name: string;
  description: string;
  needsApproval: boolean;
}): Promise<unknown> {
  const { level, name, description, needsApproval } = tier;
  return clientRequest('/creator/tiers', {
    method: 'POST',
    body: JSON.stringify({
      tier_level: level,
      name,
      price_cents: 0,
      needs_approval: needsApproval,
      ...(description ? { description } : {}),
      permissions: {
        can_read: true,
        can_send: true,
        can_react: true,
        can_comment: true,
        can_watch_recordings: true,
        can_join_live: true,
        can_tip: true,
        can_manage_room: false,
      },
    }),
  });
}

/** Who can join a free tier: anybody, or only whom the creator lets in. Whoever has it keeps it. */
export function setTierNeedsApproval(tierId: string, needsApproval: boolean): Promise<unknown> {
  return clientRequest(`/creator/tiers/${encodeURIComponent(tierId)}`, {
    method: 'PUT',
    body: JSON.stringify({ needs_approval: needsApproval }),
  });
}

/** Somebody who asks to be let into a free tier. */
export interface TierRequest {
  id: string;
  user_id: string;
  tier_id: string;
  tier_name: string;
  tier_level: number;
  note: string | null;
  /** Unix seconds. */
  asked_at: number;
}

export async function listTierRequests(): Promise<TierRequest[]> {
  const r = await request<{ requests: TierRequest[] }>('/tier-requests');
  return r.requests;
}

export function answerTierRequest(id: string, yes: boolean): Promise<unknown> {
  return request(`/tier-requests/${encodeURIComponent(id)}/${yes ? 'accept' : 'decline'}`, { method: 'POST' });
}

/** Ends somebody's free subscription. The server refuses it for one that is paid for. */
export function removeFreeSubscriber(subscriptionId: string): Promise<unknown> {
  return request(`/subscribers/${encodeURIComponent(subscriptionId)}/remove`, { method: 'POST' });
}

export function adoptPlatformTier(
  platformTierId: string,
): Promise<{ ok: boolean; id: string; tier_level: number }> {
  return request(`/tiers/adopt/${encodeURIComponent(platformTierId)}`, {
    method: 'POST',
  });
}

// ---- Earnings ----

export interface CreatorEarnings {
  donations_total_cents: number;
  donations_count: number;
  subscribers_active: number;
  /** Those among them who pay nothing. Missing on an older server. */
  subscribers_free?: number;
  mrr_cents: number;
  /** Lightning donation invoices created on this creator's streams. */
  lightning_invoices_count?: number;
  /** Sum (in USD cents) of those Lightning invoices. */
  lightning_invoices_total_cents?: number;
  /** Always "invoices_created_only" today — surfaces the M1 caveat that
   *  the LNURL-pay path settles wallet-to-wallet without an operator-side
   *  webhook, so this counts INVOICES created, not payments confirmed. */
  lightning_settlement_visibility?: string;
}

export function getMyEarnings(): Promise<CreatorEarnings> {
  return request<CreatorEarnings>('/earnings');
}

// ---- Subscribers ----

export interface CreatorSubscriber {
  id: string;
  subscriber_user_id: string;
  tier_name: string;
  tier_level: number;
  price_cents: number;
  currency: string;
  status: string;
  current_period_end: string;
  created_at: string;
}

export async function listMySubscribers(): Promise<CreatorSubscriber[]> {
  const r = await request<{ subscribers: CreatorSubscriber[] }>('/subscribers');
  return r.subscribers;
}

// ---- Per-room stream-host permissions ----

export interface StreamPermissions {
  mode: 'open' | 'restricted';
  owner_user_id: string | null;
  allowed_user_ids: string[];
}

const CLIENT_BASE = '/_mm/client/v1';

async function clientRequest<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers: Record<string, string> = {
    Accept: 'application/json',
    ...dashboardClientHeaders(),
    ...(init.headers as Record<string, string> | undefined),
  };
  const token = getToken();
  if (token) headers['Authorization'] = `Bearer ${token}`;
  if (init.body && typeof init.body === 'string') {
    headers['Content-Type'] = 'application/json';
  }
  const res = await fetch(`${CLIENT_BASE}${path}`, { ...init, headers });
  if (!res.ok) throw await errorFrom(res);
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

/** A broadcast's setting. `inherit` follows the broadcaster's default. */
export type TranscodeOptIn = 'inherit' | 'on' | 'off';

/** `GET/PUT /streams/{id}/transcode` response (host only). */
export interface StreamTranscode {
  opt_in: TranscodeOptIn;
  default_opt_in: boolean;
  /** An operator released this broadcast's transcoder; only `opt_in: 'on'` clears it. */
  released: boolean;
  /** Necessary, not sufficient: provisioned only for a paying broadcaster whose balance covers it. */
  wants_transcoder: boolean;
}

/** Host only: a non-host gets 401 (MM_FORBIDDEN), an unknown stream 404. */
export function getStreamTranscode(streamId: string): Promise<StreamTranscode> {
  return clientRequest<StreamTranscode>(`/streams/${encodeURIComponent(streamId)}/transcode`);
}

/** Host only, and only while the stream is active (410 once it ended). */
export function putStreamTranscode(streamId: string, optIn: TranscodeOptIn): Promise<StreamTranscode> {
  return clientRequest<StreamTranscode>(`/streams/${encodeURIComponent(streamId)}/transcode`, {
    method: 'PUT',
    body: JSON.stringify({ opt_in: optIn }),
  });
}

/**
 * One entry of `GET /streams/active-mine`: active streams the caller can see.
 * Its scope depends on the server version: older servers return every active
 * stream on the platform (capped, so the caller's own can be cut off); newer
 * ones return the caller's joined rooms plus every stream they host. Either
 * way, callers filter by `host_user_id` themselves.
 */
export interface ActiveStream {
  stream_id: string;
  room_id: string;
  title: string | null;
  host_user_id: string;
  participant_count: number;
  started_at: string;
}

export async function listActiveStreams(): Promise<ActiveStream[]> {
  const r = await clientRequest<{ active_streams: ActiveStream[] }>('/streams/active-mine');
  return r.active_streams;
}

/** A live stream as `GET/PATCH /streams/{id}` returns it (the fields the edit form uses). */
export interface StreamInfo {
  id: string;
  title: string | null;
  category_id: string | null;
  tags: string[];
  language: string | null;
}

/** What `PATCH /streams/{id}` accepts: absent = unchanged, `null` = clear. */
export interface StreamInfoChanges {
  title?: string;
  category_id?: string | null;
  tags?: string[];
  language?: string | null;
}

export function getStream(streamId: string): Promise<StreamInfo> {
  return clientRequest<StreamInfo>(`/streams/${encodeURIComponent(streamId)}`);
}

/** Host only. Send just the fields that changed. */
export function updateStreamInfo(streamId: string, changes: StreamInfoChanges): Promise<StreamInfo> {
  return clientRequest<StreamInfo>(`/streams/${encodeURIComponent(streamId)}`, {
    method: 'PATCH',
    body: JSON.stringify(changes),
  });
}

export interface DiscoverCategory {
  id: string;
  name: string;
  description?: string;
  icon_url?: string;
  display_order: number;
  slug?: string;
}

export async function listCategories(): Promise<DiscoverCategory[]> {
  const r = await clientRequest<{ categories: DiscoverCategory[] }>('/discover/categories');
  return r.categories;
}

export function getRoomPermissions(roomId: string): Promise<StreamPermissions> {
  return clientRequest<StreamPermissions>(
    `/rooms/${encodeURIComponent(roomId)}/stream-permissions`,
  );
}

export function putRoomPermissions(
  roomId: string,
  body: { mode: 'open' | 'restricted'; allowed_user_ids: string[] },
): Promise<StreamPermissions> {
  return clientRequest(
    `/rooms/${encodeURIComponent(roomId)}/stream-permissions`,
    { method: 'PUT', body: JSON.stringify({ ...body, owner_user_id: null }) },
  );
}

export function claimRoomOwner(roomId: string): Promise<StreamPermissions> {
  return clientRequest(
    `/rooms/${encodeURIComponent(roomId)}/stream-permissions/claim`,
    { method: 'POST' },
  );
}

export function enableMMInRoom(
  roomId: string,
): Promise<{ ok: boolean; bot_user_id: string; message: string }> {
  return clientRequest(
    `/rooms/${encodeURIComponent(roomId)}/enable-mm`,
    { method: 'POST' },
  );
}

// ---- Creator analytics (Track B) ----
//
// Endpoints under /creator/me/analytics/* — see WorkingDirectory/analytics-plan.md.

export interface MyRoom {
  matrix_room_id: string;
  stream_count_30d: number;
  donations_cents_30d: number;
  last_stream_at: string | null;
}

export function listMyAnalyticsRooms(): Promise<MyRoom[]> {
  return request<MyRoom[]>('/analytics/rooms');
}

export interface RoomSummary {
  matrix_room_id: string;
  donations_cents_30d: number;
  lightning_paid_cents_30d: number;
  lightning_invoice_only_cents_30d: number;
  stripe_cents_30d: number;
  stream_count_30d: number;
  stream_minutes_30d: number;
  peak_viewers_30d: number;
  unique_donors_30d: number;
}

export function getRoomSummary(roomId: string): Promise<RoomSummary> {
  return request<RoomSummary>(
    `/analytics/rooms/${encodeURIComponent(roomId)}/summary`,
  );
}

export type AnalyticsMetric = 'donations' | 'streams' | 'viewers';
export type AnalyticsRange = '7d' | '30d' | '90d';

export interface TimeseriesPoint {
  ts: string;
  value: number;
}

export interface TimeseriesResponse {
  metric: AnalyticsMetric;
  range: AnalyticsRange;
  unit: string;
  buckets: TimeseriesPoint[];
}

export function getRoomTimeseries(
  roomId: string,
  metric: AnalyticsMetric,
  range: AnalyticsRange = '30d',
): Promise<TimeseriesResponse> {
  return request<TimeseriesResponse>(
    `/analytics/rooms/${encodeURIComponent(roomId)}/timeseries?metric=${metric}&range=${range}`,
  );
}

export interface TopDonor {
  donor_user_id: string;
  total_cents: number;
  donation_count: number;
  last_at: string | null;
  lightning_only: boolean;
}

export function getRoomTopDonors(
  roomId: string,
  limit = 10,
): Promise<TopDonor[]> {
  return request<TopDonor[]>(
    `/analytics/rooms/${encodeURIComponent(roomId)}/top-donors?limit=${limit}`,
  );
}

// ---- Discovery search (S3) ----

export interface SearchResult {
  kind: string;
  id: string;
  origin_server: string;
  room_id: string | null;
  host_user_id: string | null;
  title: string | null;
  category: string | null;
  tags: string[];
  language: string | null;
  content_rating: string;
  live: boolean;
  locked: boolean;
  thumbnail_hint: string | null;
}

export interface SearchResponse {
  results: SearchResult[];
  next_cursor: number | null;
}

/** Search the public catalogue (live, VOD, rooms, creators, categories). */
export async function searchDiscovery(q: string): Promise<SearchResponse> {
  const headers: Record<string, string> = {
    Accept: 'application/json',
    ...dashboardClientHeaders(),
  };
  const token = getToken();
  if (token) headers['Authorization'] = `Bearer ${token}`;
  const res = await fetch(
    `/_mm/client/v1/discover/search?q=${encodeURIComponent(q)}&limit=30`,
    { headers },
  );
  if (!res.ok) throw await errorFrom(res);
  return (await res.json()) as SearchResponse;
}
