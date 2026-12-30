// SPDX-License-Identifier: Apache-2.0

package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const recSecret = "recordings-secret"

// useRecordingsDir points everything that writes recordings at a temp dir, with nothing in
// use there.
func useRecordingsDir(t *testing.T) string {
	t.Helper()
	dir, oldRec, oldLive, oldUse := t.TempDir(), recordingsDir, liveFinalsDir, recordingsInUse
	recordingsDir, liveFinalsDir = dir, dir
	recordingsInUse = &recordingUse{holds: map[string]int{}, deleting: map[string]bool{}}
	t.Cleanup(func() { recordingsDir, liveFinalsDir, recordingsInUse = oldRec, oldLive, oldUse })
	return dir
}

func writeFiles(t *testing.T, dir string, names ...string) {
	t.Helper()
	for _, n := range names {
		if err := os.WriteFile(filepath.Join(dir, n), []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func filesIn(t *testing.T, dir string) []string {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	var names []string
	for _, e := range entries {
		names = append(names, e.Name())
	}
	return names
}

// call sends a request with the role's token through the production handler.
func call(t *testing.T, role, method, path, body string) (int, map[string]any) {
	t.Helper()
	req := httptest.NewRequest(method, path, strings.NewReader(body))
	if role != "" {
		req.Header.Set("Authorization", "Bearer "+generateToken(recSecret, role, "s", 60))
	}
	rec := httptest.NewRecorder()
	newHandler(recSecret, nodeFlavorOrigin).ServeHTTP(rec, req)
	var out map[string]any
	_ = json.Unmarshal(rec.Body.Bytes(), &out)
	return rec.Code, out
}

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	for end := time.Now().Add(20 * time.Second); time.Now().Before(end); time.Sleep(5 * time.Millisecond) {
		if cond() {
			return
		}
	}
	t.Fatalf("timed out waiting: %s", what)
}

func TestDeleteRecordingRemovesExactlyItsFiles(t *testing.T) {
	dir := useRecordingsDir(t)
	mine := []string{"X_seg1.webm", "X_seg1.mp4", "X_seg1.mp4.part", "X_seg1.jpg", "X_seg1.live.json",
		"X_seg1.en.vtt", "X_seg1.de.vtt", "X_seg1.en.vtt.tmp-7", "X_seg1_screen.mp4"}
	others := []string{"X_seg10.webm", "X_seg10.mp4", "X_seg2.webm", "X_seg1_other.webm", "aX_seg1.webm"}
	writeFiles(t, dir, append(append([]string{}, mine...), others...)...)
	setTranscodeState("X_seg1", "ready")
	setRecordingMeta("X_seg1", 1, 2)

	code, body := call(t, roleServer, "DELETE", "/api/recordings/X_seg1", "")
	if code != http.StatusOK || body["deleted"] != float64(len(mine)) || body["id"] != "X_seg1" {
		t.Fatalf("got %d %v, want 200 with deleted=%d", code, body, len(mine))
	}
	if left := filesIn(t, dir); len(left) != len(others) {
		t.Fatalf("left %v, want only the other recordings' files %v", left, others)
	}
	if st := transcodeState("X_seg1"); st != "unknown" {
		t.Errorf("status after the delete is %q, want unknown", st)
	}
	if _, ok := recordingMetaFor("X_seg1"); ok {
		t.Error("size and duration are still remembered after the delete")
	}
	// Again: nothing left is a success.
	if code, body = call(t, roleServer, "DELETE", "/api/recordings/X_seg1", ""); code != 200 || body["deleted"] != float64(0) {
		t.Fatalf("repeat: got %d %v, want 200 with deleted=0", code, body)
	}
}

func TestDeleteRecordingNeedsTheServerRole(t *testing.T) {
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "X_rec1.webm")
	for _, role := range []string{"", roleViewer, rolePublisher} {
		if code, _ := call(t, role, "DELETE", "/api/recordings/X_rec1", ""); code != http.StatusUnauthorized {
			t.Errorf("role %q answered %d, want 401", role, code)
		}
	}
	if left := filesIn(t, dir); len(left) != 1 {
		t.Fatalf("a refused delete removed files; left %v", left)
	}
}

func TestRecordingIDsAreChecked(t *testing.T) {
	parent := useRecordingsDir(t)
	recordingsDir = filepath.Join(parent, "sub")
	if err := os.Mkdir(recordingsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	writeFiles(t, parent, "secret.webm")
	for _, id := range []string{"..%2Fsecret", "%2E%2E", "a.b", "-a", "_a", "a%20b", "a*", strings.Repeat("a", 129)} {
		if code, _ := call(t, roleServer, "DELETE", "/api/recordings/"+id, ""); code != http.StatusBadRequest {
			t.Errorf("DELETE %q answered %d, want 400", id, code)
		}
		if code, _ := call(t, roleServer, "GET", "/api/recordings/"+id+"/mp4", ""); code != http.StatusBadRequest {
			t.Errorf("GET %q/mp4 answered %d, want 400", id, code)
		}
	}
	if len(filesIn(t, parent)) != 2 {
		t.Fatal("a bad id reached a file outside the folder")
	}
	if !validRecordingID("0192f0c1-aaaa-7bbb-8ccc-ddddeeeeffff_rec1") {
		t.Error("mm-core's ids must be valid")
	}
}

func TestRecordStartRefusesAnIDThatIsNotAFileName(t *testing.T) {
	parent := useRecordingsDir(t)
	recordingsDir = filepath.Join(parent, "sub")
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	code, _ := call(t, roleServer, "POST", "/api/sources/stream-1/record", `{"recording_id":"../outside"}`)
	if code != http.StatusBadRequest || len(filesIn(t, parent)) != 0 {
		t.Fatalf("answered %d with files %v, want 400 and no file", code, filesIn(t, parent))
	}
}

func TestDeleteRecordingFailuresAreNotSuccess(t *testing.T) {
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "X_rec1.webm")
	if err := os.Mkdir(filepath.Join(dir, "X_rec1.dir"), 0o755); err != nil {
		t.Fatal(err)
	}
	if code, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); code != 500 {
		t.Errorf("something that cannot be deleted answered %d, want 500", code)
	}
	recordingsDir = filepath.Join(dir, "not-mounted")
	if code, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); code != 500 {
		t.Errorf("a missing folder answered %d, want 500", code)
	}
}

