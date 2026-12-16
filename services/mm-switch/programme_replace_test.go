// SPDX-License-Identifier: Apache-2.0
//
// A host who re-publishes under the same id (the app reconnecting after a drop, or
// resuming a pause) replaces the programme: viewers on it, the recorder and the caption
// tap move to the new source, the old one is stopped, and every viewer whose programme it
// is hears {"type":"resumed"}. Before, the map entry was simply overwritten and everything
// stayed subscribed to the dead object.

package main

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
)

// expectResumed waits for one control message and checks it announces the resume.
func expectResumed(t *testing.T, app *viewerApp, sourceID string) {
	t.Helper()
	select {
	case raw := <-app.messages:
		var msg map[string]string
		if err := json.Unmarshal([]byte(raw), &msg); err != nil {
			t.Fatalf("control message %q is not JSON: %v", raw, err)
		}
		if msg["type"] != "resumed" || msg["source"] != sourceID {
			t.Fatalf("control message = %q, want type=resumed source=%s", raw, sourceID)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("app never heard that the programme resumed")
	}
}

// waitSubscribedTo waits until the viewer's live subscription is to src.
func waitSubscribedTo(t *testing.T, v *Viewer, src Source) {
	t.Helper()
	waitUntil(t, 5*time.Second, "viewer "+v.id+" subscribed to the new source", func() bool {
		v.mu.RLock()
		defer v.mu.RUnlock()
		return v.activeSource == src && v.pendingSource == nil && v.unsubscribe != nil
	})
}

func subscribed(src *WebRTCSource, subID string) bool {
	src.mu.RLock()
	defer src.mu.RUnlock()
	_, ok := src.subscribers[subID]
	return ok
}

func TestRepublishMovesViewersToTheNewSourceAndSaysResumed(t *testing.T) {
	ms := NewMediaSwitch()
	old := &victimSource{}
	ms.AddSource("stream-a", old)
	alice := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, alice, "stream-a")
	bob := connectViewerApp(t, ms, "viewer-a--bob", true)
	watch(t, ms, bob, "stream-a")

	fresh := newTestWebRTCSource("stream-a")
	if got := ms.ReplaceProgramme("stream-a", fresh); got != old {
		t.Fatalf("ReplaceProgramme returned %v, want the old source", got)
	}

	for _, app := range []*viewerApp{alice, bob} {
		expectResumed(t, app, "stream-a")
		waitSubscribedTo(t, app.v, fresh)
		if !subscribed(fresh, app.v.id) {
			t.Fatalf("%s is not among the new source's subscribers", app.v.id)
		}
	}
	if !old.stopped.Load() {
		t.Fatal("the replaced source was not stopped")
	}
	if ms.GetSource("stream-a") != fresh {
		t.Fatal("the switch does not list the new source under the id")
	}
}

// The first publish under an id has nothing to resume.
func TestAFirstPublishThroughReplaceSaysNothing(t *testing.T) {
	ms := NewMediaSwitch()
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	if got := ms.ReplaceProgramme("stream-a", newTestWebRTCSource("stream-a")); got != nil {
		t.Fatalf("ReplaceProgramme on a free id returned %v, want nil", got)
	}
	expectNoMessage(t, app, 300*time.Millisecond)
}

func TestRepublishLeavesAdViewersOnTheirAdButTellsThem(t *testing.T) {
	ms := NewMediaSwitch()
	ms.AddSource("stream-a", &fakeSource{typ: "webrtc"})
	ad := &fakeSource{typ: "file"}
	ms.AddSource("ad--bob-1", ad)
	onAd := connectViewerApp(t, ms, "viewer-a--bob", true)
	watch(t, ms, onAd, "stream-a")
	watch(t, ms, onAd, "ad--bob-1")
	onProgramme := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, onProgramme, "stream-a")

	fresh := newTestWebRTCSource("stream-a")
	ms.ReplaceProgramme("stream-a", fresh)

	expectResumed(t, onAd, "stream-a")
	expectResumed(t, onProgramme, "stream-a")
	waitSubscribedTo(t, onProgramme.v, fresh)
	if got := onAd.v.CurrentSourceID(); got != "ad--bob-1" {
		t.Fatalf("the ad viewer was moved to %q", got)
	}
	onAd.v.mu.RLock()
	active := onAd.v.activeSource
	onAd.v.mu.RUnlock()
	if active != ad || subscribed(fresh, onAd.v.id) {
		t.Fatal("the replace pulled the ad viewer off its ad")
	}
	if got := onAd.v.ProgrammeSourceID(); got != "stream-a" {
		t.Fatalf("the ad viewer's programme = %q, want stream-a", got)
	}
}

