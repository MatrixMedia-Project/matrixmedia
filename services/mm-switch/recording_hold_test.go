// SPDX-License-Identifier: Apache-2.0
//
// How long the files of a recording count as "in use": until nothing writes them any more,
// however the recording ended. Not longer, or they could never be deleted; not shorter, or
// something would write into files that are gone.

package main

import (
	"net/http"
	"os"
	"strings"
	"sync"
	"testing"
	"time"
)

func deleteRecording(t *testing.T, id string) int {
	t.Helper()
	code, _ := call(t, roleServer, "DELETE", "/api/recordings/"+id, "")
	return code
}

// waitDeleted deletes a recording as soon as that is allowed, and fails if files are left.
func waitDeleted(t *testing.T, dir, id string) {
	t.Helper()
	waitFor(t, "the delete of "+id+" to be accepted", func() bool { return deleteRecording(t, id) == http.StatusOK })
	for _, name := range filesIn(t, dir) {
		if isRecordingFile(id, name) {
			t.Fatalf("%s is still there after the delete", name)
		}
	}
}

// holdsOn is how many are writing the files of a recording.
func holdsOn(id string) int {
	recordingsInUse.mu.Lock()
	defer recordingsInUse.mu.Unlock()
	return recordingsInUse.holds[id]
}

// recordOnStream1 starts recording id on a new source stream-1.
func recordOnStream1(t *testing.T, id string) *WebRTCSource {
	t.Helper()
	setSwitch(NewMediaSwitch())
	src := newTestWebRTCSource("stream-1")
	mediaSwitch.AddSource("stream-1", src)
	if code, body := startRecording(t, id); code != http.StatusOK {
		t.Fatalf("record start: %d %v", code, body)
	}
	return src
}

func TestTheFilesOfAFailedRecordingCanBeDeleted(t *testing.T) {
	for _, mode := range []string{recorderModeAsync, recorderModeInline} {
		t.Run(mode, func(t *testing.T) {
			t.Setenv(recorderIsolationEnv, mode)
			dir := useRecordingsDir(t)
			src := recordOnStream1(t, "F_rec1")
			rec := mediaSwitch.GetRecorder("stream-1")

			setCodec(src, "video/H264") // it arrives after the recording began
			src.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
			waitForState(t, rec, RecordingFailed)
			waitDeleted(t, dir, "F_rec1")

			// mm-core still learns that it failed.
			code, body := call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", "")
			if code != http.StatusOK || body["state"] != "failed" {
				t.Fatalf("finalise after the failure: %d %v, want 200 failed", code, body)
			}
			if left := filesIn(t, dir); len(left) != 0 {
				t.Fatalf("finalising a deleted recording left %v", left)
			}
		})
	}
}

// A writer that hangs on the disk may go on once the disk answers, so the files stay in use
// until it is gone, also after markFailed has stopped waiting for it.
func TestAFailedRecordingIsInUseUntilItsWriterIsGone(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "F_rec2")
	rec := mediaSwitch.GetRecorder("stream-1")
	stuck := &orderWriter{entered: make(chan struct{}, 1), gate: make(chan struct{})}
	rec.mu.Lock()
	rec.audioTrack = stuck
	rec.mu.Unlock()
	src.ingest(&seqWindow{}, "audio", makeOpusPkt(1, 0))
	<-stuck.entered // not only taken by the writer: it hangs in the write

	rec.markFailed("test", false)
	if code := deleteRecording(t, "F_rec2"); code != http.StatusConflict {
		t.Fatalf("delete while the writer hangs answered %d, want 409", code)
	}
	close(stuck.gate)
	waitDeleted(t, dir, "F_rec2")
}

// captionsOn turns live captions on for stream-1. Nothing is transcribed without audio.
func captionsOn(t *testing.T) *captionTap {
	t.Helper()
	mediaSwitch.captionCfg.Enabled = true
	if code, body := call(t, roleServer, "POST", "/api/sources/stream-1/captions", `{"on":true}`); code != http.StatusOK {
		t.Fatalf("captions on: %d %v", code, body)
	}
	mediaSwitch.mu.RLock()
	defer mediaSwitch.mu.RUnlock()
	return mediaSwitch.captionTaps["stream-1"]
}

