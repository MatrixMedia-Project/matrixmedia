// Command viewer-load spawns N real share-link viewers against mm-core +
// mm-switch, the same way the web viewer does: POST public-join for switch
// credentials, then a plain WebRTC offer/answer to the switch with two
// recvonly transceivers and the mm-control data channel. Every bot is a
// REAL switch viewer — it shows up in the switch census the fleet planner
// reads, receives real RTP, and exercises the exact path under test.
//
//	for the fan-out threshold proof. It never publishes.
//
// Usage:
//
//	go run . -stream <stream-id> -grant <grant-id> -n 90 -ramp 10 -hold 10m
//
// Viewers use STUN only unless TURN is configured for the deployment under
// test. Share-link viewers cannot ask mm-core for TURN credentials (that
// needs a signed-in user), so pass them in; the credential comes from the
// environment only:
//
//	MM_LOAD_TURN_CREDENTIAL=... go run . -stream ... -grant ... \
//	  -turn turn:media.example.org:3478,turn:media.example.org:3478?transport=tcp \
//	  -turn-user <username>
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/pion/webrtc/v4"
)

// stunURL is the public STUN server every viewer starts from. STUN relays
// nothing and needs no credential.
const stunURL = "stun:stun.l.google.com:19302"

// Environment variables for TURN. The credential is read from the
// environment only: a flag value would show up in `ps` and shell history.
const (
	envTurnURLs       = "MM_LOAD_TURN_URLS"
	envTurnUsername   = "MM_LOAD_TURN_USERNAME"
	envTurnCredential = "MM_LOAD_TURN_CREDENTIAL"
)

// iceServers is what every viewer's PeerConnection uses; main sets it from
// iceServersFrom. STUN only unless TURN is configured.
var iceServers = []webrtc.ICEServer{{URLs: []string{stunURL}}}

// iceServersFrom builds the viewers' ICE servers: STUN, plus one TURN entry
// when turnURLs (comma-separated) names any. TURN needs both a username and
// a credential; a credential or username with no TURN URL is a mistake too.
// There is no default TURN server and no default credential.
func iceServersFrom(turnURLs, username, credential string) ([]webrtc.ICEServer, error) {
	servers := []webrtc.ICEServer{{URLs: []string{stunURL}}}
	var urls []string
	for _, u := range strings.Split(turnURLs, ",") {
		u = strings.TrimSpace(u)
		if u == "" {
			continue
		}
		if !strings.HasPrefix(u, "turn:") && !strings.HasPrefix(u, "turns:") {
			return nil, fmt.Errorf("TURN URL %q must start with turn: or turns:", u)
		}
		urls = append(urls, u)
	}
	if len(urls) == 0 {
		if username != "" || credential != "" {
			return nil, fmt.Errorf("a TURN username or credential was given but no TURN URL (-turn or %s)", envTurnURLs)
		}
		return servers, nil
	}
	if username == "" || credential == "" {
		return nil, fmt.Errorf("TURN needs a username (-turn-user or %s) and a credential (%s)", envTurnUsername, envTurnCredential)
	}
	return append(servers, webrtc.ICEServer{
		URLs:       urls,
		Username:   username,
		Credential: credential,
	}), nil
}

// orEnv is the flag value when set, else the environment variable's.
func orEnv(flagValue, env string) string {
	if flagValue != "" {
		return flagValue
	}
	return os.Getenv(env)
}

type joinResponse struct {
	SwitchURL         string `json:"switch_url"`
	SwitchSourceID    string `json:"switch_source_id"`
	SwitchViewerID    string `json:"switch_viewer_id"`
	SwitchViewerToken string `json:"switch_viewer_token"`
}

type offerRequest struct {
	ID          string                    `json:"id"`
	SourceID    string                    `json:"source_id"`
	Offer       webrtc.SessionDescription `json:"offer"`
	GrantID     string                    `json:"grant_id,omitempty"`
	ViewerToken string                    `json:"viewer_token,omitempty"`
}

type offerResponse struct {
	ID     string                    `json:"id"`
	Answer webrtc.SessionDescription `json:"answer"`
}

var (
	connected  atomic.Int64
	packets    atomic.Uint64
	joinErrors atomic.Int64
)

