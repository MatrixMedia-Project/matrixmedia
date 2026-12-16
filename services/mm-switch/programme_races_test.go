// SPDX-License-Identifier: Apache-2.0
//
// Races and edge cases around a programme hold and a re-publish: a late "paused" after
// "resumed", a recording started while the programme is being replaced, a mobile
// re-publish over a live WHIP source, and a host pause of a WHIP source.

package main

import (
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
)

// nextControl waits for one control message and returns its type.
func nextControl(t *testing.T, app *viewerApp) string {
	t.Helper()
	select {
	case raw := <-app.messages:
		var msg map[string]string
		if err := json.Unmarshal([]byte(raw), &msg); err != nil {
			t.Fatalf("control message %q is not JSON: %v", raw, err)
		}
		return msg["type"]
	case <-time.After(3 * time.Second):
		t.Fatal("no control message")
		return ""
	}
}

// tellHoldIfHeld read the held source without replaceMu, so a whole re-publish could run
// between its lookup and its send: the viewer heard "resumed", then a stale "paused", and
// was left showing a pause over a live programme. The hook runs between the lookup and
// the hold check and starts the replace there.
func TestTellHoldIfHeldCannotSayPausedAfterResumed(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")
	if _, err := ms.HoldProgramme("stream-a", old, holdPublisherGone); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	expectPaused(t, app, "stream-a", holdPublisherGone)

	fresh := newTestWebRTCSource("stream-a")
	replaced := make(chan struct{})
	tellHoldLookedUp = func() {
		go func() {
			ms.ReplaceProgramme("stream-a", fresh)
			close(replaced)
		}()
		// Long enough for an unserialised replace to finish before the hold check.
		time.Sleep(100 * time.Millisecond)
	}
	defer func() { tellHoldLookedUp = nil }()

	app.v.tellHoldIfHeld()
	select {
	case <-replaced:
	case <-time.After(3 * time.Second):
		t.Fatal("the replace never finished")
	}

	first, second := nextControl(t, app), nextControl(t, app)
	if first != "paused" || second != "resumed" {
		t.Fatalf("control messages = %s, %s; want paused, resumed (the last word must be resumed)", first, second)
	}
}

// A recording started while a re-publish replaces the programme: the recorder was built on
// the old source, and the replace ran before it was registered, so the replace could not
// move it. Registering must notice and move it to the source now under the id.
func TestARecorderRegisteredAfterAReplaceFollowsTheNewSource(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	rec := newTestRecorder(t, old, "rec-late")
	defer rec.Finalise()

	fresh := newTestWebRTCSource("stream-a")
	ms.ReplaceProgramme("stream-a", fresh)
	ms.registerRecorderOn("stream-a", rec, old)

	if ms.GetRecorder("stream-a") != rec {
		t.Fatal("the recorder is not registered")
	}
	if !subscribed(fresh, "recorder-rec-late") {
		t.Fatal("the recorder did not move to the new source")
	}
	if subscribed(old, "recorder-rec-late") {
		t.Fatal("the recorder is still subscribed to the stopped source")
	}
}

// Without a replace, registering leaves the recorder where it is.
func TestARecorderRegisteredWithoutAReplaceStaysPut(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", src)
	rec := newTestRecorder(t, src, "rec-plain")
	defer rec.Finalise()
	ms.registerRecorderOn("stream-a", rec, src)
	if !subscribed(src, "recorder-rec-plain") {
		t.Fatal("the recorder is not subscribed to its source")
	}
}

// whipSessionCount is how many WHIP sessions the registry holds.
func whipSessionCount() int {
	whipReg.mu.Lock()
	defer whipReg.mu.Unlock()
	return len(whipReg.sessions)
}

