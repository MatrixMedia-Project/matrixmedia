// ---------------------------------------------------------------------------
// API response types matching mm_api_v1.yaml admin + stream schemas
// ---------------------------------------------------------------------------

export type HealthCheckStatus = 'ok' | 'degraded' | 'error';

export interface ComponentHealth {
  status: HealthCheckStatus;
  latency_ms?: number;
  message?: string;
}

export interface HealthResponse {
  status: HealthCheckStatus;
  version: string;
  /** Git commit of the mm-core build; null when the image was built without one. */
  commit?: string | null;
  checks: {
    database: ComponentHealth;
    homeserver: ComponentHealth;
    sfu: ComponentHealth;
  };
}

export interface StatsResponse {
  active_streams: number;
  active_participants: number;
  uptime_seconds: number;
}

export type MediaType = 'audio' | 'video' | 'screen';
export type StreamStatus = 'active' | 'ended';
export type ParticipantRole = 'host' | 'viewer';

export interface StreamDetails {
  stream_id: string;
  room_id: string;
  host: string;
  media_type: MediaType;
  title: string | null;
  status: StreamStatus;
  participant_count: number;
  started_at: string;
  ended_at: string | null;
}

export interface StreamList {
  streams: StreamDetails[];
}

export interface Participant {
  id: string;
  user_id: string;
  role: ParticipantRole;
  joined_at: string;
}

export interface ParticipantList {
  participants: Participant[];
}

export interface OkResponse {
  ok: true;
}

export type RecordingStatus =
  | 'recording'
  | 'paused'
  | 'processing'
  | 'ready'
  | 'failed'
  | 'deleted';

export interface Recording {
  id: string;
  stream_id: string;
  host_user_id: string;
  media_type: string;
  title: string | null;
  status: RecordingStatus;
  duration_ms: number | null;
  size_bytes: number | null;
  playback_url: string | null;
  /** The MP4 copy, which more browsers can play than the original. Absent until it is made. */
  mp4_url?: string | null;
  mxc_url: string | null;
  /** The stream was end-to-end encrypted, so the files show nothing here. */
  encrypted?: boolean;
  created_at: string;
  /**
   * Caption tracks by language (e.g. `{ en: “…/id.en.vtt” }`), following the
   * `mp4_url` gating pattern: a URL is listed only when its track is served.
   * Absent on older servers. Contract with the platform slice (captions P1).
   */
  caption_urls?: Record<string, string> | null;
  /**
   * Caption job state from the server (`none` = consent off or never run).
   * When absent the dashboard derives it from `caption_urls` + `status`.
   */
  caption_status?: 'none' | 'processing' | 'ready' | 'failed' | null;
  /** Why the caption job failed. */
  caption_error?: string | null;
  /** Translatable per-recording summary; null when none was generated yet. */
  summary?: string | null;
}

export interface RecordingListResponse {
  recordings: Recording[];
}

export interface CleanupResponse {
  deleted: number;
  retention_days: number;
}

export interface ErrorResponse {
  error: string;
  message: string;
  retry_after_ms: number | null;
  /** Refused ad uploads only (`MM_AD_UPLOAD_REJECTED`): the conversion error code and its hint. */
  code?: string;
  hint?: string;
}

// ---------------------------------------------------------------------------
// Moderation (Operator Console — E3)
// ---------------------------------------------------------------------------

export type ModerationSource = 'matrix' | 'mm';

export type ModerationTargetType =
  | 'event'
  | 'room'
  | 'user'
  | 'stream'
  | 'recording';

export type ModerationReportStatus = 'open' | 'actioned' | 'dismissed';

export type ModerationActionType =
  | 'force_stop_stream'
  | 'hide_recording'
  | 'unhide_recording'
  | 'delete_recording'
  | 'delete_message'
  | 'lock_files'
  | 'unlock_files'
  | 'block_channel'
  | 'unblock_channel'
  | 'close_channel'
  | 'lock_channel_files'
  | 'suspend_user'
  | 'unsuspend_user'
  | 'lock_user_files'
  | 'deactivate_user';

