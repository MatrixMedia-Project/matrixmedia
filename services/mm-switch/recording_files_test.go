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

// useRecordingsDir points everything that writes recordings at a temp dir.
func useRecordingsDir(t *testing.T) string {
	t.Helper()
	dir, oldRec, oldLive := t.TempDir(), recordingsDir, liveFinalsDir
	recordingsDir, liveFinalsDir = dir, dir
	t.Cleanup(func() { recordingsDir, liveFinalsDir = oldRec, oldLive })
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