// The live captions go on after the recording failed, but not into its files, and turning
// them off and on again does not bring a file back.
func TestCaptionsStopWritingIntoAFailedRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "F_rec3")
	rec := mediaSwitch.GetRecorder("stream-1")
	tap := captionsOn(t)
	t.Cleanup(func() { mediaSwitch.StopCaptionTap("stream-1") })
	tap.appendFinal(captionFinal{T0: 0, T1: 1, Text: "during"})

	setCodec(src, "video/H264")
	src.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
	waitForState(t, rec, RecordingFailed)
	waitFor(t, "the captions to leave the recording", func() bool {
		tap.fileMu.Lock()
		defer tap.fileMu.Unlock()
		return tap.finalsFile == nil
	})
	tap.appendFinal(captionFinal{T0: 9, T1: 10, Text: "afterwards"})
	if raw, _ := os.ReadFile(liveFinalsPath("F_rec3")); !strings.Contains(string(raw), "during") || strings.Contains(string(raw), "afterwards") {
		t.Fatalf("stored speech: %s", raw)
	}
	waitDeleted(t, dir, "F_rec3")

	captionsOn(t)
	call(t, roleServer, "POST", "/api/sources/stream-1/captions", `{"on":false}`)
	captionsOn(t)
	if left := filesIn(t, dir); len(left) != 0 {
		t.Fatalf("turning the captions on again left %v", left)
	}
}

// The same at any moment: captions that are being turned on while the recording fails and is
// deleted must not bring its captions file back.
func TestTurningCaptionsOnDuringADeleteLeavesNoFile(t *testing.T) {
	dir := useRecordingsDir(t)
	round := func() {
		recordOnStream1(t, "F_rec5")
		rec := mediaSwitch.GetRecorder("stream-1")
		captionsOn(t)
		var toggles sync.WaitGroup
		stop := make(chan struct{})
		for range 2 {
			toggles.Go(func() {
				for {
					select {
					case <-stop:
						return
					default:
						call(t, roleServer, "POST", "/api/sources/stream-1/captions", `{"on":true}`)
					}
				}
			})
		}
		defer mediaSwitch.StopCaptionTap("stream-1")
		defer toggles.Wait()
		defer close(stop)
		rec.markFailed("test", false)
		waitDeleted(t, dir, "F_rec5")
	}
	for range 150 {
		round()
		if left := filesIn(t, dir); len(left) != 0 {
			t.Fatalf("after the delete: %v", left)
		}
	}
}

// What was said while the recording is paused is not part of it, also when the captions are
// turned on during the pause.
func TestCaptionsTurnedOnDuringAPauseWaitForTheRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	recordOnStream1(t, "F_rec4")
	call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
	tap := captionsOn(t)
	t.Cleanup(func() { mediaSwitch.StopCaptionTap("stream-1") })
	open := func() bool {
		tap.mu.Lock()
		defer tap.mu.Unlock()
		return tap.winOpen
	}
	if open() {
		t.Error("the captions are stored while the recording is paused")
	}
	if code, _ := startRecording(t, "F_rec4"); code != http.StatusOK || !open() {
		t.Errorf("resume answered %d, captions stored: %v; want 200 and true", code, open())
	}
	call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", "")
	waitDeleted(t, dir, "F_rec4")
}

