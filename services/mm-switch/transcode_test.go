// SPDX-License-Identifier: Apache-2.0
//
// Flow tests for the MP4 rendition pipeline (transcode.go): synthesize
// a real VP8/Opus WebM (the same codecs WebMRecorder writes), run it
// through transcodeToMP4, and assert codec/faststart properties via
// ffprobe / byte inspection. Tests that need ffmpeg/ffprobe skip
// gracefully when the binaries are absent (they're guaranteed only in
// the container image, Dockerfile:17).

package main

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// makeTestWebM synthesizes a 2-second VP8/Opus WebM via ffmpeg.
func makeTestWebM(t *testing.T, dir string) string {
	t.Helper()
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg not installed")
	}
	out := filepath.Join(dir, "rec_test.webm")
	cmd := exec.Command("ffmpeg", "-loglevel", "error", "-y",
		"-f", "lavfi", "-i", "testsrc2=duration=2:size=320x240:rate=15",
		"-f", "lavfi", "-i", "sine=frequency=440:duration=2",
		"-c:v", "libvpx", "-b:v", "200k",
		"-c:a", "libopus", "-b:a", "64k",
		out)
	if o, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("synthesize webm: %v: %s", err, o)
	}
	return out
}

// TestTranscodeToMP4_H264AACFaststart covers the record→finalise→
// transcode flow at the post-processing seam: a real VP8/Opus WebM in,
// an H.264/AAC faststart MP4 out, atomically published.
func TestTranscodeToMP4_H264AACFaststart(t *testing.T) {
	dir := t.TempDir()
	webmPath := makeTestWebM(t, dir)

	if err := transcodeToMP4("rec_test", webmPath); err != nil {
		t.Fatalf("transcodeToMP4: %v", err)
	}

	mp4Path := filepath.Join(dir, "rec_test.mp4")
	fi, err := os.Stat(mp4Path)
	if err != nil || fi.Size() == 0 {
		t.Fatalf("mp4 missing or empty: %v", err)
	}
	if _, err := os.Stat(mp4Path + ".part"); !os.IsNotExist(err) {
		t.Fatalf(".part temp file left behind: %v", err)
	}
	if st := transcodeStateIn(dir, "rec_test"); st != "ready" {
		t.Fatalf("state = %q, want ready", st)
	}

	// Codec probe — skip the assertion (not the publish checks above)
	// if ffprobe is unavailable.
	if _, err := exec.LookPath("ffprobe"); err != nil {
		t.Skip("ffprobe not installed — skipping codec/faststart assertions")
	}
	out, err := exec.Command("ffprobe", "-v", "error",
		"-show_entries", "stream=codec_name", "-of", "csv=p=0", mp4Path).Output()
	if err != nil {
		t.Fatalf("ffprobe: %v", err)
	}
	codecs := string(out)
	if !strings.Contains(codecs, "h264") || !strings.Contains(codecs, "aac") {
		t.Fatalf("codecs = %q, want h264 + aac", codecs)
	}

	// faststart: moov atom must precede mdat for progressive playback.
	data, err := os.ReadFile(mp4Path)
	if err != nil {
		t.Fatalf("read mp4: %v", err)
	}
	moov, mdat := bytes.Index(data, []byte("moov")), bytes.Index(data, []byte("mdat"))
	if moov < 0 || mdat < 0 || moov >= mdat {
		t.Fatalf("not faststart: moov@%d mdat@%d", moov, mdat)
	}
}

// TestTranscodeToMP4_BadInputMarksFailed covers the failure contract:
// the transcode fails, no .mp4 (or .part) is published, and the state
// reads failed — the WebM stays the only (and served) artifact.
func TestTranscodeToMP4_BadInputMarksFailed(t *testing.T) {
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg not installed")
	}
	dir := t.TempDir()
	badPath := filepath.Join(dir, "rec_bad.webm")
	if err := os.WriteFile(badPath, nil, 0o644); err != nil {
		t.Fatal(err)
	}

	if err := transcodeToMP4("rec_bad", badPath); err == nil {
		t.Fatal("expected error for empty webm input")
	}
	if st := transcodeStateIn(dir, "rec_bad"); st != "failed" {
		t.Fatalf("state = %q, want failed", st)
	}
	for _, leftover := range []string{"rec_bad.mp4", "rec_bad.mp4.part"} {
		if _, err := os.Stat(filepath.Join(dir, leftover)); !os.IsNotExist(err) {
			t.Fatalf("%s should not exist after failure", leftover)
		}
	}
}

