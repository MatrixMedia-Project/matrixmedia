//! Process-wide collectors for call sites that cannot reach `AppState`.
//!
//! The rest of the metrics in [`crate::metrics::Metrics`] are owned by the API's
//! application state and reached through `State<SharedState>`. That works for handlers,
//! but three of the sites this module instruments cannot get there:
//!
//! * the shared outbound HTTP client ([`crate::http`]) is a process-wide static,
//! * the `AuthUser` extractor is generic over the state type and deliberately ignores it,
//! * the background-task supervisor runs before any router exists,
//! * the internal webhook routes are built from the config handle alone.
//!
//! Rather than refactor state into all three, these collectors live here as statics and
//! are registered into whatever `Registry` a `Metrics` builds. Prometheus collectors are
//! `Arc`-backed and cheap to clone, and a `Registry` only rejects duplicates *within
//! itself*, so the same collector can be handed to several registries (as the tests do)
//! without conflict.
//!
//! **Cardinality is deliberately bounded.** Every label below takes values from a fixed,
//! small set: route labels come from the matched *path template* (`/streams/{id}`), never
//! the raw URI, and dependency/outcome/stage labels are `&'static str` chosen at the call
//! site. Nothing user-controlled ever becomes a label value.

use std::sync::LazyLock;

use prometheus::{
    CounterVec, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec,
    Registry, opts,
};

/// Buckets for inbound HTTP handler latency, in seconds.
///
/// Weighted toward the fast end: a healthy MM request is single-digit milliseconds, and
/// the interesting question is "how far into the tail did we go", not "was it 4s or 5s".
const HTTP_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Buckets for outbound-dependency latency, in seconds.
///
/// Runs further out than the inbound buckets: these calls cross the network, and the
/// point of the series is to catch a dependency sliding toward the 30s request timeout
/// enforced by [`crate::http::shared`].
const OUTBOUND_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Inbound HTTP latency, by matched route template, method and status class.
pub static HTTP_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "mm_http_request_duration_seconds",
            "Inbound HTTP request latency by matched route, method and status",
        )
        .buckets(HTTP_BUCKETS.to_vec()),
        &["route", "method", "status"],
    )
    .expect("mm_http_request_duration_seconds definition")
});

/// Invitations of the bot the homeserver refused because it takes no more for now (429).
pub static BOT_INVITES_REFUSED: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "mm_bot_invites_refused_total",
        "Invitations of the bot into a channel that the homeserver refused with 429",
    )
    .expect("mm_bot_invites_refused_total definition")
});

/// Outbound dependency latency, by dependency and outcome.
///
/// `dependency` is one of a fixed set (`synapse`, `mm_switch`, `lnbits`); `outcome` is
/// `ok` | `http_error` | `timeout` | `transport_error`.
pub static OUTBOUND_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "mm_outbound_request_duration_seconds",
            "Outbound dependency request latency by dependency and outcome",
        )
        .buckets(OUTBOUND_BUCKETS.to_vec()),
        &["dependency", "outcome"],
    )
    .expect("mm_outbound_request_duration_seconds definition")
});

/// Auth validations split by which stage settled the request.
///
/// `stage` is `jwt` (local HS256 verify, no network) or `matrix_bearer` (whoami against
/// Synapse). The existing `mm_auth_validations_total` counts both together, which hides
/// exactly the thing worth knowing: how much of MM's auth traffic Synapse is absorbing.
pub static AUTH_STAGE_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_auth_stage_total",
            "Auth validations by stage (jwt | matrix_bearer) and outcome"
        ),
        &["stage", "outcome"],
    )
    .expect("mm_auth_stage_total definition")
});

/// Whoami cache outcomes (`hit` | `miss`).
///
/// The hit ratio is the acceptance signal for the whoami cache: a low ratio means the
/// cache is not doing its job and Synapse is still absorbing MM's auth rate.
pub static WHOAMI_CACHE_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_whoami_cache_total",
            "Matrix whoami cache lookups by result (hit | miss)"
        ),
        &["result"],
    )
    .expect("mm_whoami_cache_total definition")
});

/// Unix timestamp of each supervised background task's last completed iteration.
///
/// A gauge of "when did this last make progress" rather than a liveness boolean: a task
/// that is *running* but wedged looks identical to a healthy one under a boolean, and
/// wedged is the failure mode that actually happens. Alert on `time() - heartbeat`.
pub static BACKGROUND_TASK_HEARTBEAT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_background_task_heartbeat_timestamp_seconds",
            "Unix timestamp of a background task's last completed iteration"
        ),
        &["task"],
    )
    .expect("mm_background_task_heartbeat_timestamp_seconds definition")
});

/// Times the supervisor restarted a background task (panic or unexpected return).
///
/// Before the supervisor existed a panicking task simply vanished and the server carried
/// on looking healthy. Any non-zero value here is a bug worth chasing.
pub static BACKGROUND_TASK_RESTARTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_background_task_restarts_total",
            "Background task restarts by task and reason (panic | returned)"
        ),
        &["task", "reason"],
    )
    .expect("mm_background_task_restarts_total definition")
});

/// LiveKit webhooks that passed verification, by event type.
///
/// `event` is the LiveKit event name for the known types and `unknown` for anything
/// else (see `mm_sfu::webhook::WebhookEventType::as_str`), so the set stays bounded.
/// mm-core only observes these events; the counter shows which ones production
/// LiveKit actually sends.
pub static SFU_WEBHOOK_EVENTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_sfu_webhook_events_total",
            "Verified LiveKit webhook events by event type"
        ),
        &["event"],
    )
    .expect("mm_sfu_webhook_events_total definition")
});

/// LiveKit webhook requests refused, by reason: `missing_auth` | `invalid_signature` |
/// `undecodable` | `not_configured`.
///
/// A steady `invalid_signature` rate after a deploy usually means LiveKit signs with a
/// different key than mm-core's `MM_SFU_LIVEKIT_API_KEY` (livekit.yaml `webhook.api_key`).
pub static SFU_WEBHOOK_REJECTED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_sfu_webhook_rejected_total",
            "LiveKit webhook requests rejected, by reason"
        ),
        &["reason"],
    )
    .expect("mm_sfu_webhook_rejected_total definition")
});

