// SPDX-License-Identifier: Apache-2.0
//
// A programme whose publisher is gone is HELD, not ended: its viewers stay connected and
// are told {"type":"paused"} over mm-control, the recording pauses, and nothing more is
// forwarded until the host re-publishes (or mm-core ends the stream).

package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

// expectPaused waits for one control message and checks it is the hold announcement.
func expectPaused(t *testing.T, app *viewerApp, sourceID string, reason holdReason) {
	t.Helper()
	select {
	case raw := <-app.messages:
		var msg map[string]string
		if err := json.Unmarshal([]byte(raw), &msg); err != nil {
			t.Fatalf("control message %q is not JSON: %v", raw, err)
		}
		if msg["type"] != "paused" || msg["source"] != sourceID || msg["reason"] != string(reason) {
			t.Fatalf("control message = %q, want type=paused source=%s reason=%s", raw, sourceID, reason)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("app never heard that the programme is paused")
	}
}

func expectNoMessage(t *testing.T, app *viewerApp, within time.Duration) {
	t.Helper()
	select {
	case raw := <-app.messages:
		t.Fatalf("unexpected control message %q", raw)
	case <-time.After(within):
	}
}

func sourceInfo(t *testing.T, ms *MediaSwitch, id string) SourceInfo {
	t.Helper()
	for _, s := range ms.ListSources() {
		if s.ID == id {
			return s
		}
	}
	t.Fatalf("source %s not listed", id)
	return SourceInfo{}
}

func TestAGonePublisherHoldsItsProgrammeAndTellsItsViewers(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)
	ms.watchPublisher("stream-a", src)
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	src.connectionStateChanged(webrtc.PeerConnectionStateClosed)

	expectPaused(t, app, "stream-a", holdPublisherGone)
	if !viewerRegistered(ms, "viewer-a--alice") {
		t.Fatal("a held programme dropped its viewer")
	}
	info := sourceInfo(t, ms, "stream-a")
	if info.Active || !info.Paused || info.PauseReason != string(holdPublisherGone) {
		t.Fatalf("ListSources = %+v, want Active:false Paused:true PauseReason:publisher_gone", info)
	}
	raw, err := json.Marshal(info)
	if err != nil {
		t.Fatal(err)
	}
	var fields map[string]any
	_ = json.Unmarshal(raw, &fields)
	if fields["active"] != false || fields["paused"] != true || fields["pause_reason"] != "publisher_gone" {
		t.Fatalf("ListSources JSON = %s, want active:false paused:true pause_reason:publisher_gone", raw)
	}
}

// A live, unheld source still lists as active and not paused, without a pause_reason.
func TestAnUnheldSourceListsAsNotPaused(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)
	info := sourceInfo(t, ms, "stream-a")
	if !info.Active || info.Paused || info.PauseReason != "" {
		t.Fatalf("ListSources = %+v, want Active:true Paused:false", info)
	}
	raw, _ := json.Marshal(info)
	var fields map[string]any
	_ = json.Unmarshal(raw, &fields)
	if _, ok := fields["pause_reason"]; ok {
		t.Fatalf("ListSources JSON = %s carries pause_reason while not held", raw)
	}
}

// Mid-ad: the viewer's programme is the held source even though it is on the ad now.
func TestHoldReachesViewersOnAnAdBreak(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	ms.AddSource("ad--bob-1", &fakeSource{typ: "file"})
	ms.watchPublisher("stream-a", src)
	app := connectViewerApp(t, ms, "viewer-a--bob", true)
	watch(t, ms, app, "stream-a")
	watch(t, ms, app, "ad--bob-1")

	src.connectionStateChanged(webrtc.PeerConnectionStateClosed)

	expectPaused(t, app, "stream-a", holdPublisherGone)
}

// Only the held programme's viewers hear about it.
func TestHoldTellsOnlyItsOwnViewers(t *testing.T) {
	ms := NewMediaSwitch()
	a := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", a)
	ms.AddSource("stream-b", newTestWebRTCSource("stream-b"))
	onB := connectViewerApp(t, ms, "viewer-b--erin", true)
	watch(t, ms, onB, "stream-b")

	if _, err := ms.HoldProgramme("stream-a", nil, holdPublisherGone); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	expectNoMessage(t, onB, 300*time.Millisecond)
}