// TestTranscodeStateDiskFallback covers restart-survival: ids absent
// from the in-memory map resolve from disk artifacts.
func TestTranscodeStateDiskFallback(t *testing.T) {
	dir := t.TempDir()

	// Published rendition on disk → ready.
	if err := os.WriteFile(filepath.Join(dir, "rec_disk.mp4"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if st := transcodeStateIn(dir, "rec_disk"); st != "ready" {
		t.Fatalf("state = %q, want ready", st)
	}

	// In-flight .part only → pending.
	if err := os.WriteFile(filepath.Join(dir, "rec_part.mp4.part"), nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if st := transcodeStateIn(dir, "rec_part"); st != "pending" {
		t.Fatalf("state = %q, want pending", st)
	}

	// Nothing on disk, nothing in memory → unknown.
	if st := transcodeStateIn(dir, "rec_nothing"); st != "unknown" {
		t.Fatalf("state = %q, want unknown", st)
	}
}

// TestMP4StatusHandler covers the status endpoint wiring (no auth
// secret, mirroring auth_test.go's pass-through cases).
func TestMP4StatusHandler(t *testing.T) {
	mux := http.NewServeMux()
	mux.Handle("GET /api/recordings/{id}/mp4", wrapAuth("", []string{"server"}, handleMP4Status))

	req := httptest.NewRequest(http.MethodGet, "/api/recordings/nope/mp4", nil)
	rr := httptest.NewRecorder()
	mux.ServeHTTP(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rr.Code)
	}
	var body map[string]string
	if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if body["id"] != "nope" || body["status"] != "unknown" {
		t.Fatalf("body = %v, want id=nope status=unknown", body)
	}

	// Path-traversal-ish ids are rejected.
	req = httptest.NewRequest(http.MethodGet, "/api/recordings/evil.webm/mp4", nil)
	rr = httptest.NewRecorder()
	mux.ServeHTTP(rr, req)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("status = %d, want 400 for id with dot", rr.Code)
	}
}

// A restart in the middle of a conversion leaves a partial file. It is removed at the start
// (the recording read "pending" for ever because of it), and mm-core can then ask for the
// conversion again.
func TestAConversionCutOffByARestartCanBeAskedForAgain(t *testing.T) {
	dir := useRecordingsDir(t)
	makeTestWebM(t, dir) // rec_test.webm
	t.Cleanup(func() { forgetRecording("rec_test") })
	forgetRecording("rec_test")
	writeFiles(t, dir, "rec_test.mp4.part", "rec_test.jpg.part", "rec_done.webm", "rec_done.mp4", "notes.part", "a.b.mp4.part")
	if st := transcodeState("rec_test"); st != "pending" {
		t.Fatalf("before the start: state = %q", st)
	}

	removeUnfinishedFiles(dir)
	want := "a.b.mp4.part notes.part rec_done.mp4 rec_done.webm rec_test.webm"
	if got := strings.Join(filesIn(t, dir), " "); got != want {
		t.Fatalf("files after the start: %s; want %s", got, want)
	}
	if st := transcodeState("rec_test"); st != "unknown" {
		t.Fatalf("after the start: state = %q, want unknown", st)
	}

	code, body := call(t, roleServer, "POST", "/api/recordings/rec_test/mp4", "")
	if code != http.StatusAccepted || body["id"] != "rec_test" || body["status"] != "pending" {
		t.Fatalf("convert = %d %v, want 202 pending", code, body)
	}
	if code, _ := call(t, roleServer, "DELETE", "/api/recordings/rec_test", ""); code != http.StatusConflict {
		t.Errorf("delete during the conversion = %d, want 409", code)
	}
	waitFor(t, "the mp4", func() bool { return transcodeState("rec_test") == "ready" })
	if fi, err := os.Stat(filepath.Join(dir, "rec_test.mp4")); err != nil || fi.Size() == 0 {
		t.Fatalf("no mp4: %v", err)
	}
	free := func() bool {
		release, ok := recordingsInUse.holdAlone("rec_test")
		release()
		return ok
	}
	waitFor(t, "the recording to be free again", free)
	if code, body := call(t, roleServer, "POST", "/api/recordings/rec_test/mp4", ""); code != http.StatusOK || body["status"] != "ready" {
		t.Errorf("convert again = %d %v, want 200 ready", code, body)
	}
	// It looks for what is missing in the background: not in the next test.
	waitFor(t, "the end of the repair", free)
}

func TestConvertRouteAnswers(t *testing.T) {
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "live.webm", "queued.webm")
	release, _ := recordingsInUse.hold("live")
	defer release()
	releaseQueued, _ := recordingsInUse.hold("queued")
	defer releaseQueued()
	setTranscodeState("queued", "pending")
	defer forgetRecording("queued")
	// Left over: nobody works on these.
	writeFiles(t, dir, "live.mp4.part", "deleted.webm", "deleted.mp4.part")
	unlock, _ := recordingsInUse.lockForDelete("deleted")
	defer unlock()

	for _, tc := range []struct {
		name, role, id string
		code           int
		key, value     string
	}{
		{"no such recording", roleServer, "missing", 404, "error", "no_recording"},
		{"still being recorded", roleServer, "live", 409, "error", "recording_in_use"},
		{"already in the queue", roleServer, "queued", 202, "status", "pending"},
		{"being deleted", roleServer, "deleted", 409, "error", "recording_in_use"},
		{"not an id", roleServer, "a.b", 400, "error", "bad recording id"},
		{"a viewer asks", roleViewer, "live", 401, "", ""},
	} {
		code, body := call(t, tc.role, "POST", "/api/recordings/"+tc.id+"/mp4", "")
		if code != tc.code || (tc.key != "" && body[tc.key] != tc.value) {
			t.Errorf("%s: %d %v, want %d %s=%s", tc.name, code, body, tc.code, tc.key, tc.value)
		}
	}
	if st := transcodeState("missing"); st != "unknown" {
		t.Errorf("a refused request left the state %q", st)
	}
}