export interface ModerationReport {
  id: string;
  source: ModerationSource;
  target_type: ModerationTargetType;
  target_id: string;
  room_id?: string | null;
  reported_user_id?: string | null;
  reporter_id?: string | null;
  reason: string;
  details?: string | null;
  status: ModerationReportStatus;
  created_at: string;
  resolved_by?: string | null;
  resolved_at?: string | null;
  /** About the safety of a child: open ones come first. */
  child_safety: boolean;
}

export interface ModerationAction {
  id: string;
  report_id?: string | null;
  action_type: ModerationActionType;
  target_type: ModerationTargetType;
  target_id: string;
  operator_id: string;
  reason: string;
  metadata: Record<string, unknown>;
  created_at: string;
}

export interface ModerationReportListResponse {
  reports: ModerationReport[];
}

export interface ModerationReportDetailResponse {
  report: ModerationReport;
  actions: ModerationAction[];
}

/** A file that came with a reported message. */
export interface ReportedFile {
  uri: string;
  name?: string | null;
  media_type?: string | null;
  size?: number | null;
  /** Known only for files of this server. */
  uploaded_by?: string | null;
  state: 'open' | 'locked' | 'protected' | 'not_here' | 'unknown';
}

/** What a reported message says, and whether it can be deleted from here. */
export interface ReportedContent {
  state: 'shown' | 'encrypted' | 'deleted' | 'unknown';
  kind: string | null;
  /** As it was written, then as it was changed. Of each, every text that some app shows. */
  versions: string[][];
  /** Versions that are not in the list. */
  more_versions: number;
  /** There may be changes of it that the server did not find. */
  maybe_more: boolean;
  files: ReportedFile[];
  more_files: number;
  /** Files whose address cannot be read. They cannot be locked from here. */
  odd_files: number;
  can_delete: boolean;
  why_not: string | null;
}

/** What a reported channel is, and whether something can be done about it. */
export interface ReportedChannel {
  /** `closing`: the Matrix server has begun, and not everybody is out yet. */
  state: 'open' | 'blocked' | 'closing' | 'closed' | 'unknown';
  name: string | null;
  topic: string | null;
  creator: string | null;
  /** Everybody in it, and those of this server. */
  people: number | null;
  people_here: number | null;
  public: boolean | null;
  encrypted: boolean | null;
  /** Running now. */
  broadcasts: number;
  recordings: number;
  /** Who pays for this channel, or has a free tier of it. */
  subscribers: number;
  /** Subscriptions to a blocked channel that could not be stopped yet. */
  renewing: number;
  /** Why the Matrix server says nothing about it. It can be blocked all the same. */
  silent: string | null;
  can_act: boolean;
  why_not: string | null;
}

/** An action took effect. `note`: what the moderator should know about it. */
export interface ModerationActionResponse extends OkResponse {
  note?: string;
}

export interface ModerationSyncResponse {
  ok: true;
  inserted: number;
}

export interface ModerationActionListResponse {
  actions: ModerationAction[];
}

/** Body for POST /moderation/actions. */
export interface ApplyModerationActionBody {
  action_type: ModerationActionType;
  target_type: ModerationTargetType;
  target_id: string;
  report_id?: string;
  reason: string;
}

// ---------------------------------------------------------------------------
// Subscription / Content Gate types (Phase 7c)
// ---------------------------------------------------------------------------

export type SubscriptionStatus = 'active' | 'past_due' | 'cancelled' | 'trialing';

export interface SubscriptionInfo {
  id: string;
  subscriber_user_id: string;
  creator_user_id: string;
  tier_name: string;
  tier_level: number;
  status: SubscriptionStatus;
  price_cents: number;
  currency: string;
  current_period_end: string;
  created_at: string;
  /** Per-user payments-sandbox marker (V047), set at write time. Optional: older servers omit it. */
  is_mock?: boolean;
}

export interface SubscriptionListResponse {
  subscriptions: SubscriptionInfo[];
}

export interface ContentGateInfo {
  id: string;
  content_type: string;
  content_id: string;
  creator_user_id: string;
  required_tier_name: string;
  required_tier_level: number;
  preview_seconds: number;
  created_at: string;
}

export interface ContentGateListResponse {
  content_gates: ContentGateInfo[];
}

// ---------------------------------------------------------------------------
// Advertising (Phase 9)
// ---------------------------------------------------------------------------