// Captions are turned on while the recording is paused or closed. Whoever does that finds no
// captions to stop, because they are only just beginning.
func TestCaptionsThatBeginWhileTheRecordingStops(t *testing.T) {
	for name, stop := range map[string]func(rec *WebMRecorder){
		"paused": func(rec *WebMRecorder) {
			rec.pauseForHold()
			mediaSwitch.PauseCaptionRecording("stream-1")
		},
		"closed": (*WebMRecorder).Finalise,
	} {
		t.Run(name, func(t *testing.T) {
			t.Setenv("PATH", "") // nothing is converted
			dir := useRecordingsDir(t)
			src := recordOnStream1(t, "F_rec6")
			rec := mediaSwitch.GetRecorder("stream-1")
			rec.mu.Lock()
			unsub := rec.unsubFn
			rec.unsubFn = nil // closing must not wait for the source, which is locked below
			rec.mu.Unlock()
			defer unsub()

			src.mu.RLock() // the captions are attached, but cannot listen to the source yet
			var tap *captionTap
			begun := make(chan struct{})
			go func() { defer close(begun); tap = captionsOn(t) }()
			waitFor(t, "the captions to begin", func() bool {
				mediaSwitch.mu.RLock()
				defer mediaSwitch.mu.RUnlock()
				return mediaSwitch.captionTaps["stream-1"] != nil
			})
			stop(rec)
			src.mu.RUnlock()
			<-begun
			defer mediaSwitch.StopCaptionTap("stream-1")
			tap.mu.Lock()
			stored := tap.winOpen
			tap.mu.Unlock()
			if stored {
				t.Errorf("the captions are stored though the recording is %s", rec.State())
			}
			rec.Finalise()
			waitDeleted(t, dir, "F_rec6")
		})
	}
}

// The recording failed a while ago, and mm-core asks now how it ended. Its captions file is
// written for that answer, so until then the files cannot be deleted.
func TestAFinaliseOfAClosedRecordingHoldsItsFiles(t *testing.T) {
	dir := useRecordingsDir(t)
	recordOnStream1(t, "F_rec7")
	rec := mediaSwitch.GetRecorder("stream-1")
	tap := captionsOn(t)
	defer mediaSwitch.StopCaptionTap("stream-1")
	tap.mu.Lock()
	tap.clockSec, tap.pending, tap.pendingT0, tap.pendingT1 = 10, "spoken", 1, 2
	tap.mu.Unlock()
	rec.markFailed("test", false)
	<-rec.done

	tap.mu.Lock() // the finalise waits here for the captions
	var code int
	var body map[string]any
	answered := make(chan struct{})
	go func() { defer close(answered); code, body = finaliseStream1(t, "") }()
	waitFor(t, "the finalise", func() bool { return recorderState(t, "stream-1") == "none" })
	if code := deleteRecording(t, "F_rec7"); code != http.StatusConflict {
		t.Errorf("delete before the captions file is written: %d, want 409", code)
	}
	tap.mu.Unlock()
	<-answered
	if code != http.StatusOK || body["state"] != "failed" || body["live_vtt"] == nil {
		t.Errorf("%d %v, want 200 failed with the captions file", code, body)
	}
	waitDeleted(t, dir, "F_rec7")
}

// Without its source a recording gets nothing more: it is closed. mm-core may ask only
// afterwards how it ended, because an encoder that hangs up removes its source itself.
func TestRemovingASourceClosesItsRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "R_rec1")
	rec := mediaSwitch.GetRecorder("stream-1")
	src.ingest(&seqWindow{}, "audio", makeOpusPkt(1, 0))

	if code, _ := call(t, roleServer, "DELETE", "/api/sources/stream-1", ""); code != http.StatusOK {
		t.Fatalf("source removal: %d", code)
	}
	waitForState(t, rec, RecordingFinished)
	code, body := call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", "")
	if code != http.StatusOK || body["state"] != "finished" || !strings.HasSuffix(body["path"].(string), "/R_rec1.webm") {
		t.Fatalf("finalise after the removal: %d %v, want 200 finished", code, body)
	}
	waitDeleted(t, dir, "R_rec1")
}