func main() {
	base := flag.String("base", "https://matrix.steegler.com", "public base URL of the deployment")
	stream := flag.String("stream", "", "stream id (required)")
	grant := flag.String("grant", "", "share grant id (required)")
	n := flag.Int("n", 10, "number of concurrent viewers")
	ramp := flag.Float64("ramp", 5, "viewers joining per second")
	hold := flag.Duration("hold", 10*time.Minute, "how long to hold viewers before closing")
	turnURLs := flag.String("turn", "", "TURN URLs of the deployment under test, comma-separated (or "+envTurnURLs+"); none = STUN only")
	turnUser := flag.String("turn-user", "", "TURN username (or "+envTurnUsername+"); the credential is read from "+envTurnCredential+" only")
	flag.Parse()
	if *stream == "" || *grant == "" {
		log.Fatal("-stream and -grant are required")
	}
	servers, err := iceServersFrom(
		orEnv(*turnURLs, envTurnURLs),
		orEnv(*turnUser, envTurnUsername),
		os.Getenv(envTurnCredential),
	)
	if err != nil {
		log.Fatal(err)
	}
	iceServers = servers
	if len(servers) > 1 {
		log.Printf("ICE: STUN + TURN %v", servers[1].URLs)
	} else {
		log.Printf("ICE: STUN only (no TURN configured)")
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	var wg sync.WaitGroup
	interval := time.Duration(float64(time.Second) / *ramp)
	for i := 0; i < *n; i++ {
		select {
		case <-ctx.Done():
			wg.Wait()
			return
		case <-time.After(interval):
		}
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			if err := runViewer(ctx, *base, *stream, *grant, idx); err != nil {
				joinErrors.Add(1)
				log.Printf("viewer %d: %v", idx, err)
			}
		}(i)
	}

	// Aggregate reporter: the numbers the proof reads.
	done := make(chan struct{})
	go func() {
		t := time.NewTicker(10 * time.Second)
		defer t.Stop()
		for {
			select {
			case <-done:
				return
			case now := <-t.C:
				log.Printf(
					"[%s] connected=%d packets=%d join_errors=%d",
					now.Format("15:04:05"), connected.Load(), packets.Load(), joinErrors.Load(),
				)
			}
		}
	}()

	select {
	case <-ctx.Done():
		log.Printf("signal received, closing viewers")
	case <-time.After(*hold):
		log.Printf("hold elapsed, closing viewers")
	}
	close(done)
	stop()
	wg.Wait()
	log.Printf("final: connected=%d packets=%d join_errors=%d moves=%d", connected.Load(), packets.Load(), joinErrors.Load(), moves.Load())
}

// moves counts viewers that were told to move and rejoined (TWITCH-68).
var moves atomic.Int64

func runViewer(ctx context.Context, base, streamID, grantID string, idx int) error {
	// A "move" over mm-control (relay drain/failure) means: hang up and
	// rejoin at once — placement lands the new session on a healthy node.
	// Loop sessions until the context ends or a join fails.
	for {
		moved, err := runSession(ctx, base, streamID, grantID, idx)
		if err != nil || !moved {
			return err
		}
		moves.Add(1)
		log.Printf("viewer %d: moved, rejoining", idx)
	}
}

func runSession(ctx context.Context, base, streamID, grantID string, idx int) (bool, error) {
	join, err := publicJoin(ctx, base, streamID, grantID)
	if err != nil {
		return false, err
	}
	if join.SwitchURL == "" || join.SwitchViewerID == "" || join.SwitchSourceID == "" {
		return false, fmt.Errorf("join response carries no switch credentials (switch_url=%q)", join.SwitchURL)
	}

	pc, err := webrtc.NewPeerConnection(webrtc.Configuration{ICEServers: iceServers})
	if err != nil {
		//nolint:wrapcheck
		return false, err
	}
	defer pc.Close() //nolint:errcheck

	pc.OnTrack(func(track *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		buf := make([]byte, 1500)
		for {
			if _, _, err := track.Read(buf); err != nil {
				return
			}
			packets.Add(1)
		}
	})
	connectedOnce := make(chan struct{}, 1)
	pc.OnConnectionStateChange(func(s webrtc.PeerConnectionState) {
		if s == webrtc.PeerConnectionStateConnected {
			select {
			case connectedOnce <- struct{}{}:
			default:
			}
		}
	})

	// Control channel BEFORE the offer — mm-switch parses the first
	// data-channel m-line as control.
	dc, err := pc.CreateDataChannel("mm-control", nil)
	if err != nil {
		//nolint:wrapcheck
		return false, err
	}
	moved := make(chan struct{}, 1)
	dc.OnMessage(func(m webrtc.DataChannelMessage) {
		log.Print(formatControl(idx, time.Now(), m.Data))
		var ctl struct {
			Type string `json:"type"`
		}
		if json.Unmarshal(m.Data, &ctl) == nil && ctl.Type == "move" {
			select {
			case moved <- struct{}{}:
			default:
			}
		}
	})
	// Pinned m-line order: audio, then video.
	if _, err = pc.AddTransceiverFromKind(webrtc.RTPCodecTypeAudio, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionRecvonly}); err != nil {
		//nolint:wrapcheck
		return false, err
	}
	if _, err = pc.AddTransceiverFromKind(webrtc.RTPCodecTypeVideo, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionRecvonly}); err != nil {
		//nolint:wrapcheck
		return false, err
	}

	offer, err := pc.CreateOffer(nil)
	if err != nil {
		//nolint:wrapcheck
		return false, err
	}
	gathered := webrtc.GatheringCompletePromise(pc)
	if err = pc.SetLocalDescription(offer); err != nil {
		//nolint:wrapcheck
		return false, err
	}
	<-gathered
	local := pc.LocalDescription()
	if local == nil {
		return false, fmt.Errorf("local description vanished after gather")
	}

	// The fleet viewer proxy admits anonymous share-link viewers from the
	// body's grant credential (the same shape the web viewer posts); the
	// direct switch path authenticates from the Authorization header both
	// carry. GrantID is threaded from the -grant flag through publicJoin's
	// caller.
	answer, err := postOffer(ctx, join, grantID, offerRequest{
		ID:       join.SwitchViewerID,
		SourceID: join.SwitchSourceID,
		Offer:    *local,
	})
	if err != nil {
		return false, err
	}
	if err = pc.SetRemoteDescription(answer); err != nil {
		//nolint:wrapcheck
		return false, err
	}

	select {
	case <-connectedOnce:
		connected.Add(1)
		defer connected.Add(-1)
	case <-ctx.Done():
		return false, nil
	case <-time.After(20 * time.Second):
		return false, fmt.Errorf("peer connection did not reach connected")
	}

	select {
	case <-moved:
		return true, nil
	case <-ctx.Done():
		return false, nil
	}
}

