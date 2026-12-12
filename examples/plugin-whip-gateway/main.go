// Command plugin-whip-gateway publishes a local RTP feed (H.264 + Opus) into
// MatrixMedia over WHIP (RFC 9725). It is the reference ingest plugin for
// plugin contract v1.0 (contracts/plugin/v1/ingest.md).
//
// An encoder (feed.sh runs ffmpeg) sends RTP to two local UDP ports. This
// program does the WebRTC side with pion: full ICE, DTLS-SRTP, NACK, RTCP.
//
// Lifecycle:
//
//  1. Wait until video RTP arrives. A successful publish makes the creator
//     go live, so nothing is published before there is something to show.
//  2. POST the SDP offer (after ICE gathering completes) to MM_WHIP_URL with
//     "Authorization: Bearer <MM_KEY>". Expect 201 Created and a Location.
//  3. Forward RTP until SIGINT/SIGTERM, until the feed has been silent for
//     IDLE_TIMEOUT seconds, or until the media connection fails.
//  4. DELETE the session URL and close the connection. That ends the
//     broadcast.
//
// Environment:
//
//	MM_WHIP_URL   required  WHIP endpoint, e.g. https://matrix.example.org/_mm/switch/whip
//	MM_KEY        required  ingest key: mm_live_ + 64 lowercase hex. Never printed.
//	VIDEO_PORT    optional  local UDP port for H.264 RTP (default 5004)
//	AUDIO_PORT    optional  local UDP port for Opus RTP (default 5006)
//	IDLE_TIMEOUT  optional  seconds without video before the broadcast is ended (default 15)
//
// Exit codes:
//
//	0  stopped by a signal or because the feed stopped; the broadcast was ended
//	1  internal error
//	2  configuration or local setup error: fix it and run again
//	3  the server refused the publish: retrying will not help until the key,
//	   the URL or the server changes
//	4  temporary failure (network, 409, 502, media connection): retry after a pause
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"regexp"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

const (
	exitOK       = 0
	exitInternal = 1
	exitConfig   = 2
	exitRefused  = 3
	exitRetry    = 4

	defaultVideoPort   = 5004
	defaultAudioPort   = 5006
	defaultIdleSeconds = 15

	gatherTimeout  = 10 * time.Second
	postTimeout    = 30 * time.Second // the server gathers its ICE candidates before it answers
	connectTimeout = 20 * time.Second
	deleteTimeout  = 5 * time.Second
	maxAnswerBytes = 64 << 10
	rtpBufferBytes = 1600
)

// keyShape is the plugin contract v1.0 ingest key format. Non-ingest labelled
// keys start with mm_key_ and cannot publish.
var keyShape = regexp.MustCompile(`^mm_live_[0-9a-f]{64}$`)

var logger = log.New(os.Stderr, "gateway: ", log.LstdFlags)

// httpClient never follows redirects, so the key is only ever sent to the
// exact URL in MM_WHIP_URL.
var httpClient = &http.Client{
	CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
}

// exitError carries the process exit code with the message for the user.
type exitError struct {
	code int
	msg  string
}

func (e *exitError) Error() string { return e.msg }

func fail(code int, format string, args ...any) error {
	return &exitError{code: code, msg: fmt.Sprintf(format, args...)}
}

type config struct {
	whipURL     *url.URL
	key         string
	videoPort   int
	audioPort   int
	idleTimeout time.Duration
}

func main() {
	os.Exit(run())
}

