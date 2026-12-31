package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/interceptor/pkg/intervalpli"
	"github.com/pion/webrtc/v4"
	"github.com/prometheus/client_golang/prometheus/promhttp"
)

// switchRef reads the package-level switch under a mutex.
//
// `mediaSwitch` is assigned once in main() before serving, so production never races on
// it. Tests DO reassign it between cases, though, while PeerConnection callback goroutines
// from the previous case are still winding down — and those goroutines read it. That is a
// genuine data race and `-race` fails on it. Callers on any goroutine other than main's
// startup path must go through here.
func switchRef() *MediaSwitch {
	switchMu.RLock()
	defer switchMu.RUnlock()
	return mediaSwitch
}

// setSwitch replaces the package-level switch. Test-facing; main() assigns once at startup.
func setSwitch(ms *MediaSwitch) {
	switchMu.Lock()
	mediaSwitch = ms
	switchMu.Unlock()
}

var (
	switchMu    sync.RWMutex
	mediaSwitch *MediaSwitch
	viewerCount atomic.Int64
	apiConfig   webrtc.Configuration
	relays      = struct {
		sync.RWMutex
		m map[string]*Relay
	}{m: make(map[string]*Relay)}
)

func main() {
	listenAddr := envOr("MM_SWITCH_LISTEN", ":7890")
	stunServer := stunServerFromEnv()
	authSecret := envOr("MM_SWITCH_AUTH_SECRET", "")

	// Fail closed. Resolve the flavor BEFORE anything is served, and refuse to
	// start rather than come up permissive.
	nodeFlavor, err := resolveNodeFlavor(os.Getenv(nodeFlavorEnv))
	if err != nil {
		log.Fatalf("[mm-switch] %v", err)
	}
	if err := requireAuthSecret(nodeFlavor, authSecret, unsignedAllowed()); err != nil {
		log.Fatalf("[mm-switch] refusing to start: %v", err)
	}
	if strings.TrimSpace(authSecret) == "" {
		authSecret = ""
	}

	apiConfig = webrtc.Configuration{}
	if stunServer != "" {
		apiConfig.ICEServers = []webrtc.ICEServer{
			{URLs: []string{stunServer}},
		}
	}

	// Resolve + (in mux mode) bind the ICE UDP transport before anything can
	// serve — a bad transport config must abort startup, not surface on the
	// first call.
	if err := setupICETransport(); err != nil {
		log.Fatalf("ICE transport setup: %v", err)
	}

	setSwitch(NewMediaSwitch())
	removeUnfinishedFiles(recordingsDir)

	log.Printf("[mm-switch] listening on %s", listenAddr)
	if stunServer == "" {
		log.Printf("[mm-switch] STUN: off")
	} else {
		log.Printf("[mm-switch] STUN: %s", stunServer)
	}
	log.Printf("[mm-switch] recorder isolation: %s (%s)",
		recorderIsolationMode(), recorderIsolationEnv)
	log.Printf("[mm-switch] node flavor: %s", nodeFlavor)
	log.Printf("[mm-switch] resend limit: %d per packet, %d%% of programme (MM_SWITCH_RESEND_BUDGET_PERCENT)",
		resendMaxPerPacket, int(resendShare*100))
	if authSecret != "" {
		log.Printf("[mm-switch] HMAC auth: enabled")
	} else {
		log.Printf("[mm-switch] WARNING: HMAC auth is OFF (%s=true and no MM_SWITCH_AUTH_SECRET): "+
			"anyone who can reach %s controls this switch", allowUnsignedEnv, listenAddr)
	}
	log.Printf("[mm-switch] GET /api/viewers: %s",
		map[bool]string{true: "authenticated (server role)", false: "open"}[viewerListNeedsAuth(nodeFlavor)])
	// Explicit timeouts. The previous http.ListenAndServe used a zero-value
	// http.Server: no Read/Write/Idle/ReadHeader deadlines at all, which left the
	// service slowloris-exposed and able to accumulate stuck connections forever.
	//
	// These are safe here because every route is a short JSON request/response —
	// media rides WebRTC/UDP, not HTTP — so no long-lived HTTP body is cut short.
	srv := newHTTPServer(listenAddr, newHandler(authSecret, nodeFlavor))

	// Graceful shutdown. mm-switch had no signal handling whatsoever: `docker stop`
	// (SIGTERM) killed it outright, so WebMRecorder.Finalise() never ran — buffered
	// frames were lost and the mm_recordings row stayed stuck non-finalised, meaning
	// the recording never became a VOD.
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer stop()

	go func() {
		if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			log.Fatalf("[mm-switch] listen failed: %v", err)
		}
	}()
	log.Printf("[mm-switch] listening on %s", listenAddr)

	<-ctx.Done()
	log.Printf("[mm-switch] shutdown signal received; draining")

	// Stop accepting new work first, then flush recordings. The deadline must stay
	// comfortably inside the container's kill grace period (Docker's default is 10s,
	// so keep this well under it) or the process is SIGKILLed mid-flush and we are
	// back where we started.
	shutdownCtx, cancel := context.WithTimeout(context.Background(), shutdownGrace)
	defer cancel()

	if err := srv.Shutdown(shutdownCtx); err != nil {
		log.Printf("[mm-switch] http shutdown: %v", err)
	}

	if n := mediaSwitch.FinaliseAllRecorders(); n > 0 {
		log.Printf("[mm-switch] finalised %d in-progress recording(s)", n)
	}
	log.Printf("[mm-switch] shutdown complete")
}