func publicJoin(ctx context.Context, base, streamID, grantID string) (*joinResponse, error) {
	url := fmt.Sprintf("%s/_mm/client/v1/streams/%s/public-join", base, streamID)
	body, _ := json.Marshal(map[string]string{"grant_id": grantID})
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(body))
	if err != nil {
		return nil, err //nolint:wrapcheck
	}
	req.Header.Set("Content-Type", "application/json")
	client := &http.Client{Timeout: 20 * time.Second}
	res, err := client.Do(req)
	if err != nil {
		return nil, err //nolint:wrapcheck
	}
	defer res.Body.Close() //nolint:errcheck
	if res.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("public-join: HTTP %d", res.StatusCode)
	}
	var join joinResponse
	if err = json.NewDecoder(res.Body).Decode(&join); err != nil {
		return nil, fmt.Errorf("public-join: decode: %w", err)
	}
	return &join, nil
}

func postOffer(ctx context.Context, join *joinResponse, grantID string, offer offerRequest) (webrtc.SessionDescription, error) {
	var zero webrtc.SessionDescription
	offer.GrantID = grantID
	offer.ViewerToken = join.SwitchViewerToken
	body, _ := json.Marshal(offer)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, join.SwitchURL+"/api/viewers/offer", bytes.NewReader(body))
	if err != nil {
		return zero, err //nolint:wrapcheck
	}
	req.Header.Set("Content-Type", "application/json")
	if join.SwitchViewerToken != "" {
		req.Header.Set("Authorization", "Bearer "+join.SwitchViewerToken)
	}
	client := &http.Client{Timeout: 20 * time.Second}
	res, err := client.Do(req)
	if err != nil {
		return zero, err //nolint:wrapcheck
	}
	defer res.Body.Close() //nolint:errcheck
	if res.StatusCode != http.StatusOK {
		return zero, fmt.Errorf("switch offer: HTTP %d", res.StatusCode)
	}
	var resp offerResponse
	if err = json.NewDecoder(res.Body).Decode(&resp); err != nil {
		return zero, fmt.Errorf("switch offer: decode: %w", err)
	}
	return resp.Answer, nil
}

// formatControl renders one mm-control message as a single log line:
// UTC millisecond timestamp, viewer index, then type/source/reason (the
// last two only when present). Non-JSON payloads are logged raw.
func formatControl(idx int, at time.Time, raw []byte) string {
	ts := at.UTC().Format("2006-01-02T15:04:05.000Z")
	var m struct {
		Type   string `json:"type"`
		Source string `json:"source"`
		Reason string `json:"reason"`
	}
	if err := json.Unmarshal(raw, &m); err != nil {
		return fmt.Sprintf("%s viewer=%d control raw=%s", ts, idx, raw)
	}
	out := fmt.Sprintf("%s viewer=%d control type=%s", ts, idx, m.Type)
	if m.Source != "" {
		out += " source=" + m.Source
	}
	if m.Reason != "" {
		out += " reason=" + m.Reason
	}
	return out
}