func run() int {
	cfg, err := loadConfig(os.Getenv)
	if err != nil {
		return report(err)
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	go func() {
		// After the first signal, restore the default handling so a second
		// Ctrl-C quits at once instead of waiting for the DELETE.
		<-ctx.Done()
		stop()
	}()
	return report(publish(ctx, cfg))
}

func report(err error) int {
	if err == nil {
		return exitOK
	}
	var ee *exitError
	if errors.As(err, &ee) {
		logger.Printf("error: %s", ee.msg)
		return ee.code
	}
	logger.Printf("error: %v", err)
	return exitInternal
}

// loadConfig validates the environment. Messages never include MM_KEY, and
// never include MM_WHIP_URL when it might contain a key.
func loadConfig(getenv func(string) string) (*config, error) {
	var problems []string
	rawURL := strings.TrimSpace(getenv("MM_WHIP_URL"))
	key := strings.TrimSpace(getenv("MM_KEY"))

	if key == "" {
		problems = append(problems, "MM_KEY is not set: mint an ingest key (scope ingest.publish) in the dashboard and export it")
	} else if !keyShape.MatchString(key) {
		if strings.HasPrefix(key, "mm_key_") {
			problems = append(problems, "MM_KEY is a non-ingest key (mm_key_...): publishing needs a key with the ingest.publish scope (mm_live_...)")
		} else {
			problems = append(problems, "MM_KEY does not look like an ingest key: expected mm_live_ followed by 64 lowercase hex characters (check for a truncated copy or stray quotes)")
		}
	}

	var whipURL *url.URL
	if rawURL == "" {
		problems = append(problems, "MM_WHIP_URL is not set (example: https://matrix.example.org/_mm/switch/whip)")
	} else if u, msg := parseWHIPURL(rawURL, key); msg != "" {
		problems = append(problems, msg)
	} else {
		whipURL = u
	}

	videoPort, msg := portFromEnv(getenv, "VIDEO_PORT", defaultVideoPort)
	if msg != "" {
		problems = append(problems, msg)
	}
	audioPort, msg := portFromEnv(getenv, "AUDIO_PORT", defaultAudioPort)
	if msg != "" {
		problems = append(problems, msg)
	}
	if videoPort > 0 && audioPort > 0 && abs(videoPort-audioPort) < 2 {
		problems = append(problems, "VIDEO_PORT and AUDIO_PORT must be at least 2 apart: ffmpeg sends RTCP to port+1")
	}

	idle := defaultIdleSeconds
	if v := strings.TrimSpace(getenv("IDLE_TIMEOUT")); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil || n < 1 || n > 3600 {
			problems = append(problems, "IDLE_TIMEOUT must be a whole number of seconds from 1 to 3600")
		} else {
			idle = n
		}
	}

	if len(problems) > 0 {
		return nil, fail(exitConfig, "invalid configuration:\n  - %s", strings.Join(problems, "\n  - "))
	}
	return &config{
		whipURL:     whipURL,
		key:         key,
		videoPort:   videoPort,
		audioPort:   audioPort,
		idleTimeout: time.Duration(idle) * time.Second,
	}, nil
}

// parseWHIPURL returns the endpoint URL, or a message that does not repeat
// the URL (it may hold a key by mistake).
func parseWHIPURL(raw, key string) (*url.URL, string) {
	if strings.Contains(raw, "mm_live_") || strings.Contains(raw, "mm_key_") ||
		(key != "" && strings.Contains(raw, key)) {
		return nil, "MM_WHIP_URL must not contain a key (the /whip/<key> form leaks it into proxy logs): put the key in MM_KEY only"
	}
	u, err := url.Parse(raw)
	if err != nil {
		return nil, "MM_WHIP_URL is not a valid URL"
	}
	if u.User != nil {
		return nil, "MM_WHIP_URL must not contain a user name or password"
	}
	if u.RawQuery != "" || u.Fragment != "" {
		return nil, "MM_WHIP_URL must not have a query string or fragment"
	}
	if u.Host == "" {
		return nil, "MM_WHIP_URL has no host (example: https://matrix.example.org/_mm/switch/whip)"
	}
	switch u.Scheme {
	case "https":
	case "http":
		if !isLoopback(u.Hostname()) {
			return nil, "MM_WHIP_URL must use https:// (plain http is allowed only for localhost): the key would travel unencrypted"
		}
	default:
		return nil, "MM_WHIP_URL must start with https://"
	}
	u.Path = strings.TrimRight(u.Path, "/")
	u.RawPath = ""
	return u, ""
}