func TestHoldIsSentOnce(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	ms.watchPublisher("stream-a", src)
	app := connectViewerApp(t, ms, "viewer-a--carol", true)
	watch(t, ms, app, "stream-a")

	src.connectionStateChanged(webrtc.PeerConnectionStateClosed)
	src.connectionStateChanged(webrtc.PeerConnectionStateFailed)
	// A later hold for another reason changes nothing: the first reason wins.
	got, err := ms.HoldProgramme("stream-a", nil, holdByHost)
	if err != nil || got != holdPublisherGone {
		t.Fatalf("second HoldProgramme = (%q, %v), want (%q, nil)", got, err, holdPublisherGone)
	}

	expectPaused(t, app, "stream-a", holdPublisherGone)
	expectNoMessage(t, app, 300*time.Millisecond)
	if r := src.heldFor(); r != holdPublisherGone {
		t.Fatalf("heldFor = %q, want %q", r, holdPublisherGone)
	}
}

func TestAHeldSourceForwardsNothing(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	var calls atomic.Int64
	unsub := src.Subscribe("probe", func(string, *rtp.Packet) { calls.Add(1) })
	defer unsub()
	var win seqWindow
	pkt := func(seq uint16) *rtp.Packet {
		return &rtp.Packet{Header: rtp.Header{Version: 2, SequenceNumber: seq}, Payload: []byte{0x10}}
	}
	src.ingest(&win, "video", pkt(1))
	if calls.Load() != 1 {
		t.Fatalf("an unheld source forwarded %d packets, want 1", calls.Load())
	}

	if _, err := ms.HoldProgramme("stream-a", src, holdByHost); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	src.ingest(&win, "video", pkt(2))
	if calls.Load() != 1 {
		t.Fatalf("a held source forwarded a packet (%d calls)", calls.Load())
	}
}

func TestHoldPausesOnlyAnActiveRecording(t *testing.T) {
	t.Run("active", func(t *testing.T) {
		ms := NewMediaSwitch()
		src := newTestWebRTCSource("stream-a")
		ms.AddSource("stream-a", src)
		rec := newTestRecorder(t, src, "rec-active")
		defer rec.Finalise()
		ms.RegisterRecorder("stream-a", rec)

		if _, err := ms.HoldProgramme("stream-a", src, holdPublisherGone); err != nil {
			t.Fatalf("HoldProgramme: %v", err)
		}
		rec.mu.Lock()
		state, byHold := rec.state, rec.pausedByHold
		rec.mu.Unlock()
		if state != RecordingPaused || !byHold {
			t.Fatalf("recorder state=%s pausedByHold=%v, want paused by the hold", state, byHold)
		}
		// The host pausing it too makes the pause the host's.
		rec.Pause()
		rec.mu.Lock()
		byHold = rec.pausedByHold
		rec.mu.Unlock()
		if byHold {
			t.Fatal("Pause() left pausedByHold set")
		}
	})
	t.Run("already paused by the host", func(t *testing.T) {
		ms := NewMediaSwitch()
		src := newTestWebRTCSource("stream-a")
		ms.AddSource("stream-a", src)
		rec := newTestRecorder(t, src, "rec-paused")
		defer rec.Finalise()
		rec.Pause()
		ms.RegisterRecorder("stream-a", rec)

		if _, err := ms.HoldProgramme("stream-a", src, holdPublisherGone); err != nil {
			t.Fatalf("HoldProgramme: %v", err)
		}
		rec.mu.Lock()
		state, byHold := rec.state, rec.pausedByHold
		rec.mu.Unlock()
		if state != RecordingPaused || byHold {
			t.Fatalf("recorder state=%s pausedByHold=%v, want paused, not by the hold", state, byHold)
		}
	})
}

