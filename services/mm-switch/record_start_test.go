// SPDX-License-Identifier: Apache-2.0
//
// What record start and finalise answer, and which recording they act on. mm-core keeps one
// row per recording id, so an answer about another recording than it asked for, or a 200
// while nothing is recorded, ends in rows that do not match the files.

package main

import (
	"fmt"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"
)

func recorderState(t *testing.T, source string) string {
	t.Helper()
	rec := mediaSwitch.GetRecorder(source)
	if rec == nil {
		return "none"
	}
	return string(rec.State())
}

func postRecord(t *testing.T, body string) (int, map[string]any) {
	t.Helper()
	return call(t, roleServer, "POST", "/api/sources/stream-1/record", body)
}

// failRecording makes the recorder of stream-1 give up, as a VP9 track does.
func failRecording(t *testing.T, src *WebRTCSource) {
	t.Helper()
	rec := mediaSwitch.GetRecorder("stream-1")
	setCodec(src, "video/VP9")
	src.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
	waitForState(t, rec, RecordingFailed)
	setCodec(src, "video/VP8")
}

func TestAPressContinuesTheRecordingItNames(t *testing.T) {
	dir := useRecordingsDir(t)
	recordOnStream1(t, "S_rec1")
	for _, tc := range []struct{ name, body string }{
		{"the same id", `{"recording_id":"S_rec1"}`},
		{"an empty id", `{"recording_id":""}`},
		{"no id", `{"captions":false}`},
		{"no body", ``},
		{"not JSON", `recording_id=S_rec1`},
	} {
		for _, before := range []string{"recording", "paused"} {
			if before == "paused" {
				call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
			}
			code, body := postRecord(t, tc.body)
			if code != http.StatusOK || body["state"] != "recording" || body["recording_id"] != "S_rec1" ||
				body["id"] != "stream-1" || !strings.HasSuffix(fmt.Sprint(body["path"]), "/S_rec1.webm") {
				t.Errorf("%s while %s: %d %v, want 200 for S_rec1", tc.name, before, code, body)
			}
			if st := recorderState(t, "stream-1"); st != "recording" {
				t.Errorf("%s while %s: the recorder is %q afterwards", tc.name, before, st)
			}
		}
	}
	if left := filesIn(t, dir); len(left) != 1 {
		t.Errorf("files %v, want the one recording", left)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
}

func TestAPressForAnotherRecordingChangesNothing(t *testing.T) {
	dir := useRecordingsDir(t)
	recordOnStream1(t, "S_rec1")
	for _, before := range []string{"recording", "paused"} {
		if before == "paused" {
			call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
		}
		for _, tc := range []struct {
			body string
			code int
			want map[string]any
		}{
			{`{"recording_id":"S_rec2"}`, 409, map[string]any{"error": "recording_id_mismatch", "recording_id": "S_rec1"}},
			{`{"recording_id":"../S_rec1"}`, 400, nil},
			{`{"recording_id":"` + strings.Repeat("a", maxBodyBytes) + `"}`, 413, map[string]any{"error": "request body too large"}},
		} {
			code, body := postRecord(t, tc.body)
			if code != tc.code || (tc.want != nil && fmt.Sprint(body) != fmt.Sprint(tc.want)) {
				t.Errorf("%.40s while %s: %d %v, want %d %v", tc.body, before, code, body, tc.code, tc.want)
			}
			if st := recorderState(t, "stream-1"); st != before {
				t.Errorf("%.40s: the recorder went from %s to %s", tc.body, before, st)
			}
		}
	}
	if left := filesIn(t, dir); len(left) != 1 || left[0] != "S_rec1.webm" {
		t.Errorf("files %v, want only S_rec1.webm", left)
	}
	if code := deleteRecording(t, "S_rec2"); code != http.StatusOK {
		t.Errorf("the refused id is still in use: delete answered %d", code)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
}

func TestAPressAfterAFailure(t *testing.T) {
	t.Run("the same id", func(t *testing.T) {
		dir := useRecordingsDir(t)
		failRecording(t, recordOnStream1(t, "S_rec1"))
		code, body := startRecording(t, "S_rec1")
		if code != 409 || body["error"] != "recording_failed" || body["recording_id"] != "S_rec1" {
			t.Fatalf("answered %d %v, want 409 recording_failed", code, body)
		}
		if st := recorderState(t, "stream-1"); st != "none" {
			t.Fatalf("the failed recorder is still there (%s)", st)
		}
		// Its file stays, and a new recording never takes its place.
		if code, body := startRecording(t, "S_rec1"); code != 409 || body["error"] != "recording_exists" {
			t.Fatalf("the same id again: %d %v, want 409 recording_exists", code, body)
		}
		waitDeleted(t, dir, "S_rec1")
	})
	t.Run("a new id", func(t *testing.T) {
		dir := useRecordingsDir(t)
		failRecording(t, recordOnStream1(t, "S_rec1"))
		code, body := startRecording(t, "S_rec2")
		if code != 200 || body["recording_id"] != "S_rec2" || body["state"] != "recording" {
			t.Fatalf("answered %d %v, want 200 for S_rec2", code, body)
		}
		waitDeleted(t, dir, "S_rec1")
		if left := filesIn(t, dir); len(left) != 1 || left[0] != "S_rec2.webm" {
			t.Fatalf("files %v, want S_rec2.webm", left)
		}
		mediaSwitch.RemoveSource("stream-1")
		waitDeleted(t, dir, "S_rec2")
	})
	t.Run("without an id", func(t *testing.T) {
		dir := useRecordingsDir(t)
		failRecording(t, recordOnStream1(t, "S_rec1"))
		if code, body := postRecord(t, `{}`); code != 400 {
			t.Fatalf("answered %d %v, want 400", code, body)
		}
		if st := recorderState(t, "stream-1"); st != "none" {
			t.Fatalf("the failed recorder is still there (%s)", st)
		}
		waitDeleted(t, dir, "S_rec1")
	})
}

// The source went away and its recording was closed: a press must not be told that it goes on.
func TestAPressAfterTheSourceWasRemoved(t *testing.T) {
	for id, want := range map[string]int{"S_rec1": 409, "S_rec2": 404} {
		dir := useRecordingsDir(t)
		recordOnStream1(t, "S_rec1")
		rec := mediaSwitch.GetRecorder("stream-1")
		mediaSwitch.RemoveSource("stream-1")
		waitForState(t, rec, RecordingFinished)
		code, body := startRecording(t, id)
		if code != want || (want == 409 && body["error"] != "recording_exists") {
			t.Errorf("%s: %d %v, want %d", id, code, body, want)
		}
		waitDeleted(t, dir, "S_rec1")
		if left := filesIn(t, dir); len(left) != 0 {
			t.Errorf("%s: left %v", id, left)
		}
	}
}

// The encoder hung up and published again while the broadcast went on. The recording until then
// is complete, so it is not reported as failed: mm-core keeps it and goes on with the next one.
func TestAPressAfterTheEncoderPublishedAgain(t *testing.T) {
	t.Setenv("PATH", "") // nothing is converted
	dir := useRecordingsDir(t)
	old := recordOnStream1(t, "S_rec1")
	rec := mediaSwitch.GetRecorder("stream-1")
	mediaSwitch.RemoveSourceIf("stream-1", old)
	mediaSwitch.AddSourceIfAbsent("stream-1", newTestWebRTCSource("stream-1"))
	waitForState(t, rec, RecordingFinished)
	for _, press := range []string{"first", "second"} {
		if code, body := startRecording(t, "S_rec1"); code != 409 || body["error"] != "recording_exists" {
			t.Errorf("%s press for the same id: %d %v, want 409 recording_exists", press, code, body)
		}
	}
	if code, body := startRecording(t, "S_rec2"); code != 200 || body["recording_id"] != "S_rec2" {
		t.Errorf("a press for the next id: %d %v, want 200", code, body)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
	waitDeleted(t, dir, "S_rec2")
}

// The same while the source is still being removed: its recording is closed last.
func TestAPressWhileTheSourceIsRemoved(t *testing.T) {
	dir := useRecordingsDir(t)
	recordOnStream1(t, "S_rec1")
	tap := captionsOn(t)
	reached, goOn := make(chan struct{}), make(chan struct{})
	tap.mu.Lock()
	unsub := tap.unsub
	tap.unsub = func() { close(reached); <-goOn; unsub() }
	tap.mu.Unlock()
	removed := make(chan struct{})
	go func() { defer close(removed); mediaSwitch.RemoveSource("stream-1") }()
	<-reached
	if code, body := startRecording(t, "S_rec1"); code != http.StatusNotFound {
		t.Errorf("answered %d %v, want 404", code, body)
	}
	// Nor does it go on with the next source, when the encoder is back already.
	mediaSwitch.AddSourceIfAbsent("stream-1", newTestWebRTCSource("stream-1"))
	if code, body := startRecording(t, "S_rec1"); code != http.StatusNotFound {
		t.Errorf("with a new source: %d %v, want 404", code, body)
	}
	close(goOn)
	<-removed
	waitDeleted(t, dir, "S_rec1")
}

func TestARecordingThatIsBeingDeletedIsReportedBeforeItsCodec(t *testing.T) {
	useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	src := newTestWebRTCSource("stream-1")
	setCodec(src, "video/VP9")
	mediaSwitch.AddSource("stream-1", src)
	unlock, _ := recordingsInUse.lockForDelete("S_rec1")
	defer unlock()
	if code, body := startRecording(t, "S_rec1"); code != 409 || body["error"] != "recording_in_use" {
		t.Fatalf("answered %d %v, want 409 recording_in_use", code, body)
	}
}

func TestConcurrentPressesMakeOneRecording(t *testing.T) {
	const presses = 8
	for name, id := range map[string]func(i int) string{
		"one id":        func(int) string { return "S_rec1" },
		"different ids": func(i int) string { return fmt.Sprintf("S_rec%d", i+1) },
	} {
		t.Run(name, func(t *testing.T) {
			for range 15 {
				dir := useRecordingsDir(t)
				setSwitch(NewMediaSwitch())
				src := newTestWebRTCSource("stream-1")
				mediaSwitch.AddSource("stream-1", src)
				codes, bodies := make([]int, presses), make([]map[string]any, presses)
				var all sync.WaitGroup
				for i := range presses {
					all.Go(func() { codes[i], bodies[i] = startRecording(t, id(i)) })
				}
				all.Wait()
				rec := mediaSwitch.GetRecorder("stream-1")
				if rec == nil {
					t.Fatalf("no recorder; answers %v", codes)
				}
				for i := range presses {
					want := 409
					if id(i) == rec.ID() {
						want = 200
					}
					if codes[i] != want || bodies[i]["recording_id"] != rec.ID() {
						t.Fatalf("press for %s: %d %v while %s runs", id(i), codes[i], bodies[i], rec.ID())
					}
					if id(i) != rec.ID() {
						if code := deleteRecording(t, id(i)); code != 200 {
							t.Fatalf("%s is in use though it was refused: %d", id(i), code)
						}
					}
				}
				if left := filesIn(t, dir); len(left) != 1 || left[0] != rec.ID()+".webm" {
					t.Fatalf("files %v while %s runs", left, rec.ID())
				}
				src.mu.RLock()
				n := len(src.subscribers)
				src.mu.RUnlock()
				if n != 1 {
					t.Fatalf("%d recorders listen to the source", n)
				}
				mediaSwitch.RemoveSource("stream-1")
				waitDeleted(t, dir, rec.ID())
			}
		})
	}
}

// Whatever happens to a recording while it starts, a 200 means that it runs, and any other
// answer leaves neither a recorder nor a file.
func TestARecordingThatFailsWhileItStartsIsNotAnnounced(t *testing.T) {
	expectRefused := func(t *testing.T, dir string, code int, body map[string]any) {
		t.Helper()
		failed := code == http.StatusConflict && body["error"] == "recording_failed" && body["recording_id"] == "S_rec1"
		if !failed && code != http.StatusUnprocessableEntity { // 422: the codec was known before the press
			t.Fatalf("answered %d %v, want 409 recording_failed", code, body)
		}
		if st, left := recorderState(t, "stream-1"), filesIn(t, dir); st != "none" || len(left) != 0 {
			t.Fatalf("after %d %v: recorder %s, files %v", code, body, st, left)
		}
	}
	notRecordable := func(src *WebRTCSource) {
		setCodec(src, "video/VP9")
		src.fanout("video", makeVP8Pkt(true, 1, 0))
	}
	const subscriber = "recorder-S_rec1"

	t.Run("before the answer", func(t *testing.T) {
		dir := useRecordingsDir(t)
		setSwitch(NewMediaSwitch())
		src := newTestWebRTCSource("stream-1")
		mediaSwitch.AddSource("stream-1", src)
		var code int
		var body map[string]any
		answered := make(chan struct{})
		mediaSwitch.replaceMu.Lock() // the press waits here, between creating the recorder and registering it
		go func() { defer close(answered); code, body = startRecording(t, "S_rec1") }()
		waitFor(t, "the recorder to listen", func() bool { return subscribed(src, subscriber) })
		notRecordable(src)
		waitFor(t, "the recorder to give up", func() bool { return !subscribed(src, subscriber) })
		mediaSwitch.replaceMu.Unlock()
		<-answered
		if code != http.StatusConflict {
			t.Errorf("answered %d, want 409", code)
		}
		expectRefused(t, dir, code, body)
		waitDeleted(t, dir, "S_rec1")
	})
	t.Run("while its captions begin", func(t *testing.T) {
		dir := useRecordingsDir(t)
		setSwitch(NewMediaSwitch())
		src := newTestWebRTCSource("stream-1")
		mediaSwitch.AddSource("stream-1", src)
		tap := captionsOn(t)
		defer mediaSwitch.StopCaptionTap("stream-1")
		var code int
		var body map[string]any
		answered := make(chan struct{})
		tap.mu.Lock() // the press waits here, right before it creates the captions file
		go func() {
			defer close(answered)
			code, body = postRecord(t, `{"recording_id":"S_rec1","captions":true}`)
		}()
		waitFor(t, "the captions to be attached", func() bool { return holdsOn("S_rec1") == 2 })
		notRecordable(src)
		waitForState(t, mediaSwitch.GetRecorder("stream-1"), RecordingFailed)
		tap.mu.Unlock()
		<-answered
		expectRefused(t, dir, code, body)
		waitDeleted(t, dir, "S_rec1")
	})
	t.Run("after the answer", func(t *testing.T) {
		dir := useRecordingsDir(t)
		src := recordOnStream1(t, "S_rec1")
		if st := recorderState(t, "stream-1"); st != "recording" {
			t.Fatalf("answered 200, and the recorder is %s", st)
		}
		notRecordable(src)
		waitForState(t, mediaSwitch.GetRecorder("stream-1"), RecordingFailed)
		waitDeleted(t, dir, "S_rec1")
	})
	t.Run("at any moment", func(t *testing.T) {
		dir := useRecordingsDir(t)
		for i := range 60 {
			setSwitch(NewMediaSwitch())
			mediaSwitch.captionCfg.Enabled = true
			src := newTestWebRTCSource("stream-1")
			mediaSwitch.AddSource("stream-1", src)
			stop := make(chan struct{})
			var host sync.WaitGroup
			stopHost := sync.OnceFunc(func() { close(stop); host.Wait() })
			defer stopHost()
			host.Go(func() {
				time.Sleep(time.Duration(i) * 10 * time.Microsecond)
				for {
					select {
					case <-stop:
						return
					default:
						notRecordable(src)
					}
				}
			})
			code, body := postRecord(t, `{"recording_id":"S_rec1","captions":true}`)
			if code == http.StatusOK {
				if body["state"] != "recording" {
					t.Fatalf("200 with state %v", body["state"])
				}
				waitForState(t, mediaSwitch.GetRecorder("stream-1"), RecordingFailed)
			} else {
				expectRefused(t, dir, code, body)
			}
			stopHost()
			mediaSwitch.StopCaptionTap("stream-1")
			waitDeleted(t, dir, "S_rec1")
		}
	})
}

// The first packets can end a recorder before it knows how to leave the source, and also while
// it moves to another one.
func TestARecorderThatGaveUpDoesNotStayOnTheSource(t *testing.T) {
	src := newTestWebRTCSource("stream-1")
	rec := newTestRecorder(t, src, "S_rec1")
	rec.markFailed("test", false)
	if rec.subscribeTo(src) || subscribed(src, "recorder-S_rec1") {
		t.Error("a recorder that has failed still gets the packets of the source")
	}
}

func TestUnregisteringARecorderKeepsItsSuccessor(t *testing.T) {
	ms := NewMediaSwitch()
	first, second := &WebMRecorder{id: "S_rec1"}, &WebMRecorder{id: "S_rec2"}
	ms.RegisterRecorder("stream-1", second)
	ms.UnregisterRecorder("stream-1", first)
	if ms.GetRecorder("stream-1") != second {
		t.Error("the recorder of the next recording is gone")
	}
	ms.UnregisterRecorder("stream-1", second)
	if ms.GetRecorder("stream-1") != nil {
		t.Error("its own recorder is still there")
	}
}

func finaliseStream1(t *testing.T, body string) (int, map[string]any) {
	t.Helper()
	return call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", body)
}

func TestFinaliseClosesOnlyTheRecordingItNames(t *testing.T) {
	for _, body := range []string{`{"recording_id":"S_rec1"}`, `{}`, ``, `not JSON`} {
		dir := useRecordingsDir(t)
		recordOnStream1(t, "S_rec1")
		code, got := finaliseStream1(t, `{"recording_id":"S_rec2"}`)
		if code != 409 || got["error"] != "recording_id_mismatch" || got["recording_id"] != "S_rec1" {
			t.Fatalf("another id: %d %v, want 409 recording_id_mismatch", code, got)
		}
		if st := recorderState(t, "stream-1"); st != "recording" {
			t.Fatalf("another id: the recorder is %s", st)
		}
		code, got = finaliseStream1(t, body)
		if code != 200 || got["recording_id"] != "S_rec1" || got["state"] != "finished" {
			t.Fatalf("%q: %d %v, want 200 finished for S_rec1", body, code, got)
		}
		if code, _ = finaliseStream1(t, body); code != 404 {
			t.Fatalf("%q again: %d, want 404", body, code)
		}
		waitDeleted(t, dir, "S_rec1")
	}
}

// A failure stays known until somebody asks about that recording.
func TestFinaliseForAnotherRecordingKeepsAFailure(t *testing.T) {
	dir := useRecordingsDir(t)
	failRecording(t, recordOnStream1(t, "S_rec1"))
	if code, body := finaliseStream1(t, `{"recording_id":"S_rec2"}`); code != 404 {
		t.Fatalf("another id: %d %v, want 404", code, body)
	}
	if code, body := finaliseStream1(t, ``); code != 200 || body["state"] != "failed" {
		t.Fatalf("%d %v, want 200 failed", code, body)
	}
	waitDeleted(t, dir, "S_rec1")
}

// A press while the recording before it is still being closed: the new recorder must not be
// taken out of the registry together with the old one.
func TestAFinaliseNeverDropsTheNextRecording(t *testing.T) {
	dir := useRecordingsDir(t)
	for i := range 30 {
		src := recordOnStream1(t, "S_rec1")
		var both sync.WaitGroup
		both.Go(func() { finaliseStream1(t, "") })
		both.Go(func() {
			time.Sleep(time.Duration(i) * 20 * time.Microsecond)
			for {
				if code, _ := startRecording(t, "S_rec2"); code == 200 {
					return
				}
			}
		})
		both.Wait()
		rec := mediaSwitch.GetRecorder("stream-1")
		if rec == nil || rec.ID() != "S_rec2" || rec.State() != RecordingActive || !subscribed(src, "recorder-S_rec2") {
			t.Fatalf("round %d: S_rec2 was started, but the recorder is %v (%s)", i, rec, recorderState(t, "stream-1"))
		}
		mediaSwitch.RemoveSource("stream-1")
		waitDeleted(t, dir, "S_rec1")
		waitDeleted(t, dir, "S_rec2")
	}
}

// A pause that comes while one recording is closed and the next one starts is for whichever is
// there afterwards. It must not stop the captions of a recording that goes on.
func TestAPauseDuringAFinaliseActsOnOneRecording(t *testing.T) {
	t.Setenv("PATH", "") // nothing is converted
	pause := func() (int, map[string]any) {
		return call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
	}
	// expectTogether fails unless the captions are stored exactly while it is recorded.
	expectTogether := func(t *testing.T, tap *captionTap) {
		t.Helper()
		rec := mediaSwitch.GetRecorder("stream-1")
		tap.mu.Lock()
		recording, stored := tap.recording, tap.winOpen
		tap.mu.Unlock()
		if recording != rec.ID() || stored != (rec.State() == RecordingActive) {
			t.Fatalf("%s is %s, and the captions of %s are stored: %v", rec.ID(), rec.State(), recording, stored)
		}
	}
	t.Run("in between", func(t *testing.T) {
		dir := useRecordingsDir(t)
		src := recordOnStream1(t, "S_rec1")
		tap := captionsOn(t)
		first := mediaSwitch.GetRecorder("stream-1")
		unlock, _ := mediaSwitch.recordLocks.lock(t.Context(), "stream-1") // the finalise
		var body map[string]any
		paused := make(chan struct{})
		go func() { defer close(paused); _, body = pause() }()
		select {
		case <-paused:
			t.Errorf("the pause did not wait for the finalise: %v", body)
		case <-time.After(100 * time.Millisecond):
		}
		first.Finalise()
		next, err := NewWebMRecorder("S_rec2", dir+"/S_rec2.webm", src, func() {})
		if err != nil {
			t.Fatal(err)
		}
		mediaSwitch.RegisterRecorder("stream-1", next)
		mediaSwitch.attachCaptionsTo("stream-1", next)
		unlock()
		<-paused
		if body["state"] != "paused" || next.State() != RecordingPaused {
			t.Errorf("answered %v while S_rec2 is %s, want both paused", body, next.State())
		}
		expectTogether(t, tap)
		mediaSwitch.RemoveSource("stream-1")
		waitDeleted(t, dir, "S_rec1")
		waitDeleted(t, dir, "S_rec2")
	})
	t.Run("at any moment", func(t *testing.T) {
		dir := useRecordingsDir(t)
		for i := range 100 {
			recordOnStream1(t, "S_rec1")
			tap := captionsOn(t)
			var both sync.WaitGroup
			both.Go(func() {
				time.Sleep(time.Duration(i) * 10 * time.Microsecond)
				if code, body := pause(); code != http.StatusOK && code != http.StatusNotFound {
					t.Errorf("pause: %d %v", code, body)
				}
			})
			both.Go(func() {
				finaliseStream1(t, "")
				if code, body := postRecord(t, `{"recording_id":"S_rec2","captions":true}`); code != http.StatusOK {
					t.Errorf("record start: %d %v", code, body)
				}
			})
			both.Wait()
			expectTogether(t, tap)
			mediaSwitch.RemoveSource("stream-1")
			waitDeleted(t, dir, "S_rec1")
			waitDeleted(t, dir, "S_rec2")
		}
	})
}

// Closing a recording can take seconds on a slow disk. Only a press on the same source waits.
func TestASlowFinaliseHoldsUpOnlyItsOwnSource(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "S_rec1")
	mediaSwitch.AddSource("stream-2", newTestWebRTCSource("stream-2"))
	rec := mediaSwitch.GetRecorder("stream-1")
	stub := &stubBlockWriter{blockCh: make(chan struct{})}
	rec.mu.Lock()
	rec.audioTrack = stub
	rec.mu.Unlock()
	src.ingest(&seqWindow{}, "audio", makeOpusPkt(1, 0))

	var waiting sync.WaitGroup
	waiting.Go(func() { finaliseStream1(t, "") })
	waitForState(t, rec, RecordingFinished)
	same := make(chan int, 1)
	waiting.Go(func() { code, _ := startRecording(t, "S_rec2"); same <- code })

	started := time.Now()
	code, body := call(t, roleServer, "POST", "/api/sources/stream-2/record", `{"recording_id":"T_rec1"}`)
	if took := time.Since(started); code != 200 || took > time.Second {
		t.Errorf("another source: %d %v after %s, want 200 at once", code, body, took)
	}
	select {
	case code := <-same:
		t.Errorf("the same source answered %d before the finalise was done", code)
	case <-time.After(100 * time.Millisecond):
	}
	close(stub.blockCh)
	if code := <-same; code != 200 {
		t.Errorf("the same source answered %d after the finalise, want 200", code)
	}
	waiting.Wait()
	mediaSwitch.RemoveSource("stream-1")
	mediaSwitch.RemoveSource("stream-2")
	for _, id := range []string{"S_rec1", "S_rec2", "T_rec1"} {
		waitDeleted(t, dir, id)
	}
}

func TestSourceListTellsWhichRecordingRuns(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "S_rec1")
	mediaSwitch.AddSource("stream-2", newTestWebRTCSource("stream-2"))
	listed := func(id string) map[string]any {
		_, body := call(t, roleServer, "GET", "/api/sources", "")
		for _, s := range body["sources"].([]any) {
			if s := s.(map[string]any); s["id"] == id {
				return s
			}
		}
		t.Fatalf("%s is not listed", id)
		return nil
	}
	if s := listed("stream-1"); s["recording_id"] != "S_rec1" || s["recorder"] != "recording" {
		t.Errorf("while recording: %v", s)
	}
	if s := listed("stream-2"); s["recorder"] != "none" {
		t.Errorf("without a recorder: %v", s)
	} else if _, has := s["recording_id"]; has {
		t.Errorf("without a recorder there must be no recording_id: %v", s)
	}
	failRecording(t, src)
	if s := listed("stream-1"); s["recording_id"] != "S_rec1" || s["recorder"] != "failed" {
		t.Errorf("after the failure: %v", s)
	}
	waitDeleted(t, dir, "S_rec1")
}