func isLoopback(host string) bool {
	if host == "localhost" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

func portFromEnv(getenv func(string) string, name string, def int) (int, string) {
	v := strings.TrimSpace(getenv(name))
	if v == "" {
		return def, ""
	}
	n, err := strconv.Atoi(v)
	if err != nil || n < 1 || n > 65534 {
		return 0, name + " must be a port number from 1 to 65534"
	}
	return n, ""
}

func abs(n int) int {
	if n < 0 {
		return -n
	}
	return n
}

// publish runs one broadcast from feed detection to teardown.
func publish(ctx context.Context, cfg *config) error {
	video, err := listenRTP(cfg.videoPort, "VIDEO_PORT")
	if err != nil {
		return err
	}
	defer video.Close()
	audio, err := listenRTP(cfg.audioPort, "AUDIO_PORT")
	if err != nil {
		return err
	}
	defer audio.Close()

	pc, videoTrack, audioTrack, err := newPeerConnection()
	if err != nil {
		return fmt.Errorf("setting up WebRTC: %w", err)
	}
	defer func() {
		if err := pc.Close(); err != nil {
			logger.Printf("warning: closing the media connection: %v", err)
		}
	}()

	states := make(chan webrtc.PeerConnectionState, 32)
	pc.OnConnectionStateChange(func(s webrtc.PeerConnectionState) {
		select {
		case states <- s:
		default: // never block pion's callback goroutine
		}
	})

	// The forwarders run from the start. Until the connection is up, pion
	// drops what they write, so no stale media is queued for the server.
	var lastVideo atomic.Int64
	fwdErr := make(chan error, 2)
	fctx, cancelFwd := context.WithCancel(ctx)
	defer cancelFwd()
	go forward(fctx, video, videoTrack, &lastVideo, fwdErr)
	go forward(fctx, audio, audioTrack, nil, fwdErr)

	logger.Printf("waiting for the feed: H.264 RTP on 127.0.0.1:%d, Opus RTP on 127.0.0.1:%d (start feed.sh)", cfg.videoPort, cfg.audioPort)
	if err := waitForFeed(ctx, &lastVideo, fwdErr); err != nil {
		return err
	}
	if ctx.Err() != nil {
		logger.Printf("stopped before the feed arrived; nothing was published")
		return nil
	}

	offer, err := pc.CreateOffer(nil)
	if err != nil {
		return fmt.Errorf("creating the SDP offer: %w", err)
	}
	gathered := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(offer); err != nil {
		return fmt.Errorf("applying the SDP offer: %w", err)
	}
	select {
	case <-gathered:
	case <-time.After(gatherTimeout):
		return fail(exitRetry, "ICE candidate gathering did not finish within %s", gatherTimeout)
	case <-ctx.Done():
		logger.Printf("stopped before publishing; nothing was published")
		return nil
	}

	logger.Printf("feed detected; publishing to %s", cfg.whipURL.Host)
	// The POST is not tied to ctx: once it is sent the server may create a
	// session, and only the answer tells us which session to DELETE.
	answer, session, err := postOffer(cfg, pc.LocalDescription().SDP)
	if session != nil {
		// The server created a session, so the creator is live: every return
		// path from here ends it (this runs before the deferred pc.Close).
		defer endSession(session)
	}
	if err != nil {
		return err
	}

	if err := pc.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: answer}); err != nil {
		return fail(exitRefused, "the server's SDP answer could not be applied: %v", err)
	}

	if err := waitConnected(ctx, states, fwdErr); err != nil {
		return err
	}
	if ctx.Err() != nil {
		logger.Printf("stopping")
		return nil
	}
	logger.Printf("live: forwarding the feed (Ctrl-C to stop)")

	idleCheck := time.NewTicker(time.Second)
	defer idleCheck.Stop()
	for {
		select {
		case <-ctx.Done():
			logger.Printf("stopping")
			return nil
		case s := <-states:
			switch s {
			case webrtc.PeerConnectionStateDisconnected:
				logger.Printf("warning: media connection interrupted; waiting for it to recover")
			case webrtc.PeerConnectionStateConnected:
				logger.Printf("media connection recovered")
			case webrtc.PeerConnectionStateFailed, webrtc.PeerConnectionStateClosed:
				return fail(exitRetry, "lost the media connection to the server")
			}
		case err := <-fwdErr:
			return err
		case <-idleCheck.C:
			if silent := time.Since(time.Unix(0, lastVideo.Load())); silent > cfg.idleTimeout {
				logger.Printf("no video for %s: the feed stopped, ending the broadcast", silent.Truncate(time.Second))
				return nil
			}
		}
	}
}