export interface AdCreativeInfo {
  id: string;
  owner_type: string;
  owner_id: string;
  title: string;
  placement: string;
  /** A draft carries a placeholder here; show `media.vp8.duration_ms` instead. */
  duration_secs: number;
  status: AdStatus;
  cdn_url: string | null;
  click_through_url: string | null;
  mime_type: string;
  file_size_bytes: number;
  categories: string[];
  created_at: string;
  updated_at: string;
  /** Public URL of the live WebRTC rendition; absent or null until one is published. */
  preview_url?: string | null;
  media?: AdMediaSummary | null;
}

/**
 * Operator information from the admin routes only (the creator routes carry none): how long ago a
 * conversion worker last reported. `-1` means no worker has ever reported.
 */
export interface AdWorkerStatus {
  heartbeat_age_secs: number;
}

export interface AdListResponse {
  ads: AdCreativeInfo[];
  worker?: AdWorkerStatus;
}

/** `listAdsWithWorker`: the ads, and the worker's status (null when the response carries none). */
export interface AdListResult {
  ads: AdCreativeInfo[];
  worker: AdWorkerStatus | null;
}

export interface CreateAdRequest {
  title: string;
  placement: string;
  click_through_url?: string;
  categories?: string[];
}

export interface UpdateAdRequest {
  title?: string;
  placement?: string;
  status?: string;
  /** An `https` link; an empty text removes the stored one, leaving the field out keeps it. */
  click_through_url?: string;
  categories?: string[];
}

export interface AdStatsResponse {
  ad_id: string;
  total_impressions: number;
  completions: number;
  skips: number;
  clicks: number;
  completion_rate: number;
  ctr: number;
}

export interface AdAnalyticsResponse {
  total_ads: number;
  total_impressions: number;
  total_completions: number;
  total_skips: number;
  total_clicks: number;
  completion_rate: number;
  ctr: number;
}

export type AdStatus = 'draft' | 'processing' | 'ready' | 'failed' | 'paused' | 'deleted';

/** A failed job's error. `code` is one of {@link AdConversionErrorCode}; unknown ones still display. */
export interface AdConversionError {
  code: string;
  message: string;
  hint: string;
  retryable: boolean;
}

/** The stable conversion error codes of `mm_ads::conversion::ErrorCode` (never renamed). */
export type AdConversionErrorCode =
  | 'too_large'
  | 'unsupported_container'
  | 'storage_full'
  | 'no_video_stream'
  | 'unsupported_codec'
  | 'resolution_too_high'
  | 'resolution_too_low'
  | 'too_short'
  | 'too_long'
  | 'unsupported_frame_rate'
  | 'corrupt_media'
  | 'encode_failed'
  | 'encode_timeout'
  | 'conformance_failed'
  | 'attempts_exhausted'
  | 'cancelled';

/**
 * `error` codes the ad upload, conversion and retry endpoints answer with; they arrive as
 * `AdminApiError.code`. A refused file is `MM_AD_UPLOAD_REJECTED` (413, 415 or 507) and also
 * carries a conversion `code` and a `hint`.
 */
export type AdApiErrorCode =
  | 'MM_AD_UPLOAD_REJECTED'
  | 'MM_AD_CONFLICT'
  | 'MM_RATE_LIMITED'
  | 'MM_AD_UPLOAD_TIMEOUT'
  | 'MM_FEATURE_DISABLED'
  | 'MM_FORBIDDEN'
  | 'MM_INVALID_REQUEST'
  | 'MM_NOT_FOUND'
  | 'MM_INTERNAL';

export interface AdJobView {
  id: string;
  state: 'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled' | 'superseded';
  stage: string | null;
  progress_pct: number;
  attempt: number;
  max_attempts: number;
  error: AdConversionError | null;
  warnings: string[];
  created_at: string;
  finished_at: string | null;
}

export interface AdRenditionView {
  kind: string;
  rel_path: string;
  /** Present on GET /ads/{id}/conversion: the public URL. */
  url?: string;
  bytes: number;
  duration_ms: number;
  width: number;
  height: number;
  fps_num: number;
  fps_den: number;
  max_kf_gap_ms: number;
  first_kf_bytes: number;
  integrated_lufs: number | null;
}