/// Ad switches that could not be sent to the node holding the viewer (FR-405).
///
/// Any non-zero value is an ad that was charged for, or nearly charged for, without
/// being shown — mm-switch no-ops for a viewer it does not know, so the failure is
/// otherwise invisible. `reason` distinguishes a viewer who has since moved to a
/// different node from one whose node is gone entirely.
pub static AD_SWITCH_AFFINITY_MISMATCH: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_ad_switch_affinity_mismatch_total",
            "Ad switches not routable to the viewer's own node (reason: moved | node_gone | unplaced)"
        ),
        &["reason"],
    )
    .expect("mm_ad_switch_affinity_mismatch_total definition")
});

// ---------------------------------------------------------------------------
// Broadcast fleet (WS-A Task 7).
//
// These live here rather than on `Metrics` because the fleet runner and the
// deadline sweeper are background tasks that never see `AppState`.
// ---------------------------------------------------------------------------

/// Fleet size by shape and lifecycle position.
///
/// `ownership` is on the gauge on purpose: it is the difference between "we have
/// eight machines" and "we are paying by the hour for eight machines". All three
/// labels come from fixed, small sets (see `mm_core::fleet`).
pub static FLEET_NODES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_fleet_nodes",
            "Fleet nodes by flavor, state and ownership"
        ),
        &["flavor", "state", "ownership"],
    )
    .expect("mm_fleet_nodes definition")
});

/// Time from writing a desired row to the node reporting healthy.
///
/// One of the four quantities the design leaves unmeasured, and the one the
/// planner most depends on: it is the window during which capacity is paid for
/// and unusable, and the reason the planner counts `Requested`/`Booting` nodes as
/// capacity rather than re-ordering them.
pub static FLEET_PROVISION_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "mm_fleet_provision_seconds",
            "Seconds from desired row to healthy, by flavor",
        )
        .buckets(vec![
            5.0, 10.0, 20.0, 30.0, 45.0, 60.0, 90.0, 120.0, 180.0, 300.0, 600.0,
        ]),
        &["flavor"],
    )
    .expect("mm_fleet_provision_seconds definition")
});

/// Machines found at a provider that mm-core did not know it owned.
///
/// **Not a capacity metric.** Any non-zero value means the primary bookkeeping
/// path failed and the cheap safety net caught a machine we were paying for
/// silently. Alerted on `> 0`, not on a rate (NFR-704).
pub static FLEET_ORPHANS_DESTROYED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_fleet_orphans_destroyed_total",
            "Unknown provider instances destroyed by the orphan sweeper, by provider"
        ),
        &["provider"],
    )
    .expect("mm_fleet_orphans_destroyed_total definition")
});

/// Nodes destroyed because their `destroy_deadline` passed.
///
/// Also not a capacity metric. The deadline is the backstop: a node should be
/// torn down when its broadcast ends, and reaching the deadline means that did
/// not happen. Alerted on `> 0` (NFR-704).
pub static FLEET_REAPER_DEADLINE_KILLS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_fleet_reaper_deadline_kills_total",
            "Nodes destroyed by deadline rather than by normal teardown, by flavor"
        ),
        &["flavor"],
    )
    .expect("mm_fleet_reaper_deadline_kills_total definition")
});

/// Seconds since the fleet runner last heartbeat; -1 when it never has. Set by mm-core from
/// the database, so it keeps reporting when the runner is down (spec D-C8).
pub static FLEET_RUNNER_HEARTBEAT_AGE: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_fleet_runner_heartbeat_age_seconds",
        "Seconds since the fleet runner last heartbeat; -1 when it never has",
    )
    .expect("mm_fleet_runner_heartbeat_age_seconds definition")
});

/// When the check for closed accounts last looked at everybody it should and could act on
/// what it found. It stands still while the homeserver does not answer, without an admin
/// token, while something could not be stopped or removed, and while there are more newly
/// closed accounts than one check may touch. Switched off, it moves on.
pub static CLOSED_ACCOUNTS_CHECKED_AT: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_closed_accounts_checked_timestamp_seconds",
        "Unix time of the last complete check for closed Matrix accounts; 0 before the first",
    )
    .expect("mm_closed_accounts_checked_timestamp_seconds definition")
});

/// Ad conversion (internal spec 2026-10-11, deviation 2): set by mm-core from the database every
/// 30 s, because mm-media-worker has no port. Jobs waiting, including those in retry backoff.
pub static AD_CONVERSION_QUEUED: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new("mm_ad_conversion_queued", "Ad conversion jobs waiting")
        .expect("mm_ad_conversion_queued definition")
});

pub static AD_CONVERSION_OLDEST_QUEUED_SECONDS: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new("mm_ad_conversion_oldest_queued_seconds", "Seconds the oldest waiting ad conversion has waited")
        .expect("mm_ad_conversion_oldest_queued_seconds definition")
});

pub static AD_CONVERSION_LONGEST_RUNNING_SECONDS: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new("mm_ad_conversion_longest_running_seconds", "Seconds the longest-running ad conversion attempt has run")
        .expect("mm_ad_conversion_longest_running_seconds definition")
});

/// Always 17 series, once the first sample is in: the 16 ad conversion error codes plus `unknown`
/// (a code outside that set). Each is set on every sample and the gauge is never reset, so a
/// code that stops failing reads 0 and a scrape never finds the family half-empty.
pub static AD_CONVERSION_FAILED_LAST_HOUR: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!("mm_ad_conversion_failed_last_hour", "Ad conversions that failed in the last hour, by error code"),
        &["error_code"],
    )
    .expect("mm_ad_conversion_failed_last_hour definition")
});

/// Seconds since mm-media-worker last reported; -1 when it never has.
pub static AD_WORKER_HEARTBEAT_AGE: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new("mm_ad_worker_heartbeat_age_seconds", "Seconds since mm-media-worker last reported; -1 when it never has")
        .expect("mm_ad_worker_heartbeat_age_seconds definition")
});

/// Rented machines not yet gone, any purpose. With a stale runner, nothing destroys them.
pub static FLEET_RENTED_NODES_LIVE: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_fleet_rented_nodes_live",
        "Rented fleet machines not yet gone",
    )
    .expect("mm_fleet_rented_nodes_live definition")
});

/// The largest overrun past a destroy deadline among the machines the runner made through a
/// provider API and has not closed out; 0 when none. The runner's sweep destroys these, so a
/// value that stays high means a destroy keeps failing, or the runner is down.
pub static FLEET_NODE_OVERRUN: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_fleet_node_overrun_seconds",
        "Largest overrun past destroy_deadline among API-made rented machines not yet gone",
    )
    .expect("mm_fleet_node_overrun_seconds definition")
});