func listenRTP(port int, name string) (*net.UDPConn, error) {
	conn, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: port})
	if err != nil {
		return nil, fail(exitConfig, "cannot listen on 127.0.0.1:%d (%s): %v", port, name, err)
	}
	return conn, nil
}

// newPeerConnection builds a send-only connection with one H.264 and one
// Opus track. The codec parameters match what feed.sh produces.
func newPeerConnection() (*webrtc.PeerConnection, *webrtc.TrackLocalStaticRTP, *webrtc.TrackLocalStaticRTP, error) {
	videoCodec := webrtc.RTPCodecCapability{
		MimeType:    webrtc.MimeTypeH264,
		ClockRate:   90000,
		SDPFmtpLine: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
		RTCPFeedback: []webrtc.RTCPFeedback{
			{Type: "nack"}, {Type: "nack", Parameter: "pli"}, {Type: "ccm", Parameter: "fir"},
		},
	}
	audioCodec := webrtc.RTPCodecCapability{
		MimeType:    webrtc.MimeTypeOpus,
		ClockRate:   48000,
		Channels:    2,
		SDPFmtpLine: "minptime=10;useinbandfec=1",
	}

	m := &webrtc.MediaEngine{}
	if err := m.RegisterCodec(webrtc.RTPCodecParameters{RTPCodecCapability: videoCodec, PayloadType: 102}, webrtc.RTPCodecTypeVideo); err != nil {
		return nil, nil, nil, err
	}
	if err := m.RegisterCodec(webrtc.RTPCodecParameters{RTPCodecCapability: audioCodec, PayloadType: 111}, webrtc.RTPCodecTypeAudio); err != nil {
		return nil, nil, nil, err
	}
	registry := &interceptor.Registry{}
	if err := webrtc.RegisterDefaultInterceptors(m, registry); err != nil {
		return nil, nil, nil, err
	}
	api := webrtc.NewAPI(webrtc.WithMediaEngine(m), webrtc.WithInterceptorRegistry(registry))

	pc, err := api.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		return nil, nil, nil, err
	}
	videoTrack, err := webrtc.NewTrackLocalStaticRTP(videoCodec, "video", "mm-gateway")
	if err != nil {
		_ = pc.Close()
		return nil, nil, nil, err
	}
	audioTrack, err := webrtc.NewTrackLocalStaticRTP(audioCodec, "audio", "mm-gateway")
	if err != nil {
		_ = pc.Close()
		return nil, nil, nil, err
	}
	for _, track := range []webrtc.TrackLocal{videoTrack, audioTrack} {
		tr, err := pc.AddTransceiverFromTrack(track, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionSendonly})
		if err != nil {
			_ = pc.Close()
			return nil, nil, nil, err
		}
		// Read RTCP so the NACK and report interceptors see it. The loop
		// ends when the connection closes.
		go func(sender *webrtc.RTPSender) {
			buf := make([]byte, 1500)
			for {
				if _, _, err := sender.Read(buf); err != nil {
					return
				}
			}
		}(tr.Sender())
	}
	return pc, videoTrack, audioTrack, nil
}

