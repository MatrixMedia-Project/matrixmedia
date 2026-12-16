package main

import (
	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/promauto"
)

// Auth-failure counter — incremented on every rejected request, tagged
// with the rejection reason so we can alert specifically on
// `invalid_signature` (real attack signal) vs `expired` (clock skew or
// stale clients) vs `missing_header` (probes).
//
// Used by Grafana to plot rejection rate / 5min, and by alertmanager
// to fire when sustained rejections cross a threshold (>1/sec for
// 10 min = real outage or attack, not a one-off bad client).
var authRejectionsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_auth_rejections_total",
		Help: "Number of HMAC auth-middleware rejections, by reason.",
	},
	[]string{"reason"},
)

// Reason buckets we increment from auth.go. Centralised here so every
// branch uses the same label values (Grafana queries depend on these).
const (
	rejReasonMissingHeader  = "missing_header"
	rejReasonWrongScheme    = "wrong_scheme"
	rejReasonMalformed      = "malformed"
	rejReasonInvalidPayload = "invalid_payload"
	rejReasonInvalidSig     = "invalid_signature"
	rejReasonExpired        = "expired"
	rejReasonWrongRole      = "wrong_role"
	// Incremented by the handlers, not the middleware: the token was valid,
	// but it asked to act on a resource it is not bound to (FR-347).
	rejReasonSubjectMismatch = "subject_mismatch"
	// Incremented by the viewer offer handler: a valid viewer token asked for a source
	// other than its own stream's (FR-347f).
	rejReasonSourceMismatch = "source_mismatch"
)

// Bytes delivered to viewers, for OPERATIONS only.
//
// Deliberately UNLABELLED by stream. A stream id is user-generated and unbounded, so
// labelling it would leave a permanent time series behind for every broadcast that
// ever ran. Billing needs per-stream figures and gets them from GET /api/egress,
// which is durable-by-polling rather than sampled — see egress.go for why the two
// cannot be the same series.
var egressBytesTotal = promauto.NewCounter(prometheus.CounterOpts{
	Name: "mm_switch_egress_bytes_total",
	Help: "Bytes written to viewer transports, including estimated per-packet transport overhead. Operational only — billing reads GET /api/egress.",
})

// ---------------------------------------------------------------------------
// Recorder crash-containment metrics (ADR-04 Phase 1).
// ---------------------------------------------------------------------------

// Panics recovered in the fan-out subscriber dispatch (dispatch.go) or
// in a recorder's async writer goroutine (record_webm.go). Any non-zero
// rate is an incident signal: before Phase 1 each of these was a whole-
// process crash taking down every stream, viewer and recording.
var recorderPanicsTotal = promauto.NewCounter(
	prometheus.CounterOpts{
		Name: "mm_switch_recorder_panics_total",
		Help: "Recovered panics in fan-out subscriber dispatch or recorder writer goroutines.",
	},
)

// WebM block-write failures (e.g. ENOSPC, stalled volume). In async
// mode a streak of these flips the recording to the failed state; in
// legacy inline mode they are logged only (pre-Phase-1 behavior).
var recorderWriteErrorsTotal = promauto.NewCounter(
	prometheus.CounterOpts{
		Name: "mm_switch_recorder_write_errors_total",
		Help: "WebM block write failures across all recorders.",
	},
)

// Packets dropped because a recorder's bounded write queue was full —
// backpressure shed to keep disk stalls out of the live fan-out path.
// Sustained growth means the recording volume cannot keep up.
var recorderDroppedPacketsTotal = promauto.NewCounter(
	prometheus.CounterOpts{
		Name: "mm_switch_recorder_dropped_packets_total",
		Help: "RTP packets dropped due to a full recorder write queue (backpressure).",
	},
)

// Packets shed by a viewer's bounded write queue in async mode
// (MM_SWITCH_ASYNC_VIEWERS). Dropping is by design — a viewer too slow to keep up must
// not stall the fan-out for everyone else — but a silent drop is indistinguishable from
// a healthy stream. Without this series nobody can tell whether flipping the flag helped
// or is quietly degrading a viewer.
var viewerDroppedPacketsTotal = promauto.NewCounter(
	prometheus.CounterOpts{
		Name: "mm_switch_viewer_dropped_packets_total",
		Help: "RTP packets dropped due to a full viewer write queue (async delivery only).",
	},
)

// Instantaneous depth of each recorder's bounded async write queue.
// Healthy steady state hovers near zero; approaching the queue
// capacity is the early-warning twin of the dropped-packets counter.
var recorderQueueDepth = promauto.NewGaugeVec(
	prometheus.GaugeOpts{
		Name: "mm_switch_recorder_queue_depth",
		Help: "Current depth of a recorder's bounded async write queue.",
	},
	[]string{"recording_id"},
)