// The host's app re-publishes over a live WHIP source of the same stream: the app takes
// the programme over and the stream must not end. End to end over a real WHIP publish.
func TestAMobileRepublishOverWHIPTakesOverWithoutEndingTheStream(t *testing.T) {
	n := newFakeEndNotifier()
	setupWHIPWithNotifier(t, n)
	r := whipPost(t, whipMux(), "/whip", "k1", validOfferSDP(t))
	if r.Code != http.StatusCreated {
		t.Fatalf("WHIP publish: %d", r.Code)
	}
	ms := switchRef()
	app := connectViewerApp(t, ms, "viewer-abc123--alice", true)
	watch(t, ms, app, goodResolve)

	fresh := newTestWebRTCSource(goodResolve)
	ms.ReplaceProgramme(goodResolve, fresh)

	if n := whipSessionCount(); n != 0 {
		t.Fatalf("WHIP registry holds %d session(s) after the take-over, want 0", n)
	}
	n.expectNone(t)
	expectResumed(t, app, goodResolve)
	waitSubscribedTo(t, app.v, fresh)
}

// registerFakeWHIPSession registers src under id the way whipCreate does, minus the
// PeerConnection, so the test decides when the publisher's gone callback runs.
func registerFakeWHIPSession(t *testing.T, ms *MediaSwitch, id, streamID string, src *WebRTCSource) {
	t.Helper()
	sess := &whipSession{id: newSessionID(), sourceID: id, streamID: streamID, src: src}
	src.whip = true
	src.onPublisherGone = func() { whipReg.publisherGone(sess) }
	if !ms.AddSourceIfAbsent(id, src) {
		t.Fatalf("source %s already registered", id)
	}
	whipReg.mu.Lock()
	whipReg.sessions[sess.id] = sess
	whipReg.mu.Unlock()
	whipSessionsGauge.Inc()
}

// The take-over detaches the WHIP session before stopping its source: the session leaves
// the registry at once without telling mm-core, and the old publisher's gone callback can
// no longer end the stream, whenever it lands (here: after the app's source is gone too,
// where the "displaced" check in notifyStreamEnd finds nothing to protect it).
func TestAWHIPTakeOverDetachesTheEndNotificationBeforeStopping(t *testing.T) {
	n := newFakeEndNotifier()
	setupWHIPWithNotifier(t, n)
	ms := switchRef()
	whipSrc := newTestWebRTCSource(goodResolve)
	registerFakeWHIPSession(t, ms, goodResolve, "abc123", whipSrc)

	fresh := newTestWebRTCSource(goodResolve)
	ms.ReplaceProgramme(goodResolve, fresh)
	if n := whipSessionCount(); n != 0 {
		t.Fatalf("WHIP registry holds %d session(s) after the take-over, want 0", n)
	}

	ms.RemoveSourceIf(goodResolve, fresh)
	whipSrc.connectionStateChanged(webrtc.PeerConnectionStateClosed)
	n.expectNone(t)
}

// Plan rule Q9: WHIP sources are never held. A host pause of one would never lift (a WHIP
// re-publish is a 409), so the route refuses it as not a programme.
func TestAWHIPSourceIsNeverHeld(t *testing.T) {
	setupWHIP(t, okResolver())
	r := whipPost(t, whipMux(), "/whip", "k1", validOfferSDP(t))
	if r.Code != http.StatusCreated {
		t.Fatalf("WHIP publish: %d", r.Code)
	}
	ms := switchRef()
	if _, err := ms.HoldProgramme(goodResolve, nil, holdByHost); !errors.Is(err, errNotProgramme) {
		t.Fatalf("HoldProgramme(WHIP source) err = %v, want errNotProgramme", err)
	}
	req := httptest.NewRequest("POST", "/api/sources/"+goodResolve+"/pause", nil)
	req.SetPathValue("id", goodResolve)
	w := httptest.NewRecorder()
	handlePauseSource(w, req)
	if w.Code != http.StatusBadRequest {
		t.Fatalf("pause route on a WHIP source = %d, want 400", w.Code)
	}
	if held := ms.GetSource(goodResolve).(*WebRTCSource).heldFor(); held != "" {
		t.Fatalf("the WHIP source is held (%q)", held)
	}
}