// forward copies RTP packets from a local UDP socket into a WebRTC track.
// When last is not nil it records the time of the latest packet.
func forward(ctx context.Context, conn *net.UDPConn, track *webrtc.TrackLocalStaticRTP, last *atomic.Int64, errc chan<- error) {
	buf := make([]byte, rtpBufferBytes)
	rb := rebaser{clockRate: track.Codec().ClockRate}
	var pkt rtp.Packet
	for ctx.Err() == nil {
		if err := conn.SetReadDeadline(time.Now().Add(500 * time.Millisecond)); err != nil {
			errc <- fmt.Errorf("reading %s RTP: %w", track.Kind(), err)
			return
		}
		n, _, err := conn.ReadFromUDP(buf)
		if err != nil {
			var ne net.Error
			if errors.As(err, &ne) && ne.Timeout() {
				continue
			}
			if ctx.Err() == nil {
				errc <- fmt.Errorf("reading %s RTP: %w", track.Kind(), err)
			}
			return
		}
		if !isRTP(buf[:n]) || pkt.Unmarshal(buf[:n]) != nil {
			continue
		}
		now := time.Now()
		if last != nil {
			last.Store(now.UnixNano())
		}
		rb.rewrite(&pkt, now)
		if err := track.WriteRTP(&pkt); err != nil && !errors.Is(err, io.ErrClosedPipe) {
			errc <- fmt.Errorf("sending %s: %w", track.Kind(), err)
			return
		}
	}
}

// rebaser keeps outgoing sequence numbers and timestamps continuous when the
// encoder restarts. Each ffmpeg run starts a new SSRC with random sequence
// numbers and timestamps; sent as they are, the server's SRTP replay
// protection would drop the new packets and the broadcast would freeze.
type rebaser struct {
	clockRate uint32
	started   bool
	srcSSRC   uint32
	seqOffset uint16
	tsOffset  uint32
	lastSeq   uint16
	lastTS    uint32
	lastAt    time.Time
}

func (r *rebaser) rewrite(p *rtp.Packet, now time.Time) {
	switch {
	case !r.started:
		r.started = true
		r.srcSSRC = p.SSRC
	case p.SSRC != r.srcSSRC:
		// A new encoder run: continue right after the last packet sent, with
		// the timestamp advanced by the wall-clock gap (at most 10 s).
		gap := now.Sub(r.lastAt)
		if gap > 10*time.Second {
			gap = 10 * time.Second
		}
		ticks := uint32(gap.Seconds()*float64(r.clockRate)) + 1
		r.srcSSRC = p.SSRC
		r.seqOffset = r.lastSeq + 1 - p.SequenceNumber
		r.tsOffset = r.lastTS + ticks - p.Timestamp
	}
	p.SequenceNumber += r.seqOffset
	p.Timestamp += r.tsOffset
	r.lastSeq, r.lastTS, r.lastAt = p.SequenceNumber, p.Timestamp, now
}

// isRTP accepts RTP version 2 packets and skips RTCP (payload types 192-223).
func isRTP(b []byte) bool {
	return len(b) >= 12 && b[0]>>6 == 2 && (b[1] < 192 || b[1] > 223)
}

func waitForFeed(ctx context.Context, lastVideo *atomic.Int64, fwdErr <-chan error) error {
	tick := time.NewTicker(200 * time.Millisecond)
	defer tick.Stop()
	for lastVideo.Load() == 0 {
		select {
		case <-ctx.Done():
			return nil
		case err := <-fwdErr:
			return err
		case <-tick.C:
		}
	}
	return nil
}