// newRouter registers every route mm-switch serves. It is separate from main() so tests
// drive the routes, roles and limits production uses, not a copy of them.
func newRouter(authSecret, nodeFlavor string) *http.ServeMux {
	mux := http.NewServeMux()

	// Auth role sets
	serverOnly := []string{"server"}
	serverPublisher := []string{"server", "publisher"}
	serverViewer := []string{"server", "viewer"}

	// Prometheus metrics — NO auth (scraped by the prometheus container).
	// Counters defined in metrics.go are populated automatically as
	// auth-middleware rejections fire.
	mux.Handle("GET /metrics", promhttp.Handler())

	// Health — NO auth
	mux.HandleFunc("GET /health", func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(map[string]any{
			"status":    "ok",
			"sources":   len(mediaSwitch.ListSources()),
			"viewers":   len(mediaSwitch.ListViewers()),
			"recorders": mediaSwitch.RecorderStats(),
		})
	})

	// GET /api/viewers — FR-349. Authenticated on fleet nodes (the response
	// names every viewer, and viewer ids embed Matrix user ids); open on an
	// origin by default so the shipped apps keep their live viewer count.
	if viewerListNeedsAuth(nodeFlavor) {
		mux.Handle("GET /api/viewers", wrapAuth(authSecret, serverOnly, handleListViewers))
	} else {
		mux.HandleFunc("GET /api/viewers", handleListViewers)
	}

	// POST /api/viewers/offer — auth: server, viewer
	mux.Handle("POST /api/viewers/offer", wrapViewerOfferAuth(authSecret, serverViewer, handleViewerOffer))

	// DELETE /api/viewers/{id} — auth: server
	mux.Handle("DELETE /api/viewers/{id}", wrapAuth(authSecret, serverOnly, handleRemoveViewer))

	// WHIP ingest (RFC 9725) — no HMAC middleware: the stream key is the
	// credential, resolved by hash inside the handler (whip.go).
	mux.HandleFunc("POST /whip", whipCreate)
	mux.HandleFunc("POST /whip/{key}", whipCreate)
	mux.HandleFunc("DELETE /whip/{session}", whipDelete)
	mux.HandleFunc("PATCH /whip/{session}", whipPatch)

	// POST /api/publish/offer — auth: server, publisher
	mux.Handle("POST /api/publish/offer", wrapAuth(authSecret, serverPublisher, handlePublishOffer))

	// Source management — auth: server only
	mux.Handle("POST /api/sources/file", wrapAuth(authSecret, serverOnly, handleAddFileSource))
	mux.Handle("POST /api/sources/livekit", wrapAuth(authSecret, serverOnly, handleAddLiveKitSource))
	mux.Handle("POST /api/sources/cascade", wrapAuth(authSecret, serverOnly, handleAddCascadeSource))
	// M3: lets mm-core push a freshly minted cascade token into an already-registered
	// CascadeSource's next reconnect, instead of the token staying pinned at seed time
	// forever. UpdateToken had zero callers before this route existed.
	mux.Handle("POST /api/sources/{id}/cascade-token", wrapAuth(authSecret, serverOnly, handleUpdateCascadeToken))
	mux.Handle("DELETE /api/sources/{id}", wrapAuth(authSecret, serverOnly, handleRemoveSource))
	mux.Handle("GET /api/sources", wrapAuth(authSecret, serverOnly, handleListSources))

	// Switching — auth: server only
	mux.Handle("POST /api/switch", wrapAuth(authSecret, serverOnly, handleSwitch))

	// GET /api/egress — auth: server only. BILLING DATA (FR-302a/b).
	//
	// Server-role unconditionally, on every flavor including the origin — unlike
	// /api/viewers, which stays open there for the apps already in the stores.
	// Nothing shipped reads this, so there is no backward-compatibility argument,
	// and per-stream byte totals reveal a broadcaster's audience size to anyone who
	// can read them.
	mux.Handle("GET /api/egress", wrapAuth(authSecret, serverOnly, handleEgress))

	// Recording — auth: server only. Single-file-per-session WebM
	// captured by tapping the source's RTP fan-out. start = open-or-
	// resume, pause = freeze write, finalise = close trailer + file.
	// Lifecycle is driven by mm-core (which owns the mm_recordings
	// row) — never by clients directly.
	mux.Handle("POST /api/sources/{id}/record", wrapAuth(authSecret, serverOnly, handleStartOrResumeRecording))
	mux.Handle("POST /api/sources/{id}/captions", wrapAuth(authSecret, serverOnly, handleSourceCaptions))
	mux.Handle("DELETE /api/sources/{id}/record", wrapAuth(authSecret, serverOnly, handlePauseRecording))
	mux.Handle("POST /api/sources/{id}/record/finalise", wrapAuth(authSecret, serverOnly, handleFinaliseRecording))
	// Hold the programme (host pause). Server only: mm-core decides who may pause; there
	// is no un-pause route, a re-publish lifts the hold.
	mux.Handle("POST /api/sources/{id}/pause", wrapAuth(authSecret, serverOnly, handlePauseSource))
	// Move every viewer of a programme off this node (relay drain/failure).
	// Server only: mm-core decides when a node drains or has failed.
	mux.Handle("POST /api/sources/{id}/move", wrapAuth(authSecret, serverOnly, handleMoveSource))
	mux.Handle("GET /api/recordings/{id}/mp4", wrapAuth(authSecret, serverOnly, handleMP4Status))
	mux.Handle("POST /api/recordings/{id}/mp4", wrapAuth(authSecret, serverOnly, handleConvertToMP4))
	mux.Handle("DELETE /api/recordings/{id}", wrapAuth(authSecret, serverOnly, handleDeleteRecording))

	// Relay management — auth: server only
	mux.Handle("POST /api/relay/create", wrapAuth(authSecret, serverOnly, handleCreateRelay))
	mux.Handle("POST /api/relay/switch", wrapAuth(authSecret, serverOnly, handleRelaySwitch))
	mux.Handle("DELETE /api/relay/{id}", wrapAuth(authSecret, serverOnly, handleDeleteRelay))
	mux.Handle("GET /api/relays", wrapAuth(authSecret, serverOnly, handleListRelays))
	return mux
}

// newHandler is the complete HTTP handler: the routes, the body limit and the CORS headers.
func newHandler(authSecret, nodeFlavor string) http.Handler {
	return corsMiddleware(limitBody(newRouter(authSecret, nodeFlavor)))
}

// maxBodyBytes is the largest request body any route reads. Every body here is a short JSON
// object or one SDP offer (a few KB, tens of KB with many codecs and candidates). WHIP has
// a smaller limit of its own.
const maxBodyBytes = 256 << 10

// limitBody stops reading a request body after maxBodyBytes and closes the connection.
// Handlers see *http.MaxBytesError; decodeBody and decodeOptionalBody answer 413 for it.
func limitBody(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		r.Body = http.MaxBytesReader(w, r.Body, maxBodyBytes)
		next.ServeHTTP(w, r)
	})
}

// decodeBody reads the JSON body into dst. On failure it answers (413 too large, 400
// anything else) and returns false.
func decodeBody(w http.ResponseWriter, r *http.Request, dst any) bool {
	err := json.NewDecoder(r.Body).Decode(dst)
	if err == nil {
		return true
	}
	if !refuseTooLarge(w, err) {
		http.Error(w, err.Error(), http.StatusBadRequest)
	}
	return false
}

// decodeOptionalBody is decodeBody for routes whose body may be absent: anything that is
// not JSON leaves dst at its defaults. A body over the limit is still refused, because the
// caller did send something and would otherwise get the defaults without being told.
func decodeOptionalBody(w http.ResponseWriter, r *http.Request, dst any) bool {
	return !refuseTooLarge(w, json.NewDecoder(r.Body).Decode(dst))
}