/// Enabled GPU providers whose token was rejected or whose endpoint changed: only a human can
/// fix them.
pub static FLEET_PROVIDERS_NEED_ATTENTION: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_fleet_providers_need_attention",
        "Enabled GPU providers whose token or endpoint a human must fix",
    )
    .expect("mm_fleet_providers_need_attention definition")
});

/// Enabled GPU providers with a token that rental placement does not treat as verified (no
/// verdict, an unknown or waiting one, one that predates the token, or one older than the
/// freshness window), leaving out those already counted as needing a human and those whose
/// kind has no checks yet (they cannot be verified, and nothing is wrong with them).
pub static FLEET_PROVIDERS_UNVERIFIED: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "mm_fleet_providers_unverified",
        "Enabled GPU providers with a token and no verified check newer than it, not already needing a human, and whose kind has checks",
    )
    .expect("mm_fleet_providers_unverified definition")
});

/// Metered usage that has not been charged yet.
///
/// While billing is off (`reason="billing_disabled"`) it counts usage metered
/// without `billing_enabled`: usage that is never charged, because the tick that
/// turns billing on writes all of it off. It is not a bill waiting to be sent; it
/// is how much usage is being given away.
///
/// While billing is on (`reason="billing_enabled"`) it is the stall signal: a queue
/// that only grows means rating is behind or failing. Unlabelled by user
/// or broadcast — both are unbounded.
pub static BILLING_UNRATED_EVENTS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_billing_unrated_events",
            "Metered usage events not yet charged, by why they are waiting"
        ),
        &["reason"],
    )
    .expect("mm_billing_unrated_events definition")
});

/// Bytes of egress attributed to a broadcast and written as usage.
///
/// Counted in **bytes**, not the billed thousandths-of-a-gigabyte, so it stays
/// comparable with the provider's own egress figure — which is what FR-302's
/// overhead calibration needs, and what tells us whether the per-packet overhead
/// estimate is right.
///
/// Labelled by `node_kind` (`origin` | `fleet`) — **not** by node id. The first
/// version used `mm_node_id`, and fleet ids are `bc-{broadcast}-fanout-N`, so every
/// broadcast that ever used a fan-out node would have left a permanent series:
/// exactly the unbounded label FR-302c forbids. Per-node figures for calibrating
/// against one instance's invoice come from `mm_usage_events.mm_node_id`, where an
/// unbounded key costs nothing.
pub static EGRESS_METERED_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_egress_metered_bytes_total",
            "Egress bytes recorded as billable usage, by node kind (origin or fleet)"
        ),
        &["node_kind"],
    )
    .expect("mm_egress_metered_bytes_total definition")
});

/// Live broadcasts by demotion rung.
///
/// `which="target"` is what the ladder decided; `which="applied"` is what was done.
/// In the default observe-only mode every applied count is `healthy` and the target
/// counts are a **forecast** — what the credit rules would have done.
pub static BROADCAST_DEMOTION: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_broadcast_demotion",
            "Live broadcasts by demotion ladder rung, as decided (target) and as applied"
        ),
        &["which", "step"],
    )
    .expect("mm_broadcast_demotion definition")
});

/// Statements of reasons that were issued for an applied restriction and never
/// delivered to the broadcaster (CR-604).
///
/// A compliance debt, not a performance metric: restrictions imposed (the applied rung
/// went up) without the credit notice that announces them having been delivered first.
/// Lifts are never counted.
pub static DEMOTION_STATEMENTS_UNDELIVERED: LazyLock<prometheus::IntGauge> =
    LazyLock::new(|| {
        prometheus::IntGauge::new(
            "mm_demotion_statements_undelivered",
            "Statements of reasons for applied restrictions not yet delivered (CR-604)",
        )
        .expect("mm_demotion_statements_undelivered definition")
    });

/// Concurrent viewers by broadcaster tier.
///
/// **Deliberately NOT labelled by stream id**, which the plan asked for. A stream
/// id is user-generated and unbounded: every broadcast that has ever run would
/// leave a permanent time series behind, and a few thousand streams is enough to
/// make the whole endpoint the most expensive thing Prometheus scrapes. Per-stream
/// viewer counts already exist in `mm_stream_participants` and the operator
/// console reads them from there, which is also the only place they can be
/// queried after the retention window. `tier` is bounded and is what capacity
/// planning actually needs.
pub static BROADCAST_VIEWERS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_broadcast_viewers",
            "Concurrent WebRTC viewers by broadcaster tier"
        ),
        &["tier"],
    )
    .expect("mm_broadcast_viewers definition")
});

/// Broadcasts currently marked paused: the programme is held, so media from the source is
/// not forwarded (the publisher is gone or the host asked).
pub static STREAMS_PAUSED: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::with_opts(opts!("mm_streams_paused", "Broadcasts currently paused"))
        .expect("mm_streams_paused definition")
});

/// TVs that play a broadcast for somebody.
pub static TVS_PLAYING: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::with_opts(opts!("mm_tvs_playing", "TVs that play a broadcast for somebody"))
        .expect("mm_tvs_playing definition")
});

/// A person has approved a TV, or sent another broadcast to theirs.
pub static TV_APPROVALS_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::with_opts(opts!("mm_tv_approvals_total", "Broadcasts sent to a TV"))
        .expect("mm_tv_approvals_total definition")
});

/// A TV got nothing. `reason` is `stopped`, `no_access`, `ended`, `unsure` (it asks again) or
/// `rate_limited`.
pub static TV_REFUSALS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(opts!("mm_tv_refusals_total", "Refusals to TVs, by reason"), &["reason"])
        .expect("mm_tv_refusals_total definition")
});

/// TVs that were hung up on because their person may not watch any more, or because nobody has
/// approved them.
pub static TV_CUTOFFS_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::with_opts(opts!("mm_tv_cutoffs_total", "TVs cut off by the check of who may watch"))
        .expect("mm_tv_cutoffs_total definition")
});

/// Pauses begun, by cause. `reason` is `host` (the broadcaster asked) or
/// `publisher_gone` (the feed dropped).
pub static STREAM_PAUSES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!("mm_stream_pauses_total", "Broadcast pauses begun, by reason"),
        &["reason"],
    )
    .expect("mm_stream_pauses_total definition")
});

/// Go-lives the server refused, by reason. Today the only reason is `balance`: the credit
/// rules are in force and the host's account balance is below zero (402
/// `MM_BALANCE_TOO_LOW`). Each refusal also writes one log line; the edge's access log
/// keeps no status codes, so without these a refusal leaves no trace.
pub static GO_LIVE_REFUSALS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!("mm_go_live_refusals_total", "Go-lives refused by the server, by reason"),
        &["reason"],
    )
    .expect("mm_go_live_refusals_total definition")
});