// A clean-up that names a source which is not there any more must not touch the recording
// that goes on with its successor.
func TestARecordingThatMovedToANewSourceIsNotClosed(t *testing.T) {
	dir := useRecordingsDir(t)
	old := recordOnStream1(t, "R_rec2")
	rec := mediaSwitch.GetRecorder("stream-1")
	fresh := newTestWebRTCSource("stream-1")
	mediaSwitch.ReplaceProgramme("stream-1", fresh)
	mediaSwitch.RemoveSourceIf("stream-1", old)
	time.Sleep(20 * time.Millisecond) // a close would happen in the background
	if st := rec.State(); st != RecordingActive {
		t.Fatalf("the recording is %q, want it to go on", st)
	}
	if code := deleteRecording(t, "R_rec2"); code != http.StatusConflict {
		t.Fatalf("delete of the running recording answered %d, want 409", code)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "R_rec2")
}

// The app takes over at the moment the encoder hangs up: the source is gone, its recording is
// not closed yet, and the broadcast goes on with a new source. So does the recording.
func TestATakeOverDuringTheRemovalKeepsTheRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	old := recordOnStream1(t, "R_rec4")
	rec := mediaSwitch.GetRecorder("stream-1")
	tap := captionsOn(t)
	reached, goOn := make(chan struct{}), make(chan struct{})
	tap.mu.Lock()
	unsub := tap.unsub
	tap.unsub = func() { close(reached); <-goOn; unsub() }
	tap.mu.Unlock()
	removed := make(chan struct{})
	go func() { defer close(removed); mediaSwitch.RemoveSourceIf("stream-1", old) }()
	<-reached
	fresh := newTestWebRTCSource("stream-1")
	mediaSwitch.ReplaceProgramme("stream-1", fresh)
	close(goOn)
	<-removed
	time.Sleep(50 * time.Millisecond) // a close would happen in the background
	if st := rec.State(); st != RecordingActive || !subscribed(fresh, "recorder-R_rec4") {
		t.Errorf("the recording is %q, want it to go on with the new source", st)
	}
	if code, body := startRecording(t, "R_rec4"); code != http.StatusOK {
		t.Errorf("a press for it: %d %v, want 200", code, body)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitForState(t, rec, RecordingFinished)
	waitDeleted(t, dir, "R_rec4")
}

// The other way round: the broadcast ends while the app takes over, before the recording has
// moved to the new source. Without a source it must not go on.
func TestARemovalDuringATakeOverClosesTheRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	old := recordOnStream1(t, "R_rec5")
	rec := mediaSwitch.GetRecorder("stream-1")
	fresh := newTestWebRTCSource("stream-1")
	old.mu.RLock() // the recorder cannot leave the old source yet
	replaced := make(chan struct{})
	go func() { defer close(replaced); mediaSwitch.ReplaceProgramme("stream-1", fresh) }()
	waitFor(t, "the new source", func() bool { return mediaSwitch.GetSource("stream-1") == Source(fresh) })
	mediaSwitch.RemoveSource("stream-1")
	time.Sleep(50 * time.Millisecond) // the close happens in the background
	old.mu.RUnlock()
	<-replaced
	waitForState(t, rec, RecordingFinished)
	waitDeleted(t, dir, "R_rec5")
}

// Record start and the removal of the source at the same moment: whoever is first, no
// recorder goes on without a source, and no file stays in use.
func TestARecordStartDuringTheRemovalLeavesNothingInUse(t *testing.T) {
	dir := useRecordingsDir(t)
	for i := range 40 {
		setSwitch(NewMediaSwitch())
		mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
		var both sync.WaitGroup
		both.Add(2)
		go func() { defer both.Done(); startRecording(t, "R_rec3") }()
		go func() {
			defer both.Done()
			time.Sleep(time.Duration(i) * 25 * time.Microsecond)
			mediaSwitch.RemoveSource("stream-1")
		}()
		both.Wait()
		if rec := mediaSwitch.GetRecorder("stream-1"); rec != nil {
			waitForState(t, rec, RecordingFinished)
		}
		waitDeleted(t, dir, "R_rec3")
	}
}