export interface AdMediaSummary {
  /** The newest job, whatever its state. Its `warnings` are that attempt's, not the live media's. */
  job: AdJobView | null;
  vp8: AdRenditionView | null;
  /** The warnings of the media that is live now; unchanged while a newer upload converts or fails. */
  media_warnings: string[];
}

export interface AdConversionView {
  creative_id: string;
  creative_status: AdStatus;
  job: AdJobView | null;
  renditions: AdRenditionView[];
  warnings: string[];
  /** Admin route only. */
  worker?: AdWorkerStatus;
}

export interface AdUploadAccepted {
  job_id: string;
  state: string;
  creative_status: AdStatus;
  duplicate: boolean;
}

/** PUT /ads/{id}: `status` is where a resume landed, which is not `ready` for an ad with no media. */
export interface AdUpdateResponse extends OkResponse {
  status?: AdStatus;
}

// ---------------------------------------------------------------------------
// Auth / Login (Phase 10 — Matrix-based login)
// ---------------------------------------------------------------------------

export interface AuthInfoResponse {
  homeserver_url: string;
  server_name: string;
}

export interface LoginResponse {
  token: string;
  role: 'admin' | 'demo';
  user_id: string;
}

// ---------------------------------------------------------------------------
// Donations (Phase 7d)
// ---------------------------------------------------------------------------

export interface DonationInfo {
  id: string;
  donor_user_id: string;
  creator_user_id: string;
  stream_id: string | null;
  amount_cents: number;
  currency: string;
  message: string | null;
  tier: string;
  status: string; // pending, succeeded, failed, refunded
  provider: string; // stripe, lightning
  created_at: string;
  /** Per-user payments-sandbox marker (V047), set at write time. Optional: older servers omit it. */
  is_mock?: boolean;
}

// ---------------------------------------------------------------------------
// Payments sandbox allowlist (V047 — dashboard "fake payment allow")
// ---------------------------------------------------------------------------

/** One row of GET /_mm/admin/v1/payments-mock/users. Absent row = real provider (fail closed). */
export interface MockUser {
  user_id: string;
  enabled: boolean;
  auto_settle: boolean;
  updated_by: string | null;
  updated_at: string;
}

export interface MockUsersResponse {
  users: MockUser[];
}

export interface DonationListResponse {
  donations: DonationInfo[];
}

// ---------------------------------------------------------------------------
// Creators (Phase 7d)
// ---------------------------------------------------------------------------

export interface CreatorProfile {
  user_id: string;
  stripe_account_id: string | null;
  /** How the creator's Stripe account is connected; null when not connected. */
  stripe_connect_mode: 'direct' | 'destination' | null;
  onboarding_complete: boolean;
  platform_fee_pct: number;
  display_name: string | null;
  created_at: string;
}

export interface CreatorListResponse {
  creators: CreatorProfile[];
}

// ---------------------------------------------------------------------------
// System Health (unified health endpoint)
// ---------------------------------------------------------------------------

/** One mm-core dependency probe in GET /system-health (`components.database|homeserver|sfu`). */
export interface SystemHealthProbe {
  status: 'ok' | 'error';
  latency_ms: number;
}

/**
 * GET /system-health -- mirrors `system_health` in crates/mm-api/src/admin.rs.
 * `switch` is null when mm-switch is not configured; `pg_pool` is null when no
 * Postgres pool is configured. `switch.error` is the raw probe error and is
 * present only when `status` is "error". There is no disk or sources/viewers
 * data here (the Broadcast servers page has the latter).
 */
export interface SystemHealthResponse {
  status: 'ok' | 'degraded';
  version: string;
  uptime_seconds: number;
  components: {
    database: SystemHealthProbe;
    homeserver: SystemHealthProbe;
    sfu: SystemHealthProbe;
    switch: { status: 'ok' | 'degraded' | 'error'; error?: string } | null;
    pg_pool: { size: number; idle: number } | null;
  };
}

// ---------------------------------------------------------------------------
// Dashboard settings (/_mm/admin/v1/settings*)
// ---------------------------------------------------------------------------

export type SettingGroup =
  | 'general' | 'network' | 'streaming' | 'storage'
  | 'monetization' | 'captions' | 'advertising' | 'federation' | 'fleet' | 'security';

export type ApplyClass =
  | { kind: 'live' }
  | { kind: 'restart' }
  | { kind: 'bootstrap'; reason: string }
  | { kind: 'host_coupled'; service: string };