/// How long a pause lasted, observed when it ends by a resume (the watcher clears the mark)
/// or by the pause limit (the sweep ends the stream). Ends by the host or the duration cap
/// are not observed. Label-free on purpose: the reason
/// already splits the counter, and a stream id would be unbounded.
pub static STREAM_PAUSE_SECONDS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::with_opts(
        HistogramOpts::new("mm_stream_pause_seconds", "Seconds a broadcast stayed paused, observed when a resume or the pause limit ends the pause")
            .buckets(vec![5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0]),
    )
    .expect("mm_stream_pause_seconds definition")
});

/// GPU-minutes metered, by who pays (GPU funding design §8). A float counter because a
/// sweep records thousandths of a minute.
pub static GPU_FUNDED_MINUTES: LazyLock<CounterVec> = LazyLock::new(|| {
    CounterVec::new(
        opts!("mm_gpu_funded_minutes_total", "GPU transcoder minutes metered, by payer"),
        &["payer"],
    )
    .expect("mm_gpu_funded_minutes_total definition")
});

/// Planner funding decisions (GPU funding design §8): one per live broadcast per tick, by
/// `FundingDecision::label` — an outcome (`order_wallet`, `keep`, …) or a not-funded reason.
pub static GPU_FUNDING_DECISIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_gpu_funding_decisions_total",
            "Planner funding decisions per tick, by outcome or not-funded reason"
        ),
        &["decision"],
    )
    .expect("mm_gpu_funding_decisions_total definition")
});

/// Transcode nodes not yet gone, by who pays. Republished with `mm_fleet_nodes` by
/// [`publish_fleet_nodes`].
pub static GPU_TRANSCODERS_LIVE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!("mm_gpu_transcoders_live", "Transcode nodes not gone, by payer"),
        &["payer"],
    )
    .expect("mm_gpu_transcoders_live definition")
});

/// Fan-out relay capacity, estimate vs. observed (§8.2 R6): what a node is sized to carry
/// (rent-time estimate, from the SKU's measured NIC where a provider exposes one, else the
/// configured guess), and what the census actually counts on it right now. Labelled by node
/// id: bounded cardinality, same reasoning as [`FLEET_NODES`] — a fan-out fleet is tens of
/// machines, not the unbounded set of broadcasts [`BROADCAST_VIEWERS`] deliberately avoids.
pub static RELAY_VIEWER_CAPACITY: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_relay_viewer_capacity",
            "Viewers a fan-out relay is sized to carry, by node"
        ),
        &["node"],
    )
    .expect("mm_relay_viewer_capacity definition")
});

/// The census's live count for the same node (§8.2 R6). Compared against
/// [`RELAY_VIEWER_CAPACITY`], this is the estimate-vs-observed pair the spec asks for.
pub static RELAY_VIEWERS_CURRENT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        opts!(
            "mm_relay_viewers_current",
            "Live viewers counted on a fan-out relay, by node"
        ),
        &["node"],
    )
    .expect("mm_relay_viewers_current definition")
});

/// Register every global collector into `registry`.
///
/// Called by [`crate::metrics::Metrics::new`] so the `/metrics` endpoint exposes these
/// alongside the state-owned metrics.
/// Client requests by app and version (ADR-0011 section 5.4, brief 2.5), from
/// the `X-MM-Client` header. `client` is one of the four known app ids,
/// `other` for a well-formed unknown id, or `unknown` for a missing or
/// malformed header; `version` is bounded by [`client_label`].
pub static CLIENT_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_client_requests_total",
            "Client API requests by X-MM-Client app id and version (unknown = no or malformed header)"
        ),
        &["client", "version"],
    )
    .expect("mm_client_requests_total definition")
});

/// Feed events the indexer saw from a sender that is neither the bot nor at
/// the room's `state_default` power (ADR-0011 section 4, rule 5), by outcome:
/// `logged` (mode `log`, indexed anyway), `dropped` (mode `enforce`) or
/// `unchecked` (the power levels could not be read).
pub static FEED_SENDER_CHECK: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        opts!(
            "mm_feed_sender_check_total",
            "Server-written feed events from unauthorised senders, by outcome"
        ),
        &["outcome"],
    )
    .expect("mm_feed_sender_check_total definition")
});

/// App ids `X-MM-Client` may carry (brief 2.5).
pub const KNOWN_CLIENT_IDS: [&str; 5] = [
    "matrixmedia-ios",
    "matrixmedia-android",
    "matrixmedia-fluffychat",
    "matrixmedia-web",
    "matrixmedia-tv",
];

/// Most distinct `(client, version)` pairs ever labelled; later new pairs are
/// counted under version `other`, so a stream of made-up versions cannot grow
/// the series without bound.
pub const MAX_CLIENT_VERSION_SERIES: usize = 200;

static CLIENT_SERIES_SEEN: LazyLock<std::sync::Mutex<std::collections::HashSet<(String, String)>>> =
    LazyLock::new(Default::default);

/// Longest version kept as a label value.
pub const MAX_CLIENT_VERSION_LEN: usize = 40;

/// Parse `X-MM-Client: <client-id>/<version> (<platform>; build <build>)` into
/// bounded `(client, version)` labels. Only the part before the first space is
/// used.
///
/// - No header, no `/`, or a malformed client id: `("unknown", "unknown")`,
///   the bucket for apps that have not updated.
/// - A well-formed id that is not one of [`KNOWN_CLIENT_IDS`]:
///   `("other", "other")`.
/// - A known id whose version does not parse (for example iOS's own fallback
///   `matrixmedia-ios/unknown`): `(id, "other")`, never `unknown`, since that
///   app has updated.
/// - Otherwise `(id, version)`. A version is 1 to 4 dot-separated numbers of
///   up to 6 digits, optionally followed by a suffix that starts with `-` or
///   `+` and uses `[A-Za-z0-9.+-]` (so `1.0.3+13` and `1.0.3-beta-2` parse),
///   at most [`MAX_CLIENT_VERSION_LEN`] characters in all.
pub fn parse_client_header(header: Option<&str>) -> (String, String) {
    let unknown = || ("unknown".to_string(), "unknown".to_string());
    let Some(h) = header else { return unknown() };
    let head = h.split_whitespace().next().unwrap_or("");
    let Some((id, version)) = head.split_once('/') else { return unknown() };
    let id_ok = !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !id_ok {
        return unknown();
    }
    if !KNOWN_CLIENT_IDS.contains(&id) {
        return ("other".to_string(), "other".to_string());
    }
    let version = if version_ok(version) { version } else { "other" };
    (id.to_string(), version.to_string())
}