func waitConnected(ctx context.Context, states <-chan webrtc.PeerConnectionState, fwdErr <-chan error) error {
	timeout := time.NewTimer(connectTimeout)
	defer timeout.Stop()
	for {
		select {
		case s := <-states:
			switch s {
			case webrtc.PeerConnectionStateConnected:
				return nil
			case webrtc.PeerConnectionStateFailed, webrtc.PeerConnectionStateClosed:
				return fail(exitRetry, "the media connection to the server failed; outbound UDP to the server may be blocked (firewall or VPN)")
			}
		case err := <-fwdErr:
			return err
		case <-timeout.C:
			return fail(exitRetry, "the media connection did not come up within %s; outbound UDP to the server may be blocked (firewall or VPN)", connectTimeout)
		case <-ctx.Done():
			return nil
		}
	}
}

// postOffer sends the offer and returns the SDP answer and the session URL.
func postOffer(cfg *config, offer string) (string, *url.URL, error) {
	ctx, cancel := context.WithTimeout(context.Background(), postTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, cfg.whipURL.String(), strings.NewReader(offer))
	if err != nil {
		return "", nil, fmt.Errorf("building the WHIP request: %w", err)
	}
	req.Header.Set("Content-Type", "application/sdp")
	req.Header.Set("Authorization", "Bearer "+cfg.key)

	resp, err := httpClient.Do(req)
	if err != nil {
		return "", nil, fail(exitRetry, "could not reach the WHIP endpoint on %s: %v", cfg.whipURL.Host, transportError(err))
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, maxAnswerBytes+1))
	if err != nil {
		return "", nil, fail(exitRetry, "reading the WHIP response failed: %v", transportError(err))
	}
	if resp.StatusCode != http.StatusCreated {
		return "", nil, statusError(resp.StatusCode, body)
	}
	// The server created a session. Find its URL first, so a failure below
	// can still be cleaned up by closing the connection.
	location := resp.Header.Get("Location")
	if location == "" {
		return "", nil, fail(exitRefused, "the server answered 201 without a Location header, so the session cannot be ended cleanly")
	}
	session, err := sessionURL(cfg.whipURL, location)
	if err != nil {
		return "", nil, fail(exitRefused, "the server's Location header is not a valid URL")
	}
	if len(body) > maxAnswerBytes {
		return "", session, fail(exitRefused, "the SDP answer is larger than 64 KiB")
	}
	if !strings.HasPrefix(resp.Header.Get("Content-Type"), "application/sdp") || !strings.Contains(string(body), "v=0") {
		return "", session, fail(exitRefused, "the server answered 201 without an SDP answer")
	}
	return string(body), session, nil
}

// sessionURL turns the Location header into an absolute session URL.
//
// mm-switch answers "Location: /whip/<session-id>", relative to its own root.
// A standard install publishes the switch under the /_mm/switch path prefix,
// so plain RFC 3986 resolution would drop that prefix and the DELETE would
// never reach the switch. A root-relative /whip/<id> is therefore re-based
// onto the endpoint: <MM_WHIP_URL>/<id>.
func sessionURL(endpoint *url.URL, location string) (*url.URL, error) {
	loc, err := url.Parse(location)
	if err != nil {
		return nil, err
	}
	if loc.IsAbs() {
		return loc, nil
	}
	if strings.HasPrefix(loc.Path, "/whip/") && strings.HasSuffix(endpoint.Path, "/whip") {
		u := *endpoint
		u.Path = endpoint.Path + strings.TrimPrefix(loc.Path, "/whip")
		u.RawPath = ""
		u.RawQuery = loc.RawQuery
		return &u, nil
	}
	return endpoint.ResolveReference(loc), nil
}