// From record start until the last derived file is written, a delete is refused; after
// that it removes everything and nothing comes back.
func TestDeleteRecordingWaitsForTheWriters(t *testing.T) {
	dir := useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	del := func() int { c, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); return c }

	// Holding the converter's only slot keeps the conversion queued.
	transcodeSem <- struct{}{}
	slotHeld := true
	defer func() {
		if slotHeld {
			<-transcodeSem
		}
	}()

	if code, body := call(t, roleServer, "POST", "/api/sources/stream-1/record", `{"recording_id":"X_rec1"}`); code != 200 {
		t.Fatalf("record start answered %d %v", code, body)
	}
	if code := del(); code != http.StatusConflict {
		t.Fatalf("delete while recording answered %d, want 409", code)
	}
	if code, _ := call(t, roleServer, "DELETE", "/api/sources/stream-1/record", ""); code != 200 {
		t.Fatal("pause failed")
	}
	if code := del(); code != http.StatusConflict {
		t.Fatalf("delete while paused answered %d, want 409", code)
	}
	if code, _ := call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", ""); code != 200 {
		t.Fatal("finalise failed")
	}
	if code := del(); code != http.StatusConflict {
		t.Fatalf("delete while the MP4 conversion waits answered %d, want 409", code)
	}
	if len(filesIn(t, dir)) == 0 {
		t.Fatal("a refused delete removed files")
	}
	<-transcodeSem
	slotHeld = false
	waitFor(t, "the delete to be accepted", func() bool { return del() == 200 })
	if left := filesIn(t, dir); len(left) != 0 {
		t.Fatalf("left after the delete: %v", left)
	}
}

func TestRecordStartIsRefusedWhileTheFilesAreDeleted(t *testing.T) {
	useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	unlock, ok := recordingsInUse.lockForDelete("X_rec1")
	if !ok {
		t.Fatal("lock")
	}
	defer unlock()
	code, _ := call(t, roleServer, "POST", "/api/sources/stream-1/record", `{"recording_id":"X_rec1"}`)
	if code != http.StatusConflict {
		t.Fatalf("record start during a delete answered %d, want 409", code)
	}
}

func TestAFailedRecordStartLeavesNothingHeld(t *testing.T) {
	dir := useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	// A folder where the file should be: creating it fails.
	if err := os.Mkdir(filepath.Join(dir, "X_rec1.webm"), 0o755); err != nil {
		t.Fatal(err)
	}
	if code, _ := call(t, roleServer, "POST", "/api/sources/stream-1/record", `{"recording_id":"X_rec1"}`); code < 400 {
		t.Fatalf("record start answered %d", code)
	}
	if err := os.Remove(filepath.Join(dir, "X_rec1.webm")); err != nil {
		t.Fatal(err)
	}
	if code, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); code != 200 {
		t.Fatalf("delete after a failed start answered %d, want 200", code)
	}
}