fn version_ok(v: &str) -> bool {
    if v.is_empty() || v.len() > MAX_CLIENT_VERSION_LEN {
        return false;
    }
    let split = v.find(['-', '+']).unwrap_or(v.len());
    let (core, suffix) = v.split_at(split);
    let parts: Vec<&str> = core.split('.').collect();
    let core_ok = (1..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()));
    // `suffix` is empty or starts with `-` / `+`.
    let suffix_ok = suffix.is_empty()
        || (suffix.len() > 1
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-')));
    core_ok && suffix_ok
}

/// Count one client request from its `X-MM-Client` header value.
pub fn count_client_request(header: Option<&str>) {
    let (client, mut version) = parse_client_header(header);
    {
        let mut seen = CLIENT_SERIES_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let key = (client.clone(), version.clone());
        if !seen.contains(&key) {
            if seen.len() >= MAX_CLIENT_VERSION_SERIES {
                version = "other".to_string();
            } else {
                seen.insert(key);
            }
        }
    }
    CLIENT_REQUESTS.with_label_values(&[&client, &version]).inc();
}

pub fn register_all(registry: &Registry) -> prometheus::Result<()> {
    registry.register(Box::new(CLIENT_REQUESTS.clone()))?;
    registry.register(Box::new(BOT_INVITES_REFUSED.clone()))?;
    registry.register(Box::new(FEED_SENDER_CHECK.clone()))?;
    registry.register(Box::new(HTTP_REQUEST_DURATION.clone()))?;
    registry.register(Box::new(OUTBOUND_REQUEST_DURATION.clone()))?;
    registry.register(Box::new(AUTH_STAGE_TOTAL.clone()))?;
    registry.register(Box::new(WHOAMI_CACHE_TOTAL.clone()))?;
    registry.register(Box::new(BACKGROUND_TASK_HEARTBEAT.clone()))?;
    registry.register(Box::new(BACKGROUND_TASK_RESTARTS.clone()))?;
    registry.register(Box::new(SFU_WEBHOOK_EVENTS_TOTAL.clone()))?;
    registry.register(Box::new(SFU_WEBHOOK_REJECTED_TOTAL.clone()))?;
    registry.register(Box::new(AD_SWITCH_AFFINITY_MISMATCH.clone()))?;
    registry.register(Box::new(FLEET_NODES.clone()))?;
    registry.register(Box::new(FLEET_PROVISION_SECONDS.clone()))?;
    registry.register(Box::new(FLEET_ORPHANS_DESTROYED.clone()))?;
    registry.register(Box::new(FLEET_REAPER_DEADLINE_KILLS.clone()))?;
    registry.register(Box::new(FLEET_RUNNER_HEARTBEAT_AGE.clone()))?;
    registry.register(Box::new(CLOSED_ACCOUNTS_CHECKED_AT.clone()))?;
    registry.register(Box::new(AD_CONVERSION_QUEUED.clone()))?;
    registry.register(Box::new(AD_CONVERSION_OLDEST_QUEUED_SECONDS.clone()))?;
    registry.register(Box::new(AD_CONVERSION_LONGEST_RUNNING_SECONDS.clone()))?;
    registry.register(Box::new(AD_CONVERSION_FAILED_LAST_HOUR.clone()))?;
    registry.register(Box::new(AD_WORKER_HEARTBEAT_AGE.clone()))?;
    registry.register(Box::new(FLEET_RENTED_NODES_LIVE.clone()))?;
    registry.register(Box::new(FLEET_NODE_OVERRUN.clone()))?;
    registry.register(Box::new(FLEET_PROVIDERS_NEED_ATTENTION.clone()))?;
    registry.register(Box::new(FLEET_PROVIDERS_UNVERIFIED.clone()))?;
    registry.register(Box::new(BILLING_UNRATED_EVENTS.clone()))?;
    registry.register(Box::new(EGRESS_METERED_BYTES.clone()))?;
    registry.register(Box::new(GPU_FUNDED_MINUTES.clone()))?;
    registry.register(Box::new(GPU_FUNDING_DECISIONS.clone()))?;
    registry.register(Box::new(GPU_TRANSCODERS_LIVE.clone()))?;
    registry.register(Box::new(BROADCAST_DEMOTION.clone()))?;
    registry.register(Box::new(DEMOTION_STATEMENTS_UNDELIVERED.clone()))?;
    registry.register(Box::new(BROADCAST_VIEWERS.clone()))?;
    registry.register(Box::new(TVS_PLAYING.clone()))?;
    registry.register(Box::new(TV_APPROVALS_TOTAL.clone()))?;
    registry.register(Box::new(TV_REFUSALS_TOTAL.clone()))?;
    registry.register(Box::new(TV_CUTOFFS_TOTAL.clone()))?;
    registry.register(Box::new(STREAMS_PAUSED.clone()))?;
    registry.register(Box::new(STREAM_PAUSES_TOTAL.clone()))?;
    registry.register(Box::new(STREAM_PAUSE_SECONDS.clone()))?;
    registry.register(Box::new(GO_LIVE_REFUSALS_TOTAL.clone()))?;
    registry.register(Box::new(RELAY_VIEWER_CAPACITY.clone()))?;
    registry.register(Box::new(RELAY_VIEWERS_CURRENT.clone()))?;
    Ok(())
}

/// Republish `mm_fleet_nodes` from a complete observation of the fleet.
///
/// Resets first. A gauge vector keeps every label combination it has ever been
/// given, so without the reset the last node of a given shape leaves its count
/// frozen at 1 forever — and "one rented fan-out node exists" is exactly the
/// series an operator would trust when deciding whether we are still paying for
/// anything.
pub fn publish_fleet_nodes(nodes: &[crate::fleet::FleetNode]) {
    FLEET_NODES.reset();
    for n in nodes {
        FLEET_NODES
            .with_label_values(&[n.flavor.as_str(), n.state.as_str(), n.ownership.as_str()])
            .inc();
    }
    GPU_TRANSCODERS_LIVE.reset();
    for n in nodes.iter().filter(|n| {
        n.flavor == crate::fleet::NodeFlavor::Transcode && n.state != crate::fleet::NodeState::Gone
    }) {
        GPU_TRANSCODERS_LIVE
            .with_label_values(&[n.funding.as_str()])
            .inc();
    }
}