// Stop() closes the old PeerConnection, and its Closed handler fires after the new source
// is in the map: it must neither hold the new source nor tell anyone "paused".
func TestTheOldSourcesLateCloseDoesNotHoldTheNewOne(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	old.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", old)
	ms.watchPublisher("stream-a", old)
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	fresh := newTestWebRTCSource("stream-a")
	ms.watchPublisher("stream-a", fresh)
	ms.ReplaceProgramme("stream-a", fresh)
	expectResumed(t, app, "stream-a")

	old.connectionStateChanged(webrtc.PeerConnectionStateClosed)

	if r := fresh.heldFor(); r != "" {
		t.Fatalf("the new source was held (%q) by the old one's late Closed", r)
	}
	expectNoMessage(t, app, 300*time.Millisecond)
}

// A re-publish brings a new SSRC with its own random RTP timestamps. The recording must
// carry on one frame after where it stopped, not jump or wrap.
func TestTheRecordingCarriesOnAcrossARepublish(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	ms.watchPublisher("stream-a", old)
	rec, capture := recorderWithCapture(t, old, "rec-carry")
	defer rec.Finalise()
	ms.RegisterRecorder("stream-a", rec)

	var oldWin seqWindow
	for _, fr := range buildVP8Stream(10, 2, 100, 100, 1_000_000, 10) {
		for _, pkt := range fr.pkts {
			old.ingest(&oldWin, "video", pkt)
		}
	}
	// Frame 9 waits in the sample builder for the next packet; 0-8 are written.
	waitUntil(t, 3*time.Second, "pre-hold frames written", func() bool { return len(capture.snapshot()) == 9 })
	if _, err := ms.HoldProgramme("stream-a", old, holdPublisherGone); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	before := capture.snapshot()
	lastBefore := before[len(before)-1].tsMs

	fresh := newTestWebRTCSource("stream-a")
	ms.ReplaceProgramme("stream-a", fresh)
	var newWin seqWindow
	for _, fr := range buildVP8Stream(5, 2, 100, 60000, 0xF0000000, 2000) {
		for _, pkt := range fr.pkts {
			pkt.SSRC = 0xCAFE
			fresh.ingest(&newWin, "video", pkt)
		}
	}

	waitUntil(t, 3*time.Second, "post-move frames written", func() bool {
		return len(capture.snapshot()) >= len(before)+4
	})
	after := capture.snapshot()[len(before):]
	if !after[0].key {
		t.Fatal("the recording carried on with an inter-frame")
	}
	if gap := after[0].tsMs - lastBefore; gap < 0 || gap > 100 {
		t.Fatalf("first block after the move is %d ms after the last before the hold, want 0-100", gap)
	}
	for i := 1; i < len(after); i++ {
		if d := after[i].tsMs - after[i-1].tsMs; d < 40 || d > 43 {
			t.Fatalf("block %d after the move is %d ms after the previous one, want ~41.7", i, d)
		}
	}
	ms.mu.RLock()
	recorders := len(ms.recorders)
	ms.mu.RUnlock()
	if recorders != 1 || ms.GetRecorder("stream-a") != rec {
		t.Fatalf("%d recorders after the replace, want the one recorder carried over", recorders)
	}
	if s := rec.State(); s != RecordingActive {
		t.Fatalf("recorder state = %s, want %s", s, RecordingActive)
	}
	if subscribed(old, "recorder-rec-carry") || !subscribed(fresh, "recorder-rec-carry") {
		t.Fatal("the recorder is not subscribed to the new source alone")
	}
}

// The same rebase holds for audio: the first Opus frame from the new publisher lands one
// frame after the last one written.
func TestTheRecordingsAudioCarriesOnAcrossARepublish(t *testing.T) {
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	rec := newTestRecorder(t, old, "rec-audio")
	defer rec.Finalise()
	audio := &captureBlockWriter{}
	rec.mu.Lock()
	rec.audioTrack = audio
	rec.mu.Unlock()
	ms.RegisterRecorder("stream-a", rec)

	var oldWin, newWin seqWindow
	for i := 0; i < 5; i++ {
		old.ingest(&oldWin, "audio", makeOpusPkt(uint16(i), 5000+uint32(i)*960))
	}
	if _, err := ms.HoldProgramme("stream-a", old, holdPublisherGone); err != nil {
		t.Fatal(err)
	}
	fresh := newTestWebRTCSource("stream-a")
	ms.ReplaceProgramme("stream-a", fresh)
	for i := 0; i < 3; i++ {
		fresh.ingest(&newWin, "audio", makeOpusPkt(uint16(900+i), 0xFFFFFC00+uint32(i)*960))
	}

	got := audio.snapshot()
	if len(got) != 8 {
		t.Fatalf("%d audio blocks written, want 8", len(got))
	}
	for i := 1; i < len(got); i++ {
		if d := got[i].tsMs - got[i-1].tsMs; d != 20 {
			t.Fatalf("audio block %d is %d ms after the previous one, want 20", i, d)
		}
	}
}