export type ValueKind =
  | { type: 'bool' }
  | { type: 'int'; min: number; max: number }
  | { type: 'opt_int'; min: number; max: number }
  | { type: 'float'; min: number; max: number }
  | { type: 'text' }
  | { type: 'opt_text' }
  | { type: 'url' }
  | { type: 'opt_url' }
  | { type: 'list' }
  | { type: 'choice'; options: string[] };

export interface SettingSchema {
  key: string;
  group: SettingGroup;
  kind: ValueKind;
  class: ApplyClass;
  secret: boolean;
  env: string | null;
  description: string;
}

export type SettingSource = 'default' | 'file' | 'env' | 'database';
export type SettingValue = boolean | number | string | string[] | null;

export interface SettingValueView {
  /** Absent for secrets; the string "hidden" for the demo role. */
  value?: SettingValue;
  /** Secrets only. */
  is_set?: boolean;
  source: SettingSource;
  env_shadowed: boolean;
  pending: boolean;
  updated_at: string | null;
  updated_by: string | null;
  /** Set when a file/env value fails this setting's validation; `value` is
   *  then withheld (it may carry credentials) and this says why. */
  problem?: string;
}

export interface SettingsProblem {
  key: string;
  reason: string;
}

export interface SettingsState {
  schema: SettingSchema[];
  values: Record<string, SettingValueView>;
  safe_mode: boolean;
  /** Safe mode forced by MM_SETTINGS_SAFE_MODE: a restart would still ignore the saved
   *  settings, so the server refuses "Apply & restart". False in automatic safe mode. */
  break_glass: boolean;
  safe_mode_reason: string | null;
  loaded_rev: number;
  current_rev: number;
  pending_restart: string[];
  encryption_key_configured: boolean;
  rows_on_previous_key: number;
  secret_problems: SettingsProblem[];
  /** The last live reload on this instance was rejected (key names and reasons). */
  live_reload_error: string | null;
  demo: boolean;
}

export interface SettingsPatchBody {
  changes: Record<string, SettingValue>;
  expected_rev: number;
  confirm_lockout?: boolean;
}

export interface SettingsApplyResponse {
  restarting_in_secs: number | null;
}

export interface SettingsAuditEntry {
  id: number;
  key: string;
  action: 'import' | 'set' | 'restart_requested' | 'reencrypt';
  old_value: SettingValue;
  new_value: SettingValue;
  secret_changed: boolean;
  actor: string;
  rev: number;
  at: string;
}

export type ConnectionCheck = 's3' | 'stripe' | 'lnbits' | 'livekit' | 'homeserver';

export interface ConnectionCheckResult {
  ok: boolean;
  detail: string;
}

export interface SettingsErrorBody extends ErrorResponse {
  problems?: SettingsProblem[];
  current?: SettingsState;
}

// ---------------------------------------------------------------------------
// Broadcast servers (GET /broadcast-servers)
// ---------------------------------------------------------------------------

export type BroadcastServerKind = 'mm-switch' | 'livekit' | 'livekit-egress' | 'coturn';
export type BroadcastServerStatus = 'ok' | 'degraded' | 'unreachable' | 'not_configured' | 'not_monitored';

export type BroadcastServerDetail =
  | { sources: number; viewers: number; recorders: Record<string, number> }
  /** participants is null only when LiveKit or the stream listing failed; rooms_unavailable counts room lookups that failed (a room LiveKit does not know answers an empty list: 0, not unavailable). */
  | { participants: number | null; rooms_unavailable: number }
  /** Open fallback recordings in mm-core's records (LiveKit is not asked); null when the stream listing or a recordings read failed. */
  | { active: number | null }
  | { urls_configured: number };

export interface BroadcastServerView {
  kind: BroadcastServerKind;
  role: string;
  /** This and every field below are null for the demo role. */
  status: BroadcastServerStatus | null;
  last_ok_at: string | null;
  consecutive_failures: number | null;
  latency_ms: number | null;
  last_error: string | null;
  detail: BroadcastServerDetail | null;
}

export type BroadcastWarning = 'switch_source_missing' | 'recording_fallback';
export type BroadcastRecordingPath = 'switch' | 'egress' | 'none' | 'unknown';