/// Republish the fan-out estimate-vs-observed pair (§8.2 R6) from a complete observation of
/// the fleet. Resets first, for the reason [`publish_fleet_nodes`] does: a decommissioned
/// relay's last values must not freeze its series rather than disappear from it.
///
/// Every node publishes both series, not only fan-outs: a transcoder's `viewer_capacity` is
/// always 0 (the planner never counts it as capacity, `FleetObservation::effective_capacity`),
/// and reporting that zero is honest, not noise — a transcoder appearing in
/// `mm_relay_viewer_capacity` at 0 is a different fact than a fan-out relay reporting 0 because
/// its rent-time capacity was never recorded.
///
/// `gone` nodes are excluded, not published at their last values: the observation
/// keeps every row ever written, so without the filter a destroyed relay's series
/// would be re-created on every tick forever — frozen numbers and per-node-id
/// label cardinality growing without bound.
pub fn publish_relay_capacity(nodes: &[crate::fleet::FleetNode]) {
    RELAY_VIEWER_CAPACITY.reset();
    RELAY_VIEWERS_CURRENT.reset();
    for n in nodes.iter().filter(|n| n.state != crate::fleet::NodeState::Gone) {
        RELAY_VIEWER_CAPACITY
            .with_label_values(&[n.id.as_str()])
            .set(i64::from(n.viewer_capacity));
        RELAY_VIEWERS_CURRENT
            .with_label_values(&[n.id.as_str()])
            .set(i64::from(n.viewers_current));
    }
}

/// Record that `task` just finished an iteration.
pub fn heartbeat(task: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    BACKGROUND_TASK_HEARTBEAT
        .with_label_values(&[task])
        .set(now);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole design rests on this: several `Metrics` instances exist in one process
    /// (every integration test builds one), and each must be able to adopt the same
    /// global collectors without a duplicate-registration error.
    #[test]
    fn the_same_collectors_register_into_several_registries() {
        let a = Registry::new();
        let b = Registry::new();
        register_all(&a).expect("first registry");
        register_all(&b).expect("second registry");

        assert!(!a.gather().is_empty());
        assert!(!b.gather().is_empty());
    }

    /// The three pause metrics reach the exposition. The counter is a vec, so it only
    /// gathers once a series exists; touch one first.
    #[test]
    fn pause_metrics_are_registered() {
        let r = Registry::new();
        register_all(&r).expect("register");
        STREAMS_PAUSED.set(0);
        STREAM_PAUSES_TOTAL.with_label_values(&["host"]).inc();
        STREAM_PAUSE_SECONDS.observe(1.0);

        let names: Vec<String> = r.gather().iter().map(|f| f.get_name().to_string()).collect();
        for want in ["mm_streams_paused", "mm_stream_pauses_total", "mm_stream_pause_seconds"] {
            assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
        }
    }

    /// An alert on a name that nothing exports never fires.
    #[test]
    fn the_refused_bot_invitations_are_exported_and_alerted_on() {
        let r = Registry::new();
        register_all(&r).expect("register");
        let name = "mm_bot_invites_refused_total";
        assert!(r.gather().iter().any(|f| f.get_name() == name));
        let rules = include_str!("../../../infra/prometheus/matrixmedia-alerts.yml");
        assert!(rules.contains(&format!("increase({name}[15m]) > 0")));
    }

    #[test]
    fn the_tv_metrics_are_registered() {
        let r = Registry::new();
        register_all(&r).expect("register");
        TV_REFUSALS_TOTAL.with_label_values(&["stopped"]).inc();
        let families = r.gather();
        for want in ["mm_tvs_playing", "mm_tv_approvals_total", "mm_tv_cutoffs_total", "mm_tv_refusals_total"] {
            assert!(families.iter().any(|f| f.get_name() == want), "{want}");
        }
        let refusals = families.iter().find(|f| f.get_name() == "mm_tv_refusals_total").unwrap();
        assert_eq!(refusals.get_metric()[0].get_label()[0].get_name(), "reason");
    }

    /// The go-live refusal counter reaches the exposition once a series exists.
    #[test]
    fn go_live_refusals_metric_is_registered() {
        let r = Registry::new();
        register_all(&r).expect("register");
        GO_LIVE_REFUSALS_TOTAL.with_label_values(&["balance"]).inc_by(0);

        let names: Vec<String> = r.gather().iter().map(|f| f.get_name().to_string()).collect();
        assert!(
            names.iter().any(|n| n == "mm_go_live_refusals_total"),
            "mm_go_live_refusals_total missing from {names:?}"
        );
    }

    /// Registering twice into the *same* registry is an error — this is what would bite
    /// if `register_all` were ever called from two places on one registry.
    #[test]
    fn a_single_registry_rejects_a_duplicate() {
        let r = Registry::new();
        register_all(&r).expect("first");
        assert!(register_all(&r).is_err(), "duplicate must be rejected");
    }

    #[test]
    fn heartbeat_records_a_plausible_timestamp() {
        heartbeat("unit_test_task");
        let v = BACKGROUND_TASK_HEARTBEAT
            .with_label_values(&["unit_test_task"])
            .get();
        // Any time after 2020 — proves we wrote a wall-clock value, not 0 or an uptime.
        assert!(v > 1_577_836_800, "heartbeat should be a unix timestamp");
    }

    #[test]
    fn label_sets_are_what_the_alert_rules_expect() {
        // The shipped alert rules select on these exact labels; a rename here silently
        // turns every alert into one that can never fire.
        HTTP_REQUEST_DURATION
            .with_label_values(&["/streams/{id}", "GET", "200"])
            .observe(0.01);
        OUTBOUND_REQUEST_DURATION
            .with_label_values(&["synapse", "ok"])
            .observe(0.01);
        AUTH_STAGE_TOTAL
            .with_label_values(&["matrix_bearer", "ok"])
            .inc();
        WHOAMI_CACHE_TOTAL.with_label_values(&["hit"]).inc();
        BACKGROUND_TASK_RESTARTS
            .with_label_values(&["stream_sweep", "panic"])
            .inc();
    }

    #[test]
    fn sfu_webhook_counters_are_exported() {
        let r = Registry::new();
        register_all(&r).expect("register");
        SFU_WEBHOOK_EVENTS_TOTAL
            .with_label_values(&["egress_ended"])
            .inc();
        SFU_WEBHOOK_REJECTED_TOTAL
            .with_label_values(&["invalid_signature"])
            .inc();

        let names: Vec<String> = r.gather().iter().map(|f| f.get_name().to_owned()).collect();
        assert!(
            names.iter().any(|n| n == "mm_sfu_webhook_events_total"),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n == "mm_sfu_webhook_rejected_total"),
            "{names:?}"
        );
    }
}