func refuseTooLarge(w http.ResponseWriter, err error) bool {
	var tooLarge *http.MaxBytesError
	if !errors.As(err, &tooLarge) {
		return false
	}
	http.Error(w, `{"error":"request body too large"}`, http.StatusRequestEntityTooLarge)
	return true
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

// POST /api/sources/file — Add a file/URL source
//
// An http(s) path is loaded before the answer (ad_file_cache.go): a file the node cannot fetch in
// time, or one of the wrong size or hash, is answered with an error status (502 could not fetch,
// timed out, not ready yet or recently failed; 422 wrong size or hash) and nothing is registered.
// With sha256 the file is served from, or stored in, the in-memory ad file cache. A local path
// behaves as before. A caller that has left gets nothing registered.
func handleAddFileSource(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID   string `json:"id"`
		Path string `json:"path"` // local file or HTTP URL
		Loop bool   `json:"loop"`
		// Optional, for an http(s) path (newer cores): the file's SHA-256 as 64 lower-case hex
		// characters (the cache key, and checked against the download), and its size in bytes.
		SHA256 string `json:"sha256"`
		Bytes  int64  `json:"bytes"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.ID == "" || req.Path == "" {
		http.Error(w, "id and path required", 400)
		return
	}
	if req.SHA256 != "" && !isSHA256Hex(req.SHA256) {
		http.Error(w, "sha256 must be 64 lower-case hex characters", 400)
		return
	}
	if req.Bytes < 0 {
		http.Error(w, "bytes must not be negative", 400)
		return
	}

	var src *FileSource
	var err error
	if isRemoteAdPath(req.Path) {
		data, lerr := loadRemoteAdFile(r.Context(), req.ID, req.Path, req.SHA256, req.Bytes)
		if lerr != nil {
			http.Error(w, lerr.Error(), adFileStatus(lerr))
			return
		}
		src, err = NewFileSourceFromBytes(req.ID, req.Path, data, req.Loop)
	} else {
		src, err = NewFileSource(req.ID, req.Path, req.Loop)
	}
	if err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	// The caller left (mm-core dropped the request: the viewer closed the app) while the file was
	// loaded: nobody will switch a viewer to this source or remove it, so register nothing.
	if r.Context().Err() != nil {
		src.Stop()
		adFileErrorsTotal.WithLabelValues(adErrCancelled).Inc()
		log.Printf("[file-source:%s] caller left before the source was registered: not registered", req.ID)
		return
	}
	mediaSwitch.AddSource(req.ID, src)
	jsonReply(w, map[string]string{"id": req.ID, "status": "active"})
}

// POST /api/sources/livekit — Add a LiveKit room as a source (subscribe to streamer's tracks)
func handleAddLiveKitSource(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID        string `json:"id"`
		URL       string `json:"url"` // LiveKit server URL (ws://livekit:7880)
		APIKey    string `json:"api_key"`
		APISecret string `json:"api_secret"`
		RoomName  string `json:"room_name"`
		Identity  string `json:"identity"` // identity for mm-switch in the room
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.ID == "" || req.URL == "" || req.RoomName == "" {
		http.Error(w, "id, url, and room_name required", 400)
		return
	}
	if req.Identity == "" {
		req.Identity = "mm-switch-" + req.ID
	}

	src, err := NewLiveKitSource(req.ID, req.URL, req.APIKey, req.APISecret, req.RoomName, req.Identity)
	if err != nil {
		http.Error(w, fmt.Sprintf("failed to connect to LiveKit: %v", err), 500)
		return
	}

	mediaSwitch.AddSource(req.ID, src)
	jsonReply(w, map[string]string{"id": req.ID, "status": "connected"})
}

// POST /api/sources/cascade — Add a cascade source: subscribe to an origin
// mm-switch as an authenticated viewer and re-fan its RTP to this node's own
// subscribers. Duplicate-id fail-fast: same contract as every other
// /api/sources/* handler — an id already registered gets 409, not a silent
// overwrite of someone else's live broadcast.
func handleAddCascadeSource(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID          string `json:"id"`
		OriginURL   string `json:"origin_url"`
		Token       string `json:"token"`
		RelayNodeID string `json:"relay_node_id"` // M1: folded into the viewer id this source presents to the origin
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.ID == "" || req.OriginURL == "" || req.Token == "" || req.RelayNodeID == "" {
		http.Error(w, "id, origin_url, token, and relay_node_id required", 400)
		return
	}

	// Cheap early refusal; the authoritative check is the atomic
	// AddSourceIfAbsent below (GetSource-then-AddSource alone would race).
	if mediaSwitch.GetSource(req.ID) != nil {
		http.Error(w, fmt.Sprintf("source %q already exists", req.ID), http.StatusConflict)
		return
	}

	src, err := NewCascadeSource(req.ID, req.OriginURL, req.Token, req.RelayNodeID)
	if err != nil {
		http.Error(w, fmt.Sprintf("failed to subscribe to origin: %v", err), 500)
		return
	}

	if !mediaSwitch.AddSourceIfAbsent(req.ID, src) {
		// A concurrent same-id request won the race: fail THIS one and tear
		// down the source it built, never overwrite the registered one.
		src.Stop()
		http.Error(w, fmt.Sprintf("source %q already exists", req.ID), http.StatusConflict)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusCreated)
	// m2: report the source's REAL state, not a hardcoded "active" — the handshake above
	// only proves the offer/answer exchange completed, not that any RTP has arrived yet.
	// ListSources/IsActive must agree with this response from the first instant: both now
	// read false until OnTrack fires.
	status := "pending"
	if src.IsActive() {
		status = "active"
	}
	json.NewEncoder(w).Encode(map[string]string{"id": req.ID, "status": status})
}

// POST /api/sources/{id}/cascade-token — M3: push a freshly minted cascade token into an
// existing CascadeSource. mm-core calls this instead of re-POSTing /api/sources/cascade
// (which 409s on an id that already exists) whenever the pool-sync loop's AlreadyExists
// branch wants this relay's NEXT reconnect to use a renewed token rather than the one it
// was seeded with — the only place UpdateToken was ever meant to be reached from.
func handleUpdateCascadeToken(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	var req struct {
		Token string `json:"token"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.Token == "" {
		http.Error(w, "token required", 400)
		return
	}

	src := mediaSwitch.GetSource(id)
	cascade, ok := src.(*CascadeSource)
	if !ok {
		http.Error(w, fmt.Sprintf("no cascade source %q", id), http.StatusNotFound)
		return
	}
	cascade.UpdateToken(req.Token)
	jsonReply(w, map[string]string{"ok": "true"})
}

// DELETE /api/sources/{id} — Remove a source.
//
// With ?viewers=move (and an optional reason=…) the programme is only leaving this node
// while the broadcast goes on: its viewers are told {"type":"move"} instead of "ended"
// (see RemoveSourceMovingViewers). A build without this ignores the query and says
// "ended", which is what every build did before.
func handleRemoveSource(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	query := r.URL.Query()
	if query.Get("viewers") == "move" {
		mediaSwitch.RemoveSourceMovingViewers(id, query.Get("reason"))
	} else {
		mediaSwitch.RemoveSource(id)
	}
	jsonReply(w, map[string]string{"ok": "true"})
}

// GET /api/sources — List sources
func handleListSources(w http.ResponseWriter, r *http.Request) {
	jsonReply(w, map[string]any{"sources": mediaSwitch.ListSources()})
}

// POST /api/publish/offer — Publisher (streamer) sends their WebRTC offer
// shutdownGrace bounds srv.Shutdown. Default 8s (inside Docker's 10s kill
// grace); override via MM_SWITCH_SHUTDOWN_GRACE_SECS — see k8sfit.go for the
// rationale and the K8s guidance.
var shutdownGrace = loadShutdownGrace()

// newHTTPServer builds the server mm-switch actually runs.
//
// Extracted so the timeouts can be asserted on the REAL object. A test that builds its own
// http.Server literal and checks that is worthless: it passes unchanged after someone
// deletes every timeout from main().
//
// A zero-value http.Server has NO timeouts — slowloris-exposed, and it accumulates stuck
// connections indefinitely. These are safe because every route here is a short JSON
// request/response; media rides WebRTC/UDP, not HTTP, so no long-lived body is cut short.
func newHTTPServer(addr string, h http.Handler) *http.Server {
	return &http.Server{
		Addr:              addr,
		Handler:           h,
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       30 * time.Second,
		WriteTimeout:      60 * time.Second,
		IdleTimeout:       120 * time.Second,
	}
}

func handlePublishOffer(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID    string                    `json:"id"`
		Offer webrtc.SessionDescription `json:"offer"`
	}
	if !decodeBody(w, r, &req) {
		return
	}

	// FR-347: a publisher token is minted per source (mm-core mints
	// sub = source_id), so the body may not name a different source. Without
	// this, any valid publisher token could claim any source id — and
	// AddSource overwrites, so that is somebody else's live broadcast.
	bound, err := bindSubject(identityOf(r), req.ID)
	if err != nil {
		authRejectionsTotal.WithLabelValues(rejReasonSubjectMismatch).Inc()
		log.Printf("[auth] rejected %s %s: %v", r.Method, r.URL.Path, err)
		http.Error(w, `{"error":"publish id does not match the authenticated subject"}`, http.StatusForbidden)
		return
	}
	req.ID = bound

	pc, err := createPeerConnection()
	if err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	// The source object must exist before SetRemoteDescription — NewWebRTCSource wires
	// pc.OnTrack, and tracks arrive with the remote description. But it is NOT published
	// to the switch until the offer actually succeeds. See below.
	src := NewWebRTCSource(req.ID, pc)
	// A publisher that hangs up or drops holds its programme (viewers told "paused")
	// instead of leaving them on a frozen picture.
	mediaSwitch.watchPublisher(req.ID, src)

	// A failed offer must leave NOTHING behind:
	//
	//   - the PeerConnection. Every error path here used to `return` with it still alive,
	//     and a PC owns an ICE agent, UDP sockets and goroutines. A client sending
	//     malformed SDP leaked one per request until the process ran out of descriptors.
	//
	//   - anything in the switch. The source used to be registered BEFORE negotiation,
	//     which is worse than a leak: ids are caller-supplied and AddSource overwrites
	//     without checking, so a junk-SDP POST carrying a LIVE broadcast's id displaced
	//     that broadcast's map entry and then — via the cleanup — stopped it and
	//     DetachSource'd every viewer watching it. One request, someone else's stream
	//     black. Registering only on success means a failed offer cannot reach the maps
	//     at all.
	//
	// The compare-and-delete cleanup stays as a backstop for any error path added after
	// AddSource: it can only ever remove the source THIS request published.
	registered := false
	negotiated := false
	defer func() {
		if !negotiated {
			if registered {
				mediaSwitch.RemoveSourceIf(req.ID, src)
			}
			_ = pc.Close()
		}
	}()

	// Set remote description (publisher's offer)
	if err := pc.SetRemoteDescription(withoutRTCPComponent(req.Offer)); err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	// Create answer
	answer, err := pc.CreateAnswer(nil)
	if err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	// Gather ICE candidates
	gatherComplete := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(answer); err != nil {
		http.Error(w, err.Error(), 500)
		return
	}
	waitForCandidates(gatherComplete)

	// Negotiation succeeded — only now does this source become visible to viewers. A
	// programme re-published under the same id replaces the old one, taking over its
	// viewers, recorder and caption tap.
	if isProgrammeSourceID(req.ID) {
		mediaSwitch.ReplaceProgramme(req.ID, src)
	} else {
		mediaSwitch.AddSource(req.ID, src)
	}
	registered = true

	negotiated = true
	jsonReply(w, map[string]any{
		"id":     req.ID,
		"answer": pc.LocalDescription(),
	})
}