func TestHoldProgrammeRefusals(t *testing.T) {
	ms := NewMediaSwitch()
	if _, err := ms.HoldProgramme("stream-none", nil, holdByHost); err != errNoSource {
		t.Fatalf("missing source: err = %v, want errNoSource", err)
	}
	ms.AddSource("ad--x-1", &fakeSource{typ: "file"})
	if _, err := ms.HoldProgramme("ad--x-1", nil, holdByHost); err != errNotProgramme {
		t.Fatalf("ad source: err = %v, want errNotProgramme", err)
	}
	ms.AddSource("stream-file", &fakeSource{typ: "file"})
	if _, err := ms.HoldProgramme("stream-file", nil, holdByHost); err != errNotProgramme {
		t.Fatalf("non-WebRTC stream source: err = %v, want errNotProgramme", err)
	}
	ms.AddSource("whip-a", newTestWebRTCSource("whip-a"))
	if _, err := ms.HoldProgramme("whip-a", nil, holdByHost); err != errNotProgramme {
		t.Fatalf("non-stream WebRTC source: err = %v, want errNotProgramme", err)
	}
}

// Compare-and-act: an old source's late callback must not hold its replacement.
func TestHoldOfAReplacedSourceIsANoOp(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	ms.watchPublisher("stream-a", old)
	replacement := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", replacement)

	got, err := ms.HoldProgramme("stream-a", old, holdPublisherGone)
	if got != "" || err != nil {
		t.Fatalf("HoldProgramme(old) = (%q, %v), want (\"\", nil)", got, err)
	}
	old.connectionStateChanged(webrtc.PeerConnectionStateClosed)
	if r := replacement.heldFor(); r != "" {
		t.Fatalf("the replacement was held (%q) by the old source's hang-up", r)
	}
}

// The hold leaves the source's own gone/active state machine alone.
func TestHoldDoesNotTouchGoneOrActive(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)
	if _, err := ms.HoldProgramme("stream-a", src, holdByHost); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	src.mu.RLock()
	active, gone := src.active, src.gone
	src.mu.RUnlock()
	if !active || gone {
		t.Fatalf("after a hold active=%v gone=%v, want active=true gone=false", active, gone)
	}
}

func TestStopWithoutAPeerConnectionIsSafe(t *testing.T) {
	src := newTestWebRTCSource("stream-a")
	src.Stop()
	src.Stop()
}

func TestARealHangUpHoldsTheProgramme(t *testing.T) {
	r := newPublisherRig(t, rigFailedTimeout)
	ms := NewMediaSwitch()
	ms.AddSource("stream-test", r.src)
	ms.watchPublisher("stream-test", r.src)
	app := connectViewerApp(t, ms, "viewer-test--dan", true)
	watch(t, ms, app, "stream-test")

	if err := r.pubPC.Close(); err != nil {
		t.Fatalf("publisher close: %v", err)
	}

	expectPaused(t, app, "stream-test", holdPublisherGone)
	if !viewerRegistered(ms, "viewer-test--dan") {
		t.Fatal("a held programme dropped its viewer")
	}
}

// pauseRoute serves POST /api/sources/{id}/pause the way main() registers it.
func pauseRoute(secret string) *http.ServeMux {
	mux := http.NewServeMux()
	mux.Handle("POST /api/sources/{id}/pause", wrapAuth(secret, []string{roleServer}, handlePauseSource))
	return mux
}

func postPause(t *testing.T, mux *http.ServeMux, id, token string) (int, map[string]any) {
	t.Helper()
	req := httptest.NewRequest("POST", "/api/sources/"+id+"/pause", nil)
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	rec := httptest.NewRecorder()
	mux.ServeHTTP(rec, req)
	var body map[string]any
	if rec.Code == http.StatusOK {
		if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
			t.Fatalf("pause reply %q is not JSON: %v", rec.Body.String(), err)
		}
	}
	return rec.Code, body
}

func TestPauseRouteHoldsWithReasonHost(t *testing.T) {
	ms := NewMediaSwitch()
	setSwitch(ms)
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	code, body := postPause(t, pauseRoute(""), "stream-a", "")
	if code != http.StatusOK || body["id"] != "stream-a" || body["paused"] != true || body["reason"] != "host" {
		t.Fatalf("pause = %d %v, want 200 {id:stream-a paused:true reason:host}", code, body)
	}
	expectPaused(t, app, "stream-a", holdByHost)
	if r := src.heldFor(); r != holdByHost {
		t.Fatalf("source held for %q, want host", r)
	}
}