#[cfg(test)]
mod fleet_metric_tests {
    use super::*;
    use crate::fleet::{FleetNode, NodeFlavor, NodeId, NodeState, Ownership};

    /// These collectors are process-global statics and `cargo test` runs tests in
    /// parallel threads of ONE process, so two tests publishing `FLEET_NODES`
    /// race and fail each other intermittently. Serialise the ones that mutate
    /// shared collectors.
    fn metric_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn node(id: &str, flavor: NodeFlavor, state: NodeState, ownership: Ownership) -> FleetNode {
        FleetNode {
            id: NodeId::new(id),
            flavor,
            ownership,
            state,
            viewer_capacity: 250,
            viewers_current: 0,
            funding: crate::fleet::funding::Funding::Wallet,
        }
    }

    /// Every fleet series must be registered, or the NFR-704 alerts select
    /// nothing and can never fire — the same class of bug the alert file's own
    /// comments record twice (a `job=` selector matching no series, and a counter
    /// nothing increments).
    #[test]
    fn every_fleet_collector_registers_into_a_fresh_registry() {
        let _guard = metric_lock();
        let registry = Registry::new();
        register_all(&registry).expect("fleet collectors must register");

        // Give each series a value. A registered collector with no children emits
        // no family at all, so a scrape-based assertion needs an observation.
        publish_fleet_nodes(&[node(
            "n1",
            NodeFlavor::Fanout,
            NodeState::Healthy,
            Ownership::Rented,
        )]);
        FLEET_PROVISION_SECONDS.with_label_values(&["fanout"]).observe(42.0);
        FLEET_ORPHANS_DESTROYED.with_label_values(&["itldc"]).inc();
        FLEET_REAPER_DEADLINE_KILLS.with_label_values(&["fanout"]).inc();
        BROADCAST_VIEWERS.with_label_values(&["verified"]).set(7);
        AD_SWITCH_AFFINITY_MISMATCH.with_label_values(&["moved"]).inc();

        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.get_name()).collect();
        for expected in [
            "mm_fleet_nodes",
            "mm_fleet_provision_seconds",
            "mm_fleet_orphans_destroyed_total",
            "mm_fleet_reaper_deadline_kills_total",
            "mm_broadcast_viewers",
            "mm_ad_switch_affinity_mismatch_total",
        ] {
            assert!(
                names.contains(&expected),
                "missing metric: {expected} (registered: {names:?})"
            );
        }
    }

    /// A destroyed relay's series must disappear from the next publish, not stay
    /// frozen at its last values: the observation keeps every row ever written
    /// (gone included), so republishing them would grow per-node-id label
    /// cardinality without bound and leave dead relays reporting capacity forever.
    #[test]
    fn a_gone_relays_capacity_series_disappears_after_the_next_publish() {
        let _guard = metric_lock();
        let mut relay = node(
            "relay-1",
            NodeFlavor::Fanout,
            NodeState::Healthy,
            Ownership::Rented,
        );
        relay.viewers_current = 42;
        publish_relay_capacity(std::slice::from_ref(&relay));
        let series = |vec: &IntGaugeVec, node_id: &str| {
            vec.get_metric_with_label_values(&[node_id])
                .ok()
                .map(|g| g.get())
        };
        assert_eq!(series(&RELAY_VIEWER_CAPACITY, "relay-1"), Some(250));
        assert_eq!(series(&RELAY_VIEWERS_CURRENT, "relay-1"), Some(42));

        relay.state = NodeState::Gone;
        publish_relay_capacity(std::slice::from_ref(&relay));
        // `get_metric_with_label_values` CREATES a child, so gather and look at
        // what a scrape would actually export.
        let registry = Registry::new();
        registry.register(Box::new(RELAY_VIEWER_CAPACITY.clone())).unwrap();
        registry.register(Box::new(RELAY_VIEWERS_CURRENT.clone())).unwrap();
        for family in registry.gather() {
            assert!(
                family.get_metric().iter().all(|m| {
                    m.get_label().iter().all(|l| l.get_value() != "relay-1")
                }),
                "{}: a gone relay must not keep a series",
                family.get_name()
            );
        }
    }

    /// The GPU-rental alerts (group `matrixmedia_fleet_gpu`) select on these five names. They are
    /// plain gauges, so a registered one is exported before anything sets it; a name missing
    /// here is an alert that can never fire.
    #[test]
    fn the_fleet_health_gauges_are_exported_under_the_names_the_alerts_select() {
        let registry = Registry::new();
        register_all(&registry).expect("register");
        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.get_name()).collect();
        for expected in [
            "mm_fleet_runner_heartbeat_age_seconds",
            "mm_fleet_rented_nodes_live",
            "mm_fleet_node_overrun_seconds",
            "mm_fleet_providers_need_attention",
            "mm_fleet_providers_unverified",
        ] {
            assert!(
                names.contains(&expected),
                "missing metric: {expected} (registered: {names:?})"
            );
        }
    }

    /// The ad-conversion alerts (group `matrixmedia_ad_conversion`) select on these five names.
    /// The vec gauge exports nothing until a label value exists, so give it one; the plain gauges
    /// are exported as soon as they are registered.
    #[test]
    fn the_ad_conversion_gauges_are_exported_under_the_names_the_alerts_select() {
        let _guard = metric_lock();
        let registry = Registry::new();
        register_all(&registry).expect("register");
        AD_CONVERSION_FAILED_LAST_HOUR.with_label_values(&["conformance_failed"]).set(0);
        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.get_name()).collect();
        for expected in [
            "mm_ad_conversion_queued",
            "mm_ad_conversion_oldest_queued_seconds",
            "mm_ad_conversion_longest_running_seconds",
            "mm_ad_conversion_failed_last_hour",
            "mm_ad_worker_heartbeat_age_seconds",
        ] {
            assert!(
                names.contains(&expected),
                "missing metric: {expected} (registered: {names:?})"
            );
        }
    }

    /// An alert that names a series nothing exports can never fire, and a description that names
    /// one sends the operator to a graph that does not exist. Every `mm_ad_` token in the
    /// ad-conversion group (rules, descriptions and comments) must be a name `register_all`
    /// exports, apart from the table the stuck-job text points at. Reverse too: each of the five
    /// gauges is used by some alert.
    #[test]
    fn the_ad_conversion_alerts_name_only_exported_series() {
        // Tables the alert text refers to; they are not series.
        const TABLES: [&str; 1] = ["mm_ad_conversion_jobs"];
        const GAUGES: [&str; 5] = [
            "mm_ad_conversion_queued",
            "mm_ad_conversion_oldest_queued_seconds",
            "mm_ad_conversion_longest_running_seconds",
            "mm_ad_conversion_failed_last_hour",
            "mm_ad_worker_heartbeat_age_seconds",
        ];
        const MARKER: &str = "- name: matrixmedia_ad_conversion";

        let file = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../infra/prometheus/matrixmedia-alerts.yml"
        ))
        .expect("the alert rules");
        assert_eq!(file.matches(MARKER).count(), 1, "the ad-conversion group exists once");
        let (before, after) = file.split_once(MARKER).unwrap();
        let group = after.split("\n  - name: ").next().unwrap();

        // The group's header comment sits between the GPU group's last rule and its own `- name:`
        // line, so a text slice of the GPU group (crates/mm-fleet/tests/health.rs) contains it.
        // It must not hand that test a fleet series name to trip over.
        let header = before.rsplit("\n\n").next().unwrap();
        assert!(header.trim_start().starts_with('#'), "the header comment is a comment block: {header:?}");
        assert!(!header.contains("mm_fleet_"), "the header comment must not name a fleet series: {header:?}");

        let mut used = std::collections::BTreeSet::new();
        let mut rest = group;
        while let Some(at) = rest.find("mm_ad_") {
            let tail = &rest[at..];
            let end = tail
                .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(tail.len());
            used.insert(tail[..end].to_string());
            rest = &tail[end..];
        }
        used.retain(|t| !TABLES.contains(&t.as_str()));

        let _guard = metric_lock();
        let registry = Registry::new();
        register_all(&registry).expect("register");
        // A labelled family is exported only once it has a child.
        AD_CONVERSION_FAILED_LAST_HOUR.with_label_values(&["unknown"]).set(0);
        let exported: std::collections::BTreeSet<String> =
            registry.gather().iter().map(|f| f.get_name().to_string()).collect();
        for name in &used {
            assert!(
                exported.contains(name),
                "the ad-conversion alerts name {name}, which nothing exports (exported: {exported:?})"
            );
        }
        for name in GAUGES {
            assert!(used.contains(name), "no ad-conversion alert uses {name} (used: {used:?})");
        }
    }

    /// The reset is the whole point. Without it the last node of a shape leaves
    /// its count stuck at 1, and an operator reading "one rented node exists"
    /// would keep looking for a machine that was destroyed hours ago.
    #[test]
    fn a_fleet_that_shrinks_to_nothing_reports_nothing() {
        let _guard = metric_lock();
        publish_fleet_nodes(&[
            node("n1", NodeFlavor::Fanout, NodeState::Healthy, Ownership::Rented),
            node("n2", NodeFlavor::Fanout, NodeState::Healthy, Ownership::Rented),
        ]);
        assert_eq!(
            FLEET_NODES
                .with_label_values(&["fanout", "healthy", "rented"])
                .get(),
            2
        );

        publish_fleet_nodes(&[]);
        assert_eq!(
            FLEET_NODES
                .with_label_values(&["fanout", "healthy", "rented"])
                .get(),
            0,
            "a destroyed node must stop being counted"
        );
    }

    /// Cardinality guard. `mm_broadcast_viewers` must never be labelled by stream
    /// id: it is user-generated and unbounded, so every broadcast that ever ran
    /// would leave a permanent series behind.
    #[test]
    fn broadcast_viewers_is_labelled_by_tier_only() {
        let _guard = metric_lock();
        let registry = Registry::new();
        register_all(&registry).expect("register");
        BROADCAST_VIEWERS.with_label_values(&["open"]).set(1);

        let family = registry
            .gather()
            .into_iter()
            .find(|f| f.get_name() == "mm_broadcast_viewers")
            .expect("mm_broadcast_viewers must be registered");

        for metric in family.get_metric() {
            let labels: Vec<&str> = metric.get_label().iter().map(|l| l.get_name()).collect();
            assert_eq!(
                labels,
                vec!["tier"],
                "unexpected labels {labels:?} — a stream id here is a cardinality bomb"
            );
        }
    }

    #[test]
    fn the_client_header_is_parsed_into_bounded_labels() {
        let p = |h: &str| super::parse_client_header(Some(h));
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(p("matrixmedia-ios/1.0.1 (ios; build 12)"), pair("matrixmedia-ios", "1.0.1"));
        assert_eq!(p("matrixmedia-web/0.11.0-beta.2"), pair("matrixmedia-web", "0.11.0-beta.2"));
        // Versions the clients may send (`[A-Za-z0-9._+-]`).
        assert_eq!(p("matrixmedia-android/1.0.3+13 (android; build 13)"), pair("matrixmedia-android", "1.0.3+13"));
        assert_eq!(p("matrixmedia-ios/1.0.3-beta-2"), pair("matrixmedia-ios", "1.0.3-beta-2"));
        assert_eq!(p("matrixmedia-tv/0.13.0 (tv; build 0)"), pair("matrixmedia-tv", "0.13.0"));
        assert_eq!(p("matrixmedia-fluffychat/2.1.0-rc.1+build.7"), pair("matrixmedia-fluffychat", "2.1.0-rc.1+build.7"));
        // A known app whose version does not parse has updated: (id, other).
        let long = format!("matrixmedia-ios/1.0.0-{}", "x".repeat(60));
        for odd in [
            "matrixmedia-ios/unknown (ios; build 0)",
            long.as_str(),
            "matrixmedia-ios/",
            "matrixmedia-ios/abc",
            "matrixmedia-ios/1.2.3.4.5",
            "matrixmedia-ios/1.0-x_y",
            "matrixmedia-ios/1234567.0",
            "matrixmedia-ios/1.0-",
        ] {
            assert_eq!(p(odd), pair("matrixmedia-ios", "other"), "{odd}");
        }
        // An unknown app id: other/other.
        assert_eq!(p("someone-else/2.0 (x)"), pair("other", "other"));
        // Missing or malformed header: unknown (brief 7.5: an app that has not updated).
        assert_eq!(super::parse_client_header(None), pair("unknown", "unknown"));
        for bad in ["", "matrixmedia-ios", "MatrixMedia-iOS/1.0", "/1.0"] {
            assert_eq!(p(bad), pair("unknown", "unknown"), "{bad:?}");
        }
    }
}