export interface BroadcastRowView {
  stream_id: string;
  title: string | null;
  host: string;
  started_at: string;
  switch_source: boolean | null;
  switch_viewers: number | null;
  livekit_participants: number | null;
  recording: { path: BroadcastRecordingPath; state: string | null };
  warnings: BroadcastWarning[];
}

export interface BroadcastCapacityView {
  viewers: number | null;
  sources: number | null;
  recorders: Record<string, number>;
  /** null = not measured. */
  estimate: number | null;
  over: boolean;
}

export interface BroadcastServersView {
  demo: boolean;
  collected_at: string | null;
  collector_interval_secs: number;
  servers: BroadcastServerView[];
  capacity: BroadcastCapacityView | null;
  broadcasts: BroadcastRowView[];
  broadcasts_error: string | null;
  truncated: boolean;
}

// ---------------------------------------------------------------------------
// Fleet providers (GPU provider tool)
//
// Mirrors what crates/mm-api/src/admin_fleet_providers.rs serialises; field names stay
// snake_case like the server JSON. Reads are shaped by role: the demo role gets structure
// and verdicts only (see FleetProviderView.account_display / credential / status).
// ---------------------------------------------------------------------------

export type FleetProviderKind = 'scaleway' | 'runpod' | 'akamai' | 'ovh' | 'gcp' | 'vast' | 'hetzner';
/** A provider's job: `transcode` (GPU work) or `relay` (fan-out capacity). Mirrors the server's `purpose`. */
export type FleetProviderPurpose = 'transcode' | 'relay';
export type FleetRegion = 'eu' | 'us' | 'asia';
export type FleetRole = 'fanout' | 'edge' | 'transcode';
export type FleetProviderStatusState =
  | 'ok'
  | 'needs_you'
  | 'waiting_for_token'
  | 'endpoint_mismatch'
  | 'unknown';
export type FleetBenchState = 'not_required' | 'pending' | 'passed' | 'failed';
export type FleetStockLevel = 'available' | 'scarce' | 'shortage' | 'unknown';
export type FleetRequestKind = 'test_connection' | 'test_boot' | 'catalog';
/**
 * What a finished catalog read carries in `FleetRequestView.result`: the provider's live
 * zone and GPU size ids for the zone/size dropdowns, or `error` when the token (or the
 * read) failed — the message the dropdowns show. Either shape may be missing while the
 * read is still queued.
 */
export interface FleetCatalogResult {
  zones?: string[];
  sizes?: string[];
  error?: string;
}
export type FleetRequestState = 'queued' | 'running' | 'done' | 'failed' | 'expired';
export type FleetPurpose = 'broadcast' | 'test_boot';

/**
 * `error` codes the fleet-provider endpoints answer with; they arrive as
 * `AdminApiError.code`. The two 409s on the credential PUT mean "reload and enter the token
 * again": the runner's key moved, or the runner is not reporting (so nothing could open it).
 */
export type FleetErrorCode =
  | 'MM_FLEET_RUNNER_KEY_CHANGED'
  | 'MM_FLEET_RUNNER_NOT_REPORTING'
  | 'MM_FLEET_PROVIDER_IN_USE'
  | 'MM_FLEET_REQUEST_PENDING'
  | 'MM_FLEET_OFF'
  | 'MM_FLEET_PROVIDER_NOT_VERIFIED'
  | 'MM_FLEET_TEST_BOOT_RUNNING'
  | 'MM_FLEET_TEST_BOOT_LIMIT'
  | 'MM_FLEET_GPU_CAP'
  | 'MM_FLEET_ALREADY_RELEASED'
  | 'MM_INVALID_REQUEST'
  | 'MM_NOT_FOUND';

export interface FleetZone {
  zone: string;
  region: FleetRegion;
  /** Failover order within the provider. Always present in a response; omit it when sending. */
  position?: number;
  /** Role -> the provider's size name for it, e.g. `{ transcode: 'L4-1-24G' }`. */
  sizes: Record<string, string>;
}

/**
 * The runner's last verdict for a provider. `null` on the provider while the runner is not
 * reporting or has not checked yet. For the demo role `key_scope`, `balance_minor` and
 * `last_error` are null and `quota` / `stock` / `prices` are empty objects (never null);
 * `state`, `checked_at` and the error kind/time stay.
 */