// POST /api/viewers/offer — Viewer sends their WebRTC offer
func handleViewerOffer(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID          string                    `json:"id"`
		Offer       webrtc.SessionDescription `json:"offer"`
		SourceID    string                    `json:"source_id"`     // optional: connect to this source immediately
		RelayNodeID string                    `json:"relay_node_id"` // cascade only (R2/M1): see below
	}
	if !decodeBody(w, r, &req) {
		return
	}

	// cascadeSourceID, if this is a cascade offer, resolves to the programme source this
	// viewer must be attached to (B3) once authenticated.
	var cascadeSourceID string

	// R2: a cascade relay's offer carries a cascade capability token, not an ordinary
	// viewer token. wrapViewerOfferAuth has checked its signature and expiry; what is left
	// needs the body: whether the broadcast and the relay the token names are the ones this
	// offer claims (CascadeSource always sends id = "cascade-{switch_source_id}-{relay_node_id}"
	// plus relay_node_id — M1: a per-relay id, not one shared slot per broadcast).
	if claim, ok := cascadeClaimOf(r); ok {
		// req.ID must be exactly "cascade-{sourceID}-{relay_node_id}" where relay_node_id
		// is the body's own declared field — never parsed out of the opaque id string,
		// which would be ambiguous (both the source id and relay ids may contain '-').
		withoutPrefix, isCascade := strings.CutPrefix(req.ID, "cascade-")
		expectedSuffix := "-" + req.RelayNodeID
		sourceID, hasSuffix := strings.CutSuffix(withoutPrefix, expectedSuffix)
		if !isCascade || req.RelayNodeID == "" || !hasSuffix || sourceID == "" {
			// A cascade token on an id that doesn't match the declared relay: the signed
			// claim cannot match what the body asks for.
			authRejectionsTotal.WithLabelValues(rejReasonSubjectMismatch).Inc()
			log.Printf("[auth] rejected %s %s: cascade token on malformed viewer id %q (relay_node_id %q)", r.Method, r.URL.Path, req.ID, req.RelayNodeID)
			http.Error(w, `{"error":"a cascade token requires a cascade-{source_id}-{relay_node_id} viewer id matching relay_node_id"}`, http.StatusUnauthorized)
			return
		}
		if err := claim.matches(sourceID, req.RelayNodeID); err != nil {
			authRejectionsTotal.WithLabelValues(rejReasonSubjectMismatch).Inc()
			log.Printf("[auth] rejected cascade token on %s %s: %v", r.Method, r.URL.Path, err)
			http.Error(w, fmt.Sprintf(`{"error":"%s"}`, err.Error()), http.StatusUnauthorized)
			return
		}
		// Authenticated as THIS relay's cascade viewer for THIS exact broadcast (B3):
		// attach it to the programme source below, after AddViewer, same as the ordinary
		// source_id path.
		cascadeSourceID = sourceID
	} else {
		// FR-347: bind the claimed viewer id to the token subject BEFORE the
		// auto-generated fallback. mm-core already derives the viewer id
		// server-side (`viewer-{stream}-{user}`) and mints a viewer token with
		// sub = that id; until now mm-switch took the body's word for it, so one
		// viewer token could attach to, and displace, another viewer's session.
		bound, err := bindSubject(identityOf(r), req.ID)
		if err != nil {
			authRejectionsTotal.WithLabelValues(rejReasonSubjectMismatch).Inc()
			log.Printf("[auth] rejected %s %s: %v", r.Method, r.URL.Path, err)
			http.Error(w, `{"error":"viewer id does not match the authenticated subject"}`, http.StatusForbidden)
			return
		}
		req.ID = bound

		// FR-347f: the source too — a viewer token opens only its own stream's source.
		// Checked before any PeerConnection exists, so a refusal costs nothing.
		if err := pinViewerSource(identityOf(r), req.SourceID); err != nil {
			authRejectionsTotal.WithLabelValues(rejReasonSourceMismatch).Inc()
			log.Printf("[auth] rejected %s %s: %v", r.Method, r.URL.Path, err)
			http.Error(w, `{"error":"source_id is not the stream this viewer token was issued for"}`, http.StatusForbidden)
			return
		}
	}

	if req.ID == "" {
		req.ID = fmt.Sprintf("viewer-%d", viewerCount.Add(1))
	}

	pc, err := createPeerConnection()
	if err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	viewer, err := NewViewer(req.ID, pc, mediaSwitch)
	if err != nil {
		_ = pc.Close()
		http.Error(w, err.Error(), 500)
		return
	}

	// Same shape as the publish path: register only on success, so a failed offer can
	// neither leak a PeerConnection nor displace/close a viewer that is not ours.
	// RemoveViewerIf (never RemoveViewer) is the backstop for error paths after AddViewer.
	registered := false
	negotiated := false
	defer func() {
		if !negotiated {
			if registered {
				mediaSwitch.RemoveViewerIf(req.ID, viewer)
			}
			_ = pc.Close()
		}
	}()

	// Set remote description (viewer's offer)
	if err := pc.SetRemoteDescription(withoutRTCPComponent(req.Offer)); err != nil {
		http.Error(w, err.Error(), 500)
		return
	}
	if err := viewer.leaveOutUnplayable(); err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	// Create answer
	answer, err := pc.CreateAnswer(nil)
	if err != nil {
		http.Error(w, err.Error(), 500)
		return
	}

	gatherComplete := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(answer); err != nil {
		log.Printf("[viewer:%s] refused: %v", req.ID, err)
		http.Error(w, err.Error(), 500)
		return
	}
	waitForCandidates(gatherComplete)

	mediaSwitch.AddViewer(req.ID, viewer)
	registered = true

	// If a source_id was specified, connect immediately. Must follow AddViewer —
	// SwitchViewer looks the viewer up by id.
	//
	// B3: a cascade offer never sends source_id (by design — the relay doesn't know, and
	// shouldn't need to know, mm-core's source-id convention) but DOES need attaching to
	// the broadcast's programme source, or the relay's PeerConnection completes and
	// registers with nothing subscribed to it: OnTrack never fires and every viewer the
	// relay serves gets zero RTP. cascadeSourceID is set above once the cascade claim
	// has authenticated this exact relay for this exact broadcast.
	// A cascade offer authenticates via the claim-derived cascadeSourceID, which is
	// authoritative: any body source_id is ignored, so a valid token for broadcast A
	// cannot attach this viewer to victim stream B. A failed attach is a 500, never a
	// 200 with zero RTP — the deferred cleanup above removes the viewer and closes
	// the PC because negotiated is still false.
	if cascadeSourceID != "" {
		if err := mediaSwitch.SwitchViewer(req.ID, cascadeSourceID); err != nil {
			log.Printf("[cascade] viewer %s could not attach to source %s: %v", req.ID, cascadeSourceID, err)
			http.Error(w, `{"error":"cascade source unavailable"}`, 500)
			return
		}
	} else if req.SourceID != "" {
		// 200 also without the source: a viewer of a programme waits for it.
		if err := mediaSwitch.SwitchViewerOrWait(req.ID, req.SourceID); err != nil {
			log.Printf("[switch] viewer joined without a source: %v", err)
		}
	}

	negotiated = true
	jsonReply(w, map[string]any{
		"id":     req.ID,
		"answer": pc.LocalDescription(),
	})
}