// record-start on stream-1 for id, as mm-core sends it.
func startRecording(t *testing.T, id string) (int, map[string]any) {
	t.Helper()
	return call(t, roleServer, "POST", "/api/sources/stream-1/record", `{"recording_id":"`+id+`"}`)
}

// After a restart the switch has forgotten its recorders, and mm-core asks for the same id
// again. The earlier recording must survive, and so must one of which only the MP4 is left:
// the new recording's conversion would replace it.
func TestRecordStartNeverOverwritesARecording(t *testing.T) {
	for _, existing := range []string{"X_404.webm", "X_404.mp4"} {
		t.Run(existing, func(t *testing.T) {
			dir := useRecordingsDir(t)
			setSwitch(NewMediaSwitch())
			mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
			if err := os.WriteFile(filepath.Join(dir, existing), []byte("earlier recording"), 0o644); err != nil {
				t.Fatal(err)
			}
			code, body := startRecording(t, "X_404")
			if code != http.StatusConflict || body["error"] != "recording_exists" || len(body) != 1 {
				t.Fatalf("answered %d %v, want 409 recording_exists and nothing else", code, body)
			}
			if raw, _ := os.ReadFile(filepath.Join(dir, existing)); string(raw) != "earlier recording" {
				t.Fatalf("the earlier recording now holds %q", raw)
			}
			if left := filesIn(t, dir); len(left) != 1 {
				t.Fatalf("the refused start left files: %v", left)
			}
			if mediaSwitch.GetRecorder("stream-1") != nil {
				t.Fatal("a refused start registered a recorder")
			}
			// The next part can be recorded at once.
			if code, _ := startRecording(t, "X_rec2"); code != 200 {
				t.Fatalf("the next part answered %d, want 200", code)
			}
		})
	}
}

// mm-core falls back to another recorder when the error text contains "404", and ids and
// paths may contain it.
func TestRecordStartErrorsNameNoIDOrPath(t *testing.T) {
	dir := useRecordingsDir(t)
	recordingsDir = filepath.Join(dir, "X_404.webm") // a file, so the folder cannot be created
	writeFiles(t, dir, "X_404.webm")
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	req := httptest.NewRequest("POST", "/api/sources/stream-1/record", strings.NewReader(`{"recording_id":"X_404"}`))
	req.Header.Set("Authorization", "Bearer "+generateToken(recSecret, roleServer, "s", 60))
	rec := httptest.NewRecorder()
	newHandler(recSecret, nodeFlavorOrigin).ServeHTTP(rec, req)
	if rec.Code != 500 || strings.Contains(rec.Body.String(), "404") {
		t.Fatalf("answered %d %q, want 500 without the id", rec.Code, rec.Body)
	}
}

func TestSourceListTellsTheRecorderState(t *testing.T) {
	useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	mediaSwitch.AddSource("stream-1", newTestWebRTCSource("stream-1"))
	state := func() any {
		_, body := call(t, roleServer, "GET", "/api/sources", "")
		return body["sources"].([]any)[0].(map[string]any)["recorder"]
	}
	if got := state(); got != "none" {
		t.Errorf("without a recorder: %v, want none", got)
	}
	if code, _ := startRecording(t, "X_rec1"); code != 200 {
		t.Fatal("record start failed")
	}
	if got := state(); got != "recording" {
		t.Errorf("while recording: %v, want recording", got)
	}
	call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
	if got := state(); got != "paused" {
		t.Errorf("while paused: %v, want paused", got)
	}
}

// The captions of a second recording on the same tap belong in the second file.
func TestCaptionsFollowTheRecordingID(t *testing.T) {
	useRecordingsDir(t)
	tap := testTap(t, nil)
	tap.attachRecording("X_rec1")
	tap.appendFinal(captionFinal{T0: 0, T1: 1, Text: "first"})
	tap.mu.Lock()
	tap.clockSec = 5
	tap.mu.Unlock()
	tap.attachRecording("X_rec2")
	tap.appendFinal(captionFinal{T0: 6, T1: 7, Text: "second"})
	tap.mu.Lock()
	tap.clockSec = 9
	tap.mu.Unlock()
	tap.pauseRecording()

	for id, want := range map[string]struct {
		text       string
		start, end float64
	}{"X_rec1": {"first", 0, 5}, "X_rec2": {"second", 5, 9}} {
		finals, windows := readLiveCaptions(id)
		if len(finals) != 1 || finals[0].Text != want.text {
			t.Errorf("%s holds %+v, want only %q", id, finals, want.text)
		}
		if len(windows) != 1 || windows[0].Start != want.start || windows[0].End != want.end {
			t.Errorf("%s has windows %+v, want one from %v to %v", id, windows, want.start, want.end)
		}
	}
}