// Publisher packets dropped because the source had already delivered that sequence
// number. pion returns RTX re-sends with their original numbers, and libwebrtc publishers
// re-send packets as bandwidth probes, so a steady trickle is normal; a rate close to the
// publisher's own packet rate means heavy probing or a lossy uplink.
var sourceDuplicatePacketsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_source_duplicate_packets_total",
		Help: "Publisher RTP packets dropped as duplicates (RTX re-sends of packets already delivered), by kind.",
	},
	[]string{"kind"},
)

// Keyframe requests (PLI) to WebRTC publishers. Each one sent costs a publisher a large
// keyframe; a sustained "sent" rate near two a second per live stream means viewers stuck
// asking, while "throttled" counts the requests that rode on a PLI already in flight.
var sourceKeyframeRequestsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_source_keyframe_requests_total",
		Help: "Keyframe requests (PLI) to WebRTC publishers, by result: sent, throttled (another went out within 500 ms), failed (RTCP write error).",
	},
	[]string{"result"},
)

// Viewers whose broadcast ended under them, by whether their app was told over the
// mm-control data channel ("yes") or only hung up on ("no", an app build without the
// channel). The "no" share is the population still waiting on its 15 s poll.
var viewerProgrammeEndedTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_viewer_programme_ended_total",
		Help: "Viewers ended because their programme source was removed, by whether the app was told over the mm-control channel.",
	},
	[]string{"control"},
)

// Viewers moved off a draining or failed node (TWITCH-68), by whether their
// app was told over the mm-control data channel ("yes") or only hung up on.
var viewerProgrammeMovedTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_viewer_programme_moved_total",
		Help: "Viewers moved off this node by a programme move, by whether the app was told over the mm-control channel.",
	},
	[]string{"control"},
)

// WHIP ingest. Labels are result buckets only: never the key, its hash,
// a creator, or a stream id (all unbounded or secret).
var whipRequestsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_whip_requests_total",
		Help: "WHIP publish attempts by result: accepted, unknown_key, revoked_key, conflict, bad_sdp, resolver_error, disabled.",
	},
	[]string{"result"},
)

var whipSessionsGauge = promauto.NewGauge(prometheus.GaugeOpts{
	Name: "mm_switch_whip_sessions",
	Help: "Live WHIP sessions.",
})

// Resend requests from viewers (the sequence numbers inside their NACKs), by what the
// resend limit did with them: allowed (passed to the responder) or limited (removed:
// asked for too often, too soon, beyond the stream's allowance, or never sent). Programme
// egress is counted in mm_switch_egress_bytes_total and resends are not, so a sustained
// "limited" rate is the one sign that a viewer or a link is asking for more than it can take.
var resendRequestsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_resend_requests_total",
		Help: "Packets viewers asked to be sent again, by result: allowed, limited (see resend_limit.go).",
	},
	[]string{"result"},
)

// Programmes held by the switch (see HoldProgramme), by reason: "publisher_gone" when the
// host's PeerConnection failed or closed, "host" when the host paused. Counted once per
// hold, on the first reason. An upper bound on pauses and drops: a normal end where the
// host's app hangs up before mm-core's end call lands is also counted ("publisher_gone",
// with a "paused" just before "ended").
var programmeHoldsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_programme_holds_total",
		Help: "Programmes held (viewers told paused), by reason. Upper bound: also counts normal ends where the host app hangs up before mm-core's end call lands.",
	},
	[]string{"reason"},
)

// Remote ad files loaded by POST /api/sources/file (an http(s) path), by result: hit (from the
// in-memory cache, or from another add's download of the same hash), miss (downloaded, verified
// and stored), uncached (downloaded without a sha256: a legacy file or an older core; never
// stored), error (refused: nothing registered, the core answered with an error status).
var adFileTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_ad_file_total",
		Help: "Remote ad files for file sources, by result: hit, miss, uncached, error.",
	},
	[]string{"result"},
)

// Refused remote ad files, by reason (a fixed set, see the adErr* kinds in ad_file_cache.go):
// fetch, status, timeout, not_ready, size, hash, redirect, recent_failure, cancelled, internal,
// busy (too many downloads running at once; not remembered as a failure).
// Counts each refused add once, plus each failed download that no add was waiting for any more
// (it ran on after its adds were answered "not ready" or left), plus each add whose caller left
// after the bytes were in hand (cancelled, registered nothing).
var adFileErrorsTotal = promauto.NewCounterVec(
	prometheus.CounterOpts{
		Name: "mm_switch_ad_file_errors_total",
		Help: "Refused remote ad files and failed background downloads, by reason: fetch, status, timeout, not_ready, size, hash, redirect, recent_failure, cancelled, internal, busy.",
	},
	[]string{"reason"},
)

// Total bytes held by the in-memory ad file cache (limit 128 MiB), set on every store and eviction.
var adFileCacheBytes = promauto.NewGauge(prometheus.GaugeOpts{
	Name: "mm_switch_ad_file_cache_bytes",
	Help: "Bytes held by the in-memory ad file cache.",
})