// DELETE /api/viewers/{id} — Remove viewer
func handleRemoveViewer(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	mediaSwitch.RemoveViewer(id)
	jsonReply(w, map[string]string{"ok": "true"})
}

// GET /api/egress — per-stream cumulative egress, for the billing meter.
//
// mm-core polls this and turns the deltas into idempotent usage events. Two readings
// may only be subtracted when their `epoch` matches: a different epoch means this
// process restarted and the bytes in between are gone (see egress.go).
func handleEgress(w http.ResponseWriter, r *http.Request) {
	jsonReply(w, egressSnapshot(switchRef().ViewerObjects()))
}

// GET /api/viewers — List viewers
func handleListViewers(w http.ResponseWriter, r *http.Request) {
	jsonReply(w, map[string]any{"viewers": mediaSwitch.ListViewers()})
}

// POST /api/switch — Switch a viewer to a different source
func handleSwitch(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ViewerID string `json:"viewer_id"`
		SourceID string `json:"source_id"`
	}
	if !decodeBody(w, r, &req) {
		return
	}

	if err := mediaSwitch.SwitchViewer(req.ViewerID, req.SourceID); err != nil {
		http.Error(w, err.Error(), 404)
		return
	}

	jsonReply(w, map[string]string{"ok": "true", "viewer": req.ViewerID, "source": req.SourceID})
}

// ---------------------------------------------------------------------------
// Recording handlers
// ---------------------------------------------------------------------------

// recordingsDir is the on-disk root for finalised + in-progress
// .webm files. Matches the LiveKit egress mount in docker-compose
// so existing playback URL resolution (`/_mm/recordings/{file}`) keeps
// working.
//
// A variable so tests can use a folder of their own.
var recordingsDir = "/data/recordings"

// whipCodecWait is how long a record start waits for the video of an encoder that is connecting.
const whipCodecWait = 2 * time.Second