export interface FleetProviderStatus {
  provider_id: string;
  checked_at: string;
  state: FleetProviderStatusState;
  key_scope: string | null;
  /** Zone -> running instances (null = not counted) against the provider's cap. */
  quota: Record<string, { used: number | null; limit: number }>;
  /** Zone -> size -> stock signal. */
  stock: Record<string, Record<string, FleetStockLevel>>;
  /** Size -> price. */
  prices: Record<string, number>;
  balance_minor: number | null;
  last_error: string | null;
  last_error_kind: string | null;
  last_error_at: string | null;
}

/** Who sealed the stored token, and to which runner key. Never the token. */
export interface FleetCredentialSummary {
  key_id: string;
  entered_by: string;
  entered_at: string;
}

export interface FleetProviderView {
  id: string;
  label: string;
  kind: FleetProviderKind;
  purpose: FleetProviderPurpose;
  enabled: boolean;
  priority: number;
  endpoint_display: string;
  /** Null for the demo role. */
  account_display: string | null;
  image: string;
  gpu_image: string;
  transcode_image: string | null;
  max_gpu_nodes: number;
  bench_state: FleetBenchState;
  bench_note: string | null;
  billing_clock: 'minute' | 'hour';
  prepaid: boolean;
  terraform_module: string | null;
  default_endpoint: string | null;
  zones: FleetZone[];
  /** What this provider bills in, e.g. `EUR`; prices in `status.prices` are in it. */
  currency: string;
  /** Null for the demo role; use `credential_set` for "is a token stored". */
  credential: FleetCredentialSummary | null;
  /** Always present, whatever the role. */
  credential_set: boolean;
  /** Null while the runner is not reporting, or before its first check. */
  status: FleetProviderStatus | null;
  updated_at: string;
}

/**
 * The runner as the page may show it. Not fresh (`reporting: false`): `heartbeat_at` and
 * `version` stay when a row exists, everything else is null.
 */
export interface FleetRunnerView {
  reporting: boolean;
  heartbeat_at: string | null;
  version: string | null;
  key_fingerprint: string | null;
  public_key_hex: string | null;
  fleet_mode_seen: string | null;
  rented_nodes: number | null;
  /** The fleet's default placement region (`fleet.default_region`). */
  default_region: string | null;
  /** How the runner creates `transcode` / `fanout` servers: `api` or `terraform` (`fleet.create_backend_*`). */
  create_backend_transcode: string | null;
  create_backend_fanout: string | null;
}

export interface FleetProvidersResponse {
  demo: boolean;
  runner: FleetRunnerView;
  providers: FleetProviderView[];
}

export interface FleetProviderInput {
  label: string;
  kind: FleetProviderKind;
  purpose: FleetProviderPurpose;
  enabled: boolean;
  endpoint_display: string;
  account_display: string | null;
  image: string;
  gpu_image: string;
  transcode_image: string | null;
  max_gpu_nodes: number;
  zones: FleetZone[];
}

/** The sealed token as the credential PUT takes it: ciphertext only, hex-encoded. */
export interface FleetCredentialBody {
  key_id: string;
  enc: string;
  ciphertext: string;
}

/** One queued or finished operator request (`GET .../broadcast-servers/requests/{id}`). */
export interface FleetRequestView {
  id: string;
  kind: FleetRequestKind;
  provider_id: string;
  zone: string | null;
  role: FleetRole | null;
  reason: string | null;
  requested_by: string;
  requested_at: string;
  expires_at: string;
  claimed_at: string | null;
  finished_at: string | null;
  state: FleetRequestState;
  /** What the request was created with; its shape depends on `kind`. */
  params: Record<string, unknown>;
  result: unknown | null;
}

/** What the operator sends to start a test boot. `confirmation` must be exactly "test boot". */
export interface FleetTestBootBody {
  zone: string;
  reason: string;
  confirmation: string;
}