func setCodec(src *WebRTCSource, mime string) { src.videoMime.Store(&mime) }

func TestRecordStartRefusesAnythingButVP8AndH264(t *testing.T) {
	for mime, want := range map[string]int{
		"video/VP9": 422, "video/AV1": 422,
		"video/VP8": 200, "video/H264": 200,
		"": 200, // no video yet, or audio only
	} {
		dir := useRecordingsDir(t)
		setSwitch(NewMediaSwitch())
		src := newTestWebRTCSource("stream-1")
		if mime != "" {
			setCodec(src, mime)
		}
		mediaSwitch.AddSource("stream-1", src)
		code, body := startRecording(t, "X_rec1")
		if code != want {
			t.Errorf("%q answered %d %v, want %d", mime, code, body, want)
		}
		if want == 422 {
			if body["error"] != "unsupported_codec" {
				t.Errorf("%q: body %v, want unsupported_codec", mime, body)
			}
			if left := filesIn(t, dir); len(left) != 0 {
				t.Errorf("%q: a refused start left %v", mime, left)
			}
			if code, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); code != 200 {
				t.Errorf("%q: a refused start still holds the id (delete answered %d)", mime, code)
			}
		}
	}
}

// The codec is unknown until the first video track arrives, and a re-publish may bring
// another one. The recorder then fails instead of writing VP9 into a VP8 track. Packets
// go through the real fan-out, which holds the source's lock: a recorder that asks for the
// codec under it, or unsubscribes from it, would hang here.
func TestRecorderFailsWhenTheVideoCannotBeRecorded(t *testing.T) {
	for _, mode := range []string{recorderModeAsync, recorderModeInline} {
		t.Run(mode, func(t *testing.T) {
			t.Setenv(recorderIsolationEnv, mode)
			var win seqWindow

			late := newTestWebRTCSource("late")
			rec := newTestRecorder(t, late, "late-"+mode)
			late.ingest(&win, "audio", makeOpusPkt(1, 0))
			if st := rec.State(); st != RecordingActive {
				t.Fatalf("state %q before any video, want recording", st)
			}
			setCodec(late, "video/VP9")
			late.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
			waitForState(t, rec, RecordingFailed)

			first, second := newTestWebRTCSource("first"), newTestWebRTCSource("second")
			setCodec(first, "video/VP8")
			setCodec(second, "video/VP9")
			moved := newTestRecorder(t, first, "moved-"+mode)
			first.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
			if st := moved.State(); st != RecordingActive {
				t.Fatalf("state %q with VP8, want recording", st)
			}
			moved.moveTo(second)
			second.ingest(&seqWindow{}, "video", makeVP8Pkt(true, 1, 0))
			waitForState(t, moved, RecordingFailed)
		})
	}
}

// Live captions can go on after a recording has ended. What is said then belongs to no
// recording: it must not get into the files of the finished one, nor into deleted files.
func TestNoSpeechIsStoredAfterTheRecordingEnded(t *testing.T) {
	useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	src := newTestWebRTCSource("stream-1")
	mediaSwitch.AddSource("stream-1", src)
	if code, body := startRecording(t, "C_rec1"); code != http.StatusOK {
		t.Fatalf("record start: %d %v", code, body)
	}
	tap := testTap(t, nil)
	tap.attachRecording("C_rec1")
	mediaSwitch.mu.Lock()
	mediaSwitch.captionTaps["stream-1"] = tap
	mediaSwitch.mu.Unlock()
	tap.appendFinal(captionFinal{T0: 0, T1: 1, Text: "during"})

	if code, body := call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", ""); code != http.StatusOK {
		t.Fatalf("finalise: %d %v", code, body)
	}
	tap.appendFinal(captionFinal{T0: 9, T1: 10, Text: "afterwards"})
	raw, err := os.ReadFile(liveFinalsPath("C_rec1"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), "during") || strings.Contains(string(raw), "afterwards") {
		t.Fatalf("stored speech: %s", raw)
	}
	tap.mu.Lock()
	defer tap.mu.Unlock()
	if tap.finalsFile != nil {
		t.Error("the tap still has the file of the finished recording open")
	}
}