// POST /api/sources/{id}/record — start a new recording for a source, or continue the one
// that is running or paused. Which one is the caller's to say, and it is checked.
//
// Body: { "recording_id": "<id>", "captions": bool }
//
// 200 {"id", "recording_id", "state": "recording", "path", "video_codec"}: it is being recorded
// now. video_codec is that of its file, "VP8" or "H264", and never changes. An H.264 file is for
// making the MP4 from, not for players.
// Without a recording_id a recording that is there is continued, whichever it is (callers
// from before the id was always sent); without a recording that is a 400.
//
// 409 {"error":"recording_id_mismatch","recording_id"}: another recording is running or
// paused, the one named here. Nothing is changed.
// 409 {"error":"recording_failed","recording_id"}: the recorder of this id gave up, and has now
// been dropped. Use another id.
// 409 {"error":"recording_exists"}: this id has a file already, and nothing more goes into it:
// the recording was closed when its source was removed (which may be back by now), or the
// switch was restarted. Use another id.
// 409 {"error":"recording_in_use"}: the files of this id are being deleted.
// 422 {"error":"unsupported_codec"}: the stream's video is neither VP8 nor H.264.
// 422 {"error":"b_frames"}: its encoder sends pictures out of order. The recording would not
// play; nor do viewers see the live picture as it should be.
func handleStartOrResumeRecording(w http.ResponseWriter, r *http.Request) {
	sourceID := r.PathValue("id")
	if sourceID == "" {
		http.Error(w, "source id required", 400)
		return
	}
	var req struct {
		RecordingID string `json:"recording_id"`
		// Captions carries the streamer's effective opt-in, computed by
		// mm-core from the per-stream override + creator default. Absent
		// (old core) means off: taps never start without explicit consent.
		Captions bool `json:"captions"`
	}
	if !decodeOptionalBody(w, r, &req) {
		return
	}
	if req.RecordingID != "" && !validRecordingID(req.RecordingID) {
		http.Error(w, "bad recording_id", 400)
		return
	}

	ms := switchRef()
	// One at a time per source, so that a second press finds the recorder of the first.
	unlock, ok := ms.recordLocks.lock(r.Context(), sourceID)
	if !ok {
		return // the caller has left
	}
	defer unlock()

	started := func(rec *WebMRecorder) {
		jsonReply(w, map[string]string{
			"id":           sourceID,
			"recording_id": rec.ID(),
			"state":        string(RecordingActive),
			"path":         rec.Path(),
			"video_codec":  rec.VideoCodec(),
		})
	}
	if rec := ms.GetRecorder(sourceID); rec != nil {
		if src, ok := ms.GetSource(sourceID).(*WebRTCSource); ok && rec.Open() {
			rec.checkCodecOf(src)
		}
		another := req.RecordingID != "" && req.RecordingID != rec.ID()
		switch {
		case another && rec.Open():
			refuseRecording(w, "recording_id_mismatch", rec.ID())
			return
		case !another && rec.Resume():
			if _, live := ms.recordsLive(sourceID, rec); !live {
				// Its source is being removed, and the recording closed with it (removeSource).
				http.Error(w, "source not found", 404)
				return
			}
			// A resume never clears consent, but a tap may be missing (e.g. it
			// started before the flag arrived): re-attach when opted in, and
			// open a new recording window so paused speech stays out of the VTT.
			ms.attachCaptionsTo(sourceID, rec)
			started(rec)
			return
		}
		// It failed or was closed. Its files are free as soon as nothing writes them.
		ms.UnregisterRecorder(sourceID, rec)
		if req.RecordingID == rec.ID() {
			if rec.endedWell() {
				http.Error(w, `{"error":"recording_exists"}`, http.StatusConflict)
			} else {
				refuseRecording(w, "recording_failed", rec.ID())
			}
			return
		}
	}

	// Start path — need a recording ID for the file name.
	if req.RecordingID == "" {
		http.Error(w, "recording_id required for new recording", 400)
		return
	}
	src := ms.GetSource(sourceID)
	if src == nil {
		http.Error(w, "source not found", 404)
		return
	}
	wsrc, ok := src.(*WebRTCSource)
	if !ok {
		http.Error(w, "source is not a webrtc source — recording only "+
			"supported for direct-publish sources", 400)
		return
	}
	if wsrc.whip {
		// The encoder has just connected, perhaps. A file is for one codec, so it is worth waiting.
		wsrc.awaitVideoCodec(r.Context(), whipCodecWait)
	}
	// Held until the recorder has closed its file.
	release, ok := recordingsInUse.hold(req.RecordingID)
	if !ok {
		http.Error(w, `{"error":"recording_in_use"}`, http.StatusConflict)
		return
	}
	if !wsrc.recordable() {
		release()
		http.Error(w, `{"error":"unsupported_codec"}`, http.StatusUnprocessableEntity)
		return
	}
	if wsrc.bFrames.Load() {
		release()
		http.Error(w, `{"error":"`+refusedBFrames+`"}`, http.StatusUnprocessableEntity)
		return
	}
	path := filepath.Join(recordingsDir, req.RecordingID+".webm")
	rec, err := NewWebMRecorder(req.RecordingID, path, wsrc, func() {
		// The captions first: their file is one of the recording's.
		ms.EndCaptionRecording(sourceID, req.RecordingID)
		release()
	})
	if err != nil {
		release()
		if errors.Is(err, errRecordingExists) {
			http.Error(w, `{"error":"recording_exists"}`, http.StatusConflict)
			return
		}
		recorderWriteErrorsTotal.Inc()
		// The answer names no id or path: mm-core searches the text for "404".
		log.Printf("[recorder:%s] could not start: %v", req.RecordingID, err)
		http.Error(w, `{"error":"could not create the recording"}`, 500)
		return
	}
	// Moves the recorder on if a re-publish replaced wsrc since GetSource above.
	if !ms.registerRecorderOn(sourceID, rec, wsrc) {
		rec.discard("its source was removed")
		http.Error(w, "source not found", 404)
		return
	}
	// Consent rides the record-start call so the tap decision needs no
	// extra round trip (see SetCaptionFlag). Binding an already-running
	// live tap opens the recording window at the current tap clock, so
	// pre-record speech stays live-only.
	ms.SetCaptionFlag(sourceID, req.Captions)
	ms.attachCaptionsTo(sourceID, rec)
	if !rec.Open() {
		// The first packets already ended it, with a video that cannot be recorded for example.
		ms.UnregisterRecorder(sourceID, rec)
		rec.discard("it ended while it was starting")
		refuseRecording(w, "recording_failed", rec.ID())
		return
	}
	started(rec)
}

// refuseRecording answers 409 with the recording the refusal is about.
func refuseRecording(w http.ResponseWriter, reason, recordingID string) {
	http.Error(w, fmt.Sprintf(`{"error":%q,"recording_id":%q}`, reason, recordingID), http.StatusConflict)
}

// POST /api/sources/{id}/captions — set the live-captions consent for a
// source. mm-core calls this at stream start (before publish completes),
// when the streamer toggles captions mid-stream, and consent also rides
// record-start. Body: { "on": true }. Consent is stored even when the
// source is not registered yet — the tap attaches on source registration
// — so launch-time opt-in captions without waiting for the record press.
// Starting/stopping the tap is idempotent; stopping keeps persisted
// finals and closed windows for finalise.
func handleSourceCaptions(w http.ResponseWriter, r *http.Request) {
	sourceID := r.PathValue("id")
	if sourceID == "" {
		http.Error(w, "source id required", 400)
		return
	}
	var req struct {
		On bool `json:"on"`
	}
	if !decodeOptionalBody(w, r, &req) {
		return
	}
	mediaSwitch.SetCaptionFlag(sourceID, req.On)
	if req.On {
		mediaSwitch.attachCaptionsTo(sourceID, mediaSwitch.GetRecorder(sourceID))
	} else {
		mediaSwitch.StopCaptionTap(sourceID)
	}
	jsonReply(w, map[string]any{
		"id":       sourceID,
		"captions": req.On,
	})
}