/** A rented GPU server not yet gone (`GET …/broadcast-servers/gpu-nodes`). Demo: no `created_by`, `boot_report`, `broadcast_id`. */
export interface FleetGpuNodeView {
  id: string;
  provider_id: string | null;
  provider_label: string | null;
  kind: string | null;
  zone: string | null;
  size: string | null;
  purpose: FleetPurpose;
  broadcast_id: string | null;
  state: string;
  created_by: string | null;
  billing_started_at: string | null;
  destroy_deadline: string | null;
  price_per_hour: number | null;
  currency: string | null;
  est_cost: number | null;
  request_id: string | null;
  boot_report: unknown | null;
}

export interface FleetGpuNodesResponse {
  demo: boolean;
  nodes: FleetGpuNodeView[];
  test_boots: { per_day: number; used_today: number; left_today: number };
  max_gpu_nodes: number;
  transcode_software_configured: boolean;
}

/** A test-boot request's `result`, merged as it runs (phase…) and when it ends (nvenc…). */
export interface FleetTestBootResult {
  phase?: string;
  node_id?: string;
  provider_id?: string;
  zone?: string;
  size?: string;
  create_secs?: number;
  teardown_reason?: string;
  nvenc?: 'ok' | 'fail' | 'no_report';
  gpu?: string | null;
  nvenc_error?: string | null;
  boot_secs?: number | null;
  billed_minutes?: number | null;
  price_per_hour?: number | null;
  currency?: string | null;
  est_cost?: number | null;
  confirmed_absent?: boolean;
  error?: string | null;
  released_by?: string;
  released_reason?: string;
}

/** A manually rented fan-out relay (`GET …/broadcast-servers/leases`). Demo: masked `node_id`, no cost figures. */
export interface LeaseView {
  node_id: string;
  provider_label: string | null;
  kind: string | null;
  region: string | null;
  state: string;
  viewers_current: number;
  viewer_capacity: number | null;
  started_at: string | null;
  cost_to_date_minor: number | null;
  currency: string | null;
  unfunded_share_pct: number | null;
  draining_overdue: boolean;
}

/** What the operator sends to rent relays. `confirmation` must be exactly "rent relay". */
export interface CreateLeaseBody {
  request_id: string;
  region: string;
  provider_id: string | null;
  count: number;
  duration_hint_secs: number;
  confirmation: string;
}

/** `POST …/broadcast-servers/leases` answers 202 new, 200 on an idempotent replay. */
export interface CreateLeaseResponse {
  node_ids: string[];
}

/** Where a streamer's account stands; `unknown` = the account could not be priced. */
export type AccountStanding = 'served' | 'in_allowance' | 'allowance_ended' | 'unknown';

/** A streamer's prepaid account (`GET …/streamer-accounts`). Amounts are minor units. */
export interface StreamerAccount {
  user_id: string;
  currency: string;
  /** The position (ledger less what is owed and accruing): "the balance". The ledger figure, or 0, when `standing` is `unknown`. */
  balance_minor: number;
  ledger_minor: number;
  unbilled_minor: number;
  accruing_minor: number;
  burn_minor_per_hour: number;
  minutes_left: number | null;
  keep_active: boolean;
  /** This account's own allowance below zero; null = the server-wide setting. */
  minus_allowance_minor: number | null;
  /** How far below zero the account may go; null = no limit. */
  effective_allowance_minor: number | null;
  standing: AccountStanding;
  can_go_live: boolean;
  /** False: the credit rules are not in force; `standing` and `can_go_live` say what they would decide. */
  enforced: boolean;
  live_streams: number;
  updated_at: string;
}

/** One ledger entry of a streamer account. */
export interface AccountEntry {
  id: number;
  kind: string;
  amount_minor: number;
  note: string | null;
  actor: string | null;
  broadcast_id: string | null;
  created_at: string;
}

/** `GET …/streamer-accounts/{user_id}`: the account and its newest 50 entries, newest first. */
export interface StreamerAccountDetail {
  account: StreamerAccount;
  entries: AccountEntry[];
}

/** `POST …/streamer-accounts/{user_id}/entries`. The same `request_id` again moves nothing twice. */
export interface AccountEntryBody {
  kind: 'deposit' | 'adjustment';
  amount_minor: number;
  note: string;
  request_id: string;
}

/** `PATCH …/streamer-accounts/{user_id}`: absent = keep, `null` = clear. Unknown fields are refused. */
export interface AccountPatchBody {
  keep_active?: boolean;
  minus_allowance_minor?: number | null;
}