func TestAHostPausedRecordingStaysPausedAfterARepublish(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	ms := NewMediaSwitch()
	ms.captionCfg.Enabled = true
	first := newTestWebRTCSource("stream-x")
	ms.AddSource("stream-x", first)
	rec := newTestRecorder(t, first, "rec-host")
	defer rec.Finalise()
	ms.RegisterRecorder("stream-x", rec)
	ms.SetCaptionFlag("stream-x", true)
	ms.AttachCaptionRecording("stream-x", rec.ID())
	// The host pauses the recording (what the pause route does), then drops.
	rec.Pause()
	ms.PauseCaptionRecording("stream-x")
	if _, err := ms.HoldProgramme("stream-x", first, holdPublisherGone); err != nil {
		t.Fatal(err)
	}

	fresh := newTestWebRTCSource("stream-x")
	ms.ReplaceProgramme("stream-x", fresh)

	if s := rec.State(); s != RecordingPaused {
		t.Fatalf("recorder state = %s after the replace, want it still paused", s)
	}
	if !subscribed(fresh, "recorder-rec-host") || subscribed(first, "recorder-rec-host") {
		t.Fatal("the paused recorder did not move to the new source")
	}
	tap := ms.captionTaps["stream-x"]
	tap.mu.Lock()
	open := tap.winOpen
	tap.mu.Unlock()
	if open {
		t.Fatal("the replace reopened the caption recording window of a host-paused recording")
	}
}

func TestTheCaptionTapMovesWithARepublish(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	ms := NewMediaSwitch()
	ms.captionCfg.Enabled = true
	first := newTestWebRTCSource("stream-x")
	ms.AddSource("stream-x", first)
	ms.SetCaptionFlag("stream-x", true)
	ms.AttachCaptionRecording("stream-x", "")
	if ms.captionTaps["stream-x"] == nil {
		t.Fatal("opt-in did not attach a tap")
	}

	fresh := newTestWebRTCSource("stream-x")
	ms.ReplaceProgramme("stream-x", fresh)

	if !subscribed(fresh, "captions-stream-x") {
		t.Fatal("the caption tap is not subscribed to the new source")
	}
	if subscribed(first, "captions-stream-x") {
		t.Fatal("the caption tap is still subscribed to the old source")
	}
}

// The replace collects the viewers to move under ms.mu and moves them after unlocking.
// One that mm-core switched onto an ad in between must stay on the ad.
func TestAViewerThatWentToAnAdMeanwhileIsNotMoved(t *testing.T) {
	v := capturingViewer(t, "viewer-a--bob", 0)
	v.mu.Lock()
	v.currentSource = "ad--bob-1"
	v.mu.Unlock()

	v.switchToIfOn("stream-a", newTestWebRTCSource("stream-a"))

	v.mu.RLock()
	current, pending := v.currentSource, v.pendingSource
	v.mu.RUnlock()
	if current != "ad--bob-1" || pending != nil {
		t.Fatalf("viewer moved to %q (pending %v), want it left on its ad", current, pending)
	}
}

// A hold that passed its compare just before a replace must not land its side effects on
// the recorder the replace has moved: the recording would stay paused under a live
// programme. The hook runs between the hold's compare and its side effects and starts the
// replace there; the replace must wait for the hold to finish, then resume the recording.
func TestAHoldStraddlingAReplaceDoesNotLeaveTheRecordingPaused(t *testing.T) {
	ms := NewMediaSwitch()
	old := newTestWebRTCSource("stream-a")
	ms.AddSource("stream-a", old)
	rec := newTestRecorder(t, old, "rec-straddle")
	defer rec.Finalise()
	ms.RegisterRecorder("stream-a", rec)
	fresh := newTestWebRTCSource("stream-a")

	replaced := make(chan struct{})
	holdCompared = func() {
		go func() {
			ms.ReplaceProgramme("stream-a", fresh)
			close(replaced)
		}()
		// Long enough for an unserialised replace to finish before the hold's side effects.
		time.Sleep(100 * time.Millisecond)
	}
	defer func() { holdCompared = nil }()

	if _, err := ms.HoldProgramme("stream-a", old, holdPublisherGone); err != nil {
		t.Fatalf("HoldProgramme: %v", err)
	}
	select {
	case <-replaced:
	case <-time.After(3 * time.Second):
		t.Fatal("the replace never finished")
	}

	if s := rec.State(); s != RecordingActive {
		t.Fatalf("recorder state = %s after hold+replace, want %s", s, RecordingActive)
	}
	if r := fresh.heldFor(); r != "" {
		t.Fatalf("the new source is held (%q)", r)
	}
	if !subscribed(fresh, "recorder-rec-straddle") {
		t.Fatal("the recorder did not move to the new source")
	}
}