// DELETE /api/sources/{id}/record — pause the active recording.
// Idempotent.
func handlePauseRecording(w http.ResponseWriter, r *http.Request) {
	sourceID := r.PathValue("id")
	ms := switchRef()
	// Not while a recording is closed and the next one starts: the captions below are found
	// by the source, and would be those of the next one.
	unlock, ok := ms.recordLocks.lock(r.Context(), sourceID)
	if !ok {
		return // the caller has left
	}
	defer unlock()
	rec := ms.GetRecorder(sourceID)
	if rec == nil {
		http.Error(w, "no active recording", 404)
		return
	}
	rec.Pause()
	// The tap keeps running for the live overlay; only the recording
	// window closes so paused speech stays out of the VTT.
	ms.PauseCaptionRecording(sourceID)
	jsonReply(w, map[string]string{
		"id":    sourceID,
		"state": string(rec.State()),
	})
}

// POST /api/sources/{id}/pause — hold the programme for the host. 200 with the reason in
// force (a repeat, or a programme already held because its publisher is gone, keeps the
// first reason); 404 for an unknown source; 400 for a source that is not a programme.
func handlePauseSource(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	reason, err := switchRef().HoldProgramme(id, nil, holdByHost)
	switch {
	case errors.Is(err, errNoSource):
		http.Error(w, err.Error(), http.StatusNotFound)
		return
	case errors.Is(err, errNotProgramme):
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	jsonReply(w, map[string]any{"id": id, "paused": true, "reason": reason})
}

// POST /api/sources/{id}/move — move every viewer of the programme off
// this node (drain or failure). Viewers with the mm-control channel are
// told {"type":"move"} first so they rejoin at once on a healthy node;
// the rest are hung up on and rejoin through their normal poll. 200 with
// the moved count; 404 for an unknown source; 400 for a non-programme.
func handleMoveSource(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	var body struct {
		Reason string `json:"reason"`
	}
	if !decodeOptionalBody(w, r, &body) {
		return
	}
	moved, err := switchRef().MoveProgramme(id, body.Reason)
	switch {
	case errors.Is(err, errNoSource):
		http.Error(w, err.Error(), http.StatusNotFound)
		return
	case errors.Is(err, errNotProgramme):
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	jsonReply(w, map[string]any{"id": id, "moved": moved, "reason": body.Reason})
}

// POST /api/sources/{id}/record/finalise — close the recording and
// drop it from the registry. Called by mm-core on stream end.
//
// Optional body: { "recording_id": "<id>" }. With it only that recording is closed: 409
// {"error":"recording_id_mismatch","recording_id"} names the one that is running instead,
// and nothing is changed. Without it, whichever is there.
//
// Returns the recorder's actual state: "finished" on a clean close,
// "failed" if the recording previously died (panic / write errors) —
// Finalise preserves the failed state so the control plane can stop
// flipping such rows to 'ready'.
func handleFinaliseRecording(w http.ResponseWriter, r *http.Request) {
	sourceID := r.PathValue("id")
	var req struct {
		RecordingID string `json:"recording_id"`
	}
	if !decodeOptionalBody(w, r, &req) {
		return
	}
	ms := switchRef()
	unlock, ok := ms.recordLocks.lock(r.Context(), sourceID)
	if !ok {
		return // the caller has left
	}
	defer unlock()
	rec := ms.GetRecorder(sourceID)
	if rec != nil && req.RecordingID != "" && req.RecordingID != rec.ID() {
		if rec.Open() {
			refuseRecording(w, "recording_id_mismatch", rec.ID())
			return
		}
		rec = nil // one that is over already; it stays, for whoever asks about it
	}
	if rec == nil {
		http.Error(w, "no active recording", 404)
		return
	}
	// The captions file is written after Finalise, so the files stay held until the end. The
	// recorder's own hold is gone once it has closed its file.
	release, ok := recordingsInUse.hold(rec.ID())
	if !ok {
		// It was closed before, and the files are already being deleted.
		ms.UnregisterRecorder(sourceID, rec)
		http.Error(w, "no active recording", 404)
		return
	}
	defer release()
	path := rec.Path()
	rec.Finalise()
	ms.UnregisterRecorder(sourceID, rec)
	resp := map[string]any{
		"id":           sourceID,
		"recording_id": rec.ID(),
		"state":        string(rec.State()),
		"path":         path,
	}
	// Live finals collected by the captions tap are rendered to a VTT
	// sidecar here (next to the .webm, where nginx serves it) so mm-core
	// only marks the caption row ready — no re-transcription. Only speech
	// inside a closed recording window is kept (pre-record and paused
	// speech stays live-only) and times shift to record-start origin.
	// Absent when the stream never opted into live captions or nothing
	// was recorded while opted in (VOD worker path unchanged).
	ms.EndCaptionRecording(sourceID, rec.ID()) // closes any open window
	if key, err := renderLiveVTT(rec.ID(), rec.Lead()); err != nil {
		log.Printf("[live-captions:%s] VTT sidecar failed: %v", sourceID, err)
	} else if key != "" {
		resp["live_vtt"] = map[string]string{
			"recording_id": rec.ID(),
			"storage_key":  key,
		}
	}
	jsonReply(w, resp)
}

// GET /api/recordings/{id}/mp4 — MP4 transcode state for a
// finalised recording. Polled by mm-core, which owns the
// mm_recordings.mp4_status column. Backed by the in-memory
// registry with a disk fallback (survives restarts).
func handleMP4Status(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validRecordingID(id) {
		http.Error(w, "bad recording id", 400)
		return
	}
	status, meta := mp4StatusOf(id)
	resp := map[string]any{"id": id, "status": status}
	// Hand mm-core the finalised file size + playback duration so it can
	// persist size_bytes / duration_ms (NULL otherwise — see recMetaEntry).
	if meta.sizeBytes >= 0 {
		resp["size_bytes"] = meta.sizeBytes
	}
	if meta.durationMs >= 0 {
		resp["duration_ms"] = meta.durationMs
	}
	jsonReply(w, resp)
}

// ---------------------------------------------------------------------------
// Relay handlers
// ---------------------------------------------------------------------------

// POST /api/relay/create — Create a relay: subscribes to a source, publishes into a LiveKit room
func handleCreateRelay(w http.ResponseWriter, r *http.Request) {
	var req struct {
		ID        string `json:"id"`
		SourceID  string `json:"source_id"` // source to forward
		URL       string `json:"url"`       // LiveKit URL for the relay room
		APIKey    string `json:"api_key"`
		APISecret string `json:"api_secret"`
		RoomName  string `json:"room_name"` // relay room (viewers connect here)
		Identity  string `json:"identity"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.ID == "" || req.URL == "" || req.RoomName == "" {
		http.Error(w, "id, url, and room_name required", 400)
		return
	}
	if req.Identity == "" {
		req.Identity = "mm-relay"
	}

	relay, err := NewRelay(req.ID, req.URL, req.APIKey, req.APISecret, req.RoomName, req.Identity)
	if err != nil {
		http.Error(w, fmt.Sprintf("relay creation failed: %v", err), 500)
		return
	}

	// If source_id specified, switch to it immediately
	if req.SourceID != "" {
		mediaSwitch.mu.RLock()
		if src, ok := mediaSwitch.sources[req.SourceID]; ok {
			relay.SwitchSource(req.SourceID, src)
		}
		mediaSwitch.mu.RUnlock()
	}

	relays.Lock()
	relays.m[req.ID] = relay
	relays.Unlock()

	jsonReply(w, map[string]string{"id": req.ID, "room": req.RoomName, "status": "active"})
}

// POST /api/relay/switch — Switch what a relay is forwarding
func handleRelaySwitch(w http.ResponseWriter, r *http.Request) {
	var req struct {
		RelayID  string `json:"relay_id"`
		SourceID string `json:"source_id"`
	}
	if !decodeBody(w, r, &req) {
		return
	}

	relays.RLock()
	relay, ok := relays.m[req.RelayID]
	relays.RUnlock()
	if !ok {
		http.Error(w, "relay not found", 404)
		return
	}

	mediaSwitch.mu.RLock()
	src, ok := mediaSwitch.sources[req.SourceID]
	mediaSwitch.mu.RUnlock()
	if !ok {
		http.Error(w, "source not found", 404)
		return
	}

	relay.SwitchSource(req.SourceID, src)
	jsonReply(w, map[string]string{"ok": "true", "relay": req.RelayID, "source": req.SourceID})
}

// DELETE /api/relay/{id} — Delete a relay
func handleDeleteRelay(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	relays.Lock()
	if relay, ok := relays.m[id]; ok {
		relay.Close()
		delete(relays.m, id)
	}
	relays.Unlock()
	jsonReply(w, map[string]string{"ok": "true"})
}

// GET /api/relays — List relays
func handleListRelays(w http.ResponseWriter, r *http.Request) {
	relays.RLock()
	defer relays.RUnlock()
	var list []map[string]string
	for id, relay := range relays.m {
		list = append(list, map[string]string{
			"id":             id,
			"current_source": relay.CurrentSourceID(),
		})
	}
	jsonReply(w, map[string]any{"relays": list})
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// newInterceptorRegistry builds the interceptor chain every mm-switch PeerConnection
// gets. It is its own function so tests can drive the exact chain production uses.
func newInterceptorRegistry(m *webrtc.MediaEngine) (*interceptor.Registry, error) {
	i := &interceptor.Registry{}
	intervalPliFactory, err := intervalpli.NewReceiverInterceptor()
	if err != nil {
		return nil, err
	}
	i.Add(intervalPliFactory)

	// Before pion's NACK responder: see resend_limit.go.
	i.Add(resendLimitFactory{share: resendShare})

	// What webrtc.RegisterDefaultInterceptors does, in its order, without its statistics:
	// those cost time for every packet to every viewer, and nothing here reads them.
	if err := webrtc.ConfigureNack(m, i); err != nil {
		return nil, err
	}
	if err := webrtc.ConfigureRTCPReports(i); err != nil {
		return nil, err
	}
	if err := webrtc.ConfigureSimulcastExtensionHeaders(m); err != nil {
		return nil, err
	}
	if err := webrtc.ConfigureTWCCSender(m, i); err != nil {
		return nil, err
	}
	return i, nil
}

// tuneICEGathering adjusts candidate gathering on every peer connection this process
// creates. It does nothing here: the switch gathers on every interface, as it always
// has. It exists for the tests, which run both ends of a connection in one process and
// replace it so that ICE does not depend on the host's interfaces (see TestMain).
var tuneICEGathering = func(*webrtc.SettingEngine) {}

func createPeerConnection() (*webrtc.PeerConnection, error) {
	m := &webrtc.MediaEngine{}
	if err := m.RegisterDefaultCodecs(); err != nil {
		return nil, err
	}

	i, err := newInterceptorRegistry(m)
	if err != nil {
		return nil, err
	}

	// Configure ICE with public IP and port range for Docker
	settingEngine := webrtc.SettingEngine{}
	if ip := os.Getenv("MM_SWITCH_PUBLIC_IP"); ip != "" {
		settingEngine.SetNAT1To1IPs([]string{ip}, webrtc.ICECandidateTypeHost)
	}
	applyICETransport(&settingEngine)
	tuneICEGathering(&settingEngine)

	// Fast cleanup of dead connections:
	// - Disconnect timeout: 3s (default 5s) — fail faster on lost peer
	// - Fail timeout: 5s (default 25s) — release resources quickly
	// - Keepalive interval: 1s — detect dead peers sooner
	settingEngine.SetICETimeouts(
		3*time.Second,
		5*time.Second,
		1*time.Second,
	)

	api := webrtc.NewAPI(
		webrtc.WithMediaEngine(m),
		webrtc.WithInterceptorRegistry(i),
		webrtc.WithSettingEngine(settingEngine),
	)
	return api.NewPeerConnection(apiConfig)
}

func jsonReply(w http.ResponseWriter, data any) {
	w.Header().Set("Content-Type", "application/json")
	json.NewEncoder(w).Encode(data)
}

func corsMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Access-Control-Allow-Origin", "*")
		w.Header().Set("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, OPTIONS")
		w.Header().Set("Access-Control-Allow-Headers", "Content-Type, Authorization")
		if r.Method == "OPTIONS" {
			w.WriteHeader(204)
			return
		}
		next.ServeHTTP(w, r)
	})
}

// stunServerFromEnv is the STUN server that tells this server its public address. An empty
// MM_SWITCH_STUN means none; without the variable it is the default.
func stunServerFromEnv() string {
	if v, set := os.LookupEnv("MM_SWITCH_STUN"); set {
		return strings.TrimSpace(v)
	}
	return "stun:stun.l.google.com:19302"
}

// gatherLimit bounds the wait for this server's own addresses. A variable for the tests.
var gatherLimit = 5 * time.Second

// waitForCandidates waits until the peer connection has found its addresses, for at most
// gatherLimit. After that the caller goes on with those found so far, which its
// LocalDescription holds.
func waitForCandidates(gatherComplete <-chan struct{}) {
	select {
	case <-gatherComplete:
	case <-time.After(gatherLimit):
		log.Printf("[ice] not every address was found within %s, using those found so far", gatherLimit)
	}
}

func envOr(key, fallback string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return fallback
}