func TestPauseRouteIsServerOnly(t *testing.T) {
	ms := NewMediaSwitch()
	setSwitch(ms)
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	const secret = "pause-route-test"
	mux := pauseRoute(secret)

	for _, token := range []string{
		"",
		generateToken(secret, roleViewer, "viewer-a--alice", 60),
		generateToken(secret, "publisher", "stream-a", 60),
	} {
		if code, _ := postPause(t, mux, "stream-a", token); code != http.StatusUnauthorized && code != http.StatusForbidden {
			t.Fatalf("pause with token %q = %d, want 401 or 403", token, code)
		}
	}
	if r := src.heldFor(); r != "" {
		t.Fatalf("a refused pause held the source (%q)", r)
	}
	if code, body := postPause(t, mux, "stream-a", generateToken(secret, roleServer, "mm-core", 60)); code != http.StatusOK || body["reason"] != "host" {
		t.Fatalf("server pause = %d %v, want 200 reason:host", code, body)
	}
}

func TestPauseRouteRepeatsAndUnknownIs404(t *testing.T) {
	ms := NewMediaSwitch()
	setSwitch(ms)
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	ms.AddSource("ad--x-1", &fakeSource{typ: "file"})
	mux := pauseRoute("")

	// Held by the publisher's loss first: a later host pause is still 200, with the
	// reason already in force.
	if _, err := ms.HoldProgramme("stream-a", nil, holdPublisherGone); err != nil {
		t.Fatal(err)
	}
	if code, body := postPause(t, mux, "stream-a", ""); code != http.StatusOK || body["paused"] != true || body["reason"] != "publisher_gone" {
		t.Fatalf("repeat pause = %d %v, want 200 paused:true reason:publisher_gone", code, body)
	}
	if code, _ := postPause(t, mux, "stream-none", ""); code != http.StatusNotFound {
		t.Fatalf("unknown source = %d, want 404", code)
	}
	if code, _ := postPause(t, mux, "ad--x-1", ""); code != http.StatusBadRequest {
		t.Fatalf("non-programme source = %d, want 400", code)
	}
}

// Held before the viewer arrived: the viewer hears it as soon as it can.
func TestAViewerJoiningDuringAHoldIsToldOnOpen(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	if _, err := ms.HoldProgramme("stream-a", nil, holdByHost); err != nil {
		t.Fatal(err)
	}

	app := connectViewerApp(t, ms, "viewer-a--dave", true)
	watch(t, ms, app, "stream-a")

	expectPaused(t, app, "stream-a", holdByHost)
}

// Put on the held programme before its control channel exists (mm-core's switch can beat
// the app's channel): the channel's opening announces the hold.
func TestAControlChannelOpeningOnAHeldProgrammeIsTold(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	if _, err := ms.HoldProgramme("stream-a", nil, holdByHost); err != nil {
		t.Fatal(err)
	}

	app := connectViewerAppAfter(t, ms, "viewer-a--frank", true, func(v *Viewer) {
		if err := ms.SwitchViewer(v.id, "stream-a"); err != nil {
			t.Fatalf("SwitchViewer: %v", err)
		}
	})

	expectPaused(t, app, "stream-a", holdByHost)
}

func TestReturningFromAnAdToAHeldProgrammeIsTold(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	ms.AddSource("ad--bob-1", &fakeSource{typ: "file"})
	app := connectViewerApp(t, ms, "viewer-a--bob", true)
	watch(t, ms, app, "stream-a")
	watch(t, ms, app, "ad--bob-1")

	if _, err := ms.HoldProgramme("stream-a", nil, holdByHost); err != nil {
		t.Fatal(err)
	}
	expectPaused(t, app, "stream-a", holdByHost) // told on the ad break
	watch(t, ms, app, "ad--bob-1")
	expectNoMessage(t, app, 200*time.Millisecond) // another ad is not the programme

	watch(t, ms, app, "stream-a")
	expectPaused(t, app, "stream-a", holdByHost)
}