// statusError explains a refused publish. Key failures are deliberately
// indistinguishable on the server side, so 401 lists every cause.
func statusError(status int, body []byte) error {
	said := serverSaid(body)
	switch {
	case status == http.StatusUnauthorized:
		return fail(exitRefused, "HTTP 401%s: the server did not accept MM_KEY. All key problems look the same on purpose: "+
			"the key is unknown, revoked, rotated, expired or not an ingest key, or (the primary stream key only) has no default room. "+
			"Check the key in the dashboard; rotate it if unsure", said)
	case status == http.StatusForbidden:
		return fail(exitRefused, "HTTP 403%s: the key is valid but may not go live: the account is suspended, or it has not joined the key's room", said)
	case status == http.StatusNotFound:
		return fail(exitRefused, "HTTP 404%s: there is no WHIP endpoint at MM_WHIP_URL; on a standard install it is https://matrix.<domain>/_mm/switch/whip", said)
	case status == http.StatusConflict:
		return fail(exitRetry, "HTTP 409%s: something is already publishing to this broadcast (another encoder, the app, or a dropped connection the server has not timed out yet). Stop it, or wait about 10 s and retry", said)
	case status == http.StatusUnsupportedMediaType:
		return fail(exitRefused, "HTTP 415%s: the server refused the offer's content type (a gateway bug)", said)
	case status == http.StatusBadRequest:
		return fail(exitRefused, "HTTP 400%s: the server could not use the SDP offer", said)
	case status == http.StatusBadGateway:
		return fail(exitRetry, "HTTP 502%s: the server could not check the key or start the broadcast right now (for example, someone else is live in that room). Retry later", said)
	case status == http.StatusServiceUnavailable:
		// Status only, as the contract says: every 503 means the operator
		// turned WHIP ingest off, and retrying cannot help.
		return fail(exitRefused, "HTTP 503%s: WHIP ingest is switched off on this server; ask its operator", said)
	case status >= 300 && status < 400:
		return fail(exitRefused, "HTTP %d: MM_WHIP_URL redirects; set MM_WHIP_URL to the final URL (the key is never sent to a redirect target)", status)
	case status >= 500:
		return fail(exitRetry, "HTTP %d%s: the media server is unavailable; retry later", status, said)
	default:
		return fail(exitRefused, "HTTP %d%s: unexpected answer from the WHIP endpoint", status, said)
	}
}

// serverSaid extracts mm-switch's {"error": "..."} text, limited to short
// printable ASCII. Other bodies (proxy HTML pages) are not printed.
func serverSaid(body []byte) string {
	var e struct {
		Error string `json:"error"`
	}
	if json.Unmarshal(body, &e) != nil || e.Error == "" || len(e.Error) > 120 {
		return ""
	}
	for _, r := range e.Error {
		if r < 0x20 || r > 0x7e {
			return ""
		}
	}
	return fmt.Sprintf(" (server: %q)", e.Error)
}

// transportError drops the URL from net/http errors; the cause is enough.
func transportError(err error) error {
	var ue *url.Error
	if errors.As(err, &ue) {
		return ue.Err
	}
	return err
}

// endSession ends the broadcast with DELETE on the session URL. The session
// URL is a capability (knowing it is the permission), so the key is not sent
// with it. If the DELETE fails, closing the connection still ends the
// broadcast after the server's ICE timeout.
func endSession(session *url.URL) {
	ctx, cancel := context.WithTimeout(context.Background(), deleteTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodDelete, session.String(), nil)
	if err != nil {
		logger.Printf("warning: could not build the DELETE request (%v); the server ends the broadcast when the connection times out", err)
		return
	}
	resp, err := httpClient.Do(req)
	if err != nil {
		logger.Printf("warning: DELETE failed (%v); the server ends the broadcast when the connection times out", transportError(err))
		return
	}
	defer resp.Body.Close()
	if _, err := io.Copy(io.Discard, io.LimitReader(resp.Body, 64<<10)); err != nil {
		logger.Printf("warning: reading the DELETE response: %v", transportError(err))
	}
	switch {
	case resp.StatusCode >= 200 && resp.StatusCode < 300:
		logger.Printf("broadcast ended")
	case resp.StatusCode == http.StatusNotFound:
		logger.Printf("the session was already gone on the server; broadcast ended")
	default:
		logger.Printf("warning: DELETE answered HTTP %d; the server ends the broadcast when the connection times out", resp.StatusCode)
	}
}
