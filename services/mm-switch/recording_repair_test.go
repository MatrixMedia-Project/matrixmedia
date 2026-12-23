// SPDX-License-Identifier: Apache-2.0
//
// What a restart leaves of a recording, and how mm-core gets the rest made afterwards: the
// MP4, the preview picture, the size and the duration.

package main

import (
	"bytes"
	"fmt"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/at-wat/ebml-go"
	"github.com/pion/rtp"
	"github.com/pion/rtp/codecs"
)

// needFFmpeg skips a test that makes real files where ffmpeg is not installed.
func needFFmpeg(t *testing.T) {
	t.Helper()
	for _, bin := range []string{"ffmpeg", "ffprobe"} {
		if _, err := exec.LookPath(bin); err != nil {
			t.Skip(bin + " not installed")
		}
	}
}

// recordReal records seconds of real picture and sound as recording id, with the recorder
// itself: a file made by ffmpeg has a duration in its header, a recording has none.
// It returns where the last picture or sound is in the file, in ms.
func recordReal(t *testing.T, id string, seconds string) int64 {
	t.Helper()
	needFFmpeg(t)
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	made := filepath.Join(t.TempDir(), "host.webm")
	runFFmpeg(t, "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=15:duration="+seconds,
		"-f", "lavfi", "-i", "sine=frequency=440:duration="+seconds,
		"-c:v", "libvpx", "-b:v", "200k", "-c:a", "libopus", made)
	raw, err := os.ReadFile(made)
	if err != nil {
		t.Fatal(err)
	}
	var doc webmDoc
	if err := ebml.Unmarshal(bytes.NewReader(raw), &doc); err != nil {
		t.Fatal(err)
	}

	src := recordOnStream1(t, id)
	rec := mediaSwitch.GetRecorder("stream-1")
	begin, nowMs := time.Now(), int64(0)
	rec.mu.Lock()
	rec.now = func() time.Time { return begin.Add(time.Duration(nowMs) * time.Millisecond) }
	rec.mu.Unlock()
	payloader := &codecs.VP8Payloader{EnablePictureID: true}
	var videoSeq, audioSeq uint16
	for _, c := range doc.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			nowMs = int64(c.Timecode) + int64(b.Timecode)
			if b.TrackNumber != 1 {
				audioSeq++
				src.fanout("audio", &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: 2,
					SequenceNumber: audioSeq, Timestamp: uint32(nowMs * 48)}, Payload: b.Data[0]})
				continue
			}
			parts := payloader.Payload(1200, b.Data[0])
			for i, p := range parts {
				videoSeq++
				src.fanout("video", &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: 1, Marker: i == len(parts)-1,
					SequenceNumber: videoSeq, Timestamp: uint32(nowMs * 90)}, Payload: p})
			}
		}
	}
	return nowMs
}

// restartSwitch forgets what a new process does not know, and does what it does first.
func restartSwitch(t *testing.T, dir, id string) {
	t.Helper()
	setSwitch(NewMediaSwitch())
	recordingsInUse = &recordingUse{holds: map[string]int{}, deleting: map[string]bool{}}
	forgetRecording(id)
	t.Cleanup(func() { forgetRecording(id) })
	removeUnfinishedFiles(dir)
}

func mp4Status(t *testing.T, id string) map[string]any {
	t.Helper()
	code, body := call(t, roleServer, "GET", "/api/recordings/"+id+"/mp4", "")
	if code != http.StatusOK {
		t.Fatalf("status of %s: %d %v", id, code, body)
	}
	return body
}

// expectMeasured fails unless a status answer tells the size of the .webm and its duration.
func expectMeasured(t *testing.T, body map[string]any, webm string, lastMs int64) {
	t.Helper()
	fi, err := os.Stat(webm)
	if err != nil {
		t.Fatal(err)
	}
	if body["size_bytes"] != float64(fi.Size()) {
		t.Errorf("%v: size_bytes is not the %d of the recording", body, fi.Size())
	}
	if ms, ok := body["duration_ms"].(float64); !ok || ms < float64(lastMs)-50 || ms > float64(lastMs)+100 {
		t.Errorf("%v: duration_ms is not about %d", body, lastMs)
	}
}

func expectPicture(t *testing.T, path string) {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil || !bytes.HasPrefix(raw, []byte{0xFF, 0xD8}) || !bytes.HasSuffix(raw, []byte{0xFF, 0xD9}) {
		t.Errorf("no complete picture at %s: %d bytes, %v", filepath.Base(path), len(raw), err)
	}
}

// The process ends right after the recordings are closed, so nothing else may be begun then:
// it would only be cut off. The rest is made after the restart, when mm-core asks for it.
func TestARecordingCutOffByARestartIsCompletedOnRequest(t *testing.T) {
	dir := useRecordingsDir(t)
	lastMs := recordReal(t, "Q_rec1", "4")
	webm := filepath.Join(dir, "Q_rec1.webm")
	if n := mediaSwitch.FinaliseAllRecorders(); n != 1 {
		t.Fatalf("%d recordings closed, want 1", n)
	}
	if st := transcodeState("Q_rec1"); st != "unknown" {
		t.Errorf("the shutdown began a conversion: %q", st)
	}
	time.Sleep(500 * time.Millisecond)
	if left := filesIn(t, dir); len(left) != 1 {
		t.Errorf("after the shutdown: %v, want only the .webm", left)
	}

	restartSwitch(t, dir, "Q_rec1")
	if got := strings.TrimSpace(string(probe(t, webm, "format=duration"))); got != "N/A" {
		t.Fatalf("a recording has the duration %q in its header; the test must not", got)
	}
	if body := mp4Status(t, "Q_rec1"); body["status"] != "unknown" {
		t.Fatalf("after the restart: %v, want unknown", body)
	}
	code, body := call(t, roleServer, "POST", "/api/recordings/Q_rec1/mp4", "")
	if code != http.StatusAccepted || body["status"] != "pending" {
		t.Fatalf("convert: %d %v, want 202 pending", code, body)
	}
	if code := deleteRecording(t, "Q_rec1"); code != http.StatusConflict {
		t.Errorf("delete during the conversion: %d, want 409", code)
	}
	waitFor(t, "the end of the conversion", func() bool {
		body = mp4Status(t, "Q_rec1")
		return body["status"] != "pending"
	})
	// The first answer that is not "pending" is the last one mm-core asks for.
	if body["status"] != "ready" {
		t.Fatalf("%v, want ready", body)
	}
	expectMeasured(t, body, webm, lastMs)
	expectPicture(t, filepath.Join(dir, "Q_rec1.jpg"))
	if got := strings.Join(filesIn(t, dir), " "); got != "Q_rec1.jpg Q_rec1.mp4 Q_rec1.webm" {
		t.Errorf("files: %s", got)
	}
	waitDeleted(t, dir, "Q_rec1")
}

// probe reads one entry of a media file, as the switch does.
func probe(t *testing.T, path, entry string) []byte {
	t.Helper()
	out, err := exec.Command("ffprobe", "-v", "error", "-show_entries", entry, "-of", "csv=p=0", path).Output()
	if err != nil {
		t.Fatal(err)
	}
	return out
}

// The restart came between the MP4 and mm-core's question for it.
func TestAnMP4FromBeforeTheRestartIsReportedWithSizeAndDuration(t *testing.T) {
	dir := useRecordingsDir(t)
	lastMs := recordReal(t, "Q_rec2", "4")
	webm, jpg := filepath.Join(dir, "Q_rec2.webm"), filepath.Join(dir, "Q_rec2.jpg")
	mediaSwitch.FinaliseAllRecorders()
	if err := transcodeToMP4("Q_rec2", webm); err != nil {
		t.Fatal(err)
	}
	restartSwitch(t, dir, "Q_rec2")

	body := mp4Status(t, "Q_rec2")
	if body["status"] != "ready" {
		t.Fatalf("%v, want ready", body)
	}
	expectMeasured(t, body, webm, lastMs)

	// It has no picture yet. The repair keeps the files until it is done.
	thumbnailSem <- struct{}{}
	code, body := call(t, roleServer, "POST", "/api/recordings/Q_rec2/mp4", "")
	if code != http.StatusOK || body["status"] != "ready" {
		t.Fatalf("convert: %d %v, want 200 ready", code, body)
	}
	if code := deleteRecording(t, "Q_rec2"); code != http.StatusConflict {
		t.Errorf("delete during the repair: %d, want 409", code)
	}
	<-thumbnailSem
	waitFor(t, "the picture", func() bool { _, err := os.Stat(jpg); return err == nil })
	expectPicture(t, jpg)

	// Every 15 s per recording: the answer must not start a process each time.
	t.Setenv("PATH", "")
	expectMeasured(t, mp4Status(t, "Q_rec2"), webm, lastMs)
	waitDeleted(t, dir, "Q_rec2")
	if body := mp4Status(t, "Q_rec2"); body["status"] != "unknown" || len(body) != 2 {
		t.Errorf("after the delete: %v", body)
	}
}

// While a recording is being deleted nothing more is said about it, whether this process made
// its MP4 or finds it on the disk.
func TestARecordingThatIsBeingDeletedHasNoStatus(t *testing.T) {
	t.Setenv("PATH", "") // no ffprobe
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "Q_rec8.webm", "Q_rec8.mp4", "Q_rec9.webm", "Q_rec9.mp4")
	restartSwitch(t, dir, "Q_rec8")
	restartSwitch(t, dir, "Q_rec9")
	setRecordingMeta("Q_rec8", 10, 20)
	setTranscodeState("Q_rec8", "ready")
	for _, id := range []string{"Q_rec8", "Q_rec9"} {
		unlock, ok := recordingsInUse.lockForDelete(id)
		if !ok {
			t.Fatalf("%s is in use", id)
		}
		if body := mp4Status(t, id); body["status"] != "unknown" || len(body) != 2 {
			t.Errorf("during the delete: %v, want unknown and nothing else", body)
		}
		unlock()
		if body := mp4Status(t, id); body["status"] != "ready" {
			t.Errorf("it was not deleted after all: %v, want ready", body)
		}
	}
}

// Only the MP4 is left. The picture comes from there.
func TestAnMP4WithoutItsRecordingGetsAPicture(t *testing.T) {
	needFFmpeg(t)
	dir := useRecordingsDir(t)
	runFFmpeg(t, "-f", "lavfi", "-i", "testsrc2=duration=1:size=320x240:rate=15", filepath.Join(dir, "Q_rec3.mp4"))
	restartSwitch(t, dir, "Q_rec3")
	if code, body := call(t, roleServer, "POST", "/api/recordings/Q_rec3/mp4", ""); code != http.StatusOK {
		t.Fatalf("convert: %d %v, want 200", code, body)
	}
	waitFor(t, "the repair", func() bool {
		release, ok := recordingsInUse.holdAlone("Q_rec3")
		release()
		return ok
	})
	expectPicture(t, filepath.Join(dir, "Q_rec3.jpg"))
	expectMeasured(t, mp4Status(t, "Q_rec3"), filepath.Join(dir, "Q_rec3.mp4"), 1000)
}

// A delete that comes while the size and duration are read must wait. Otherwise they would be
// remembered for a recording that is gone.
func TestARecordingThatIsBeingMeasuredCannotBeDeleted(t *testing.T) {
	dir, bin := useRecordingsDir(t), t.TempDir()
	probe := "#!/bin/sh\n: > " + bin + "/asked\nwhile [ ! -e " + bin + "/go ]; do /bin/sleep 0.02; done\necho 2.5\n"
	if err := os.WriteFile(filepath.Join(bin, "ffprobe"), []byte(probe), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin)
	writeFiles(t, dir, "Q_rec10.webm", "Q_rec10.mp4")
	restartSwitch(t, dir, "Q_rec10")
	var body map[string]any
	answered := make(chan struct{})
	go func() { defer close(answered); _, body = call(t, roleServer, "GET", "/api/recordings/Q_rec10/mp4", "") }()
	waitFor(t, "the question for the duration", func() bool { _, err := os.Stat(bin + "/asked"); return err == nil })
	if code := deleteRecording(t, "Q_rec10"); code != http.StatusConflict {
		t.Errorf("delete while it is measured: %d, want 409", code)
	}
	writeFiles(t, bin, "go")
	<-answered
	if body["status"] != "ready" || body["duration_ms"] != float64(2500) {
		t.Errorf("%v, want ready with 2500 ms", body)
	}
	waitDeleted(t, dir, "Q_rec10")
	if body := mp4Status(t, "Q_rec10"); body["status"] != "unknown" || len(body) != 2 {
		t.Errorf("after the delete: %v", body)
	}
}

// The conversion fails, but the recording itself can be played: its size and duration are
// there with the first "failed", found from its last picture or sound.
func TestAFailedConversionStillTellsSizeAndDuration(t *testing.T) {
	dir := useRecordingsDir(t)
	lastMs := recordReal(t, "Q_rec4", "2")
	mediaSwitch.FinaliseAllRecorders()
	restartSwitch(t, dir, "Q_rec4")
	if err := os.Mkdir(filepath.Join(dir, "Q_rec4.mp4.part"), 0o755); err != nil { // in the way
		t.Fatal(err)
	}
	if code, body := call(t, roleServer, "POST", "/api/recordings/Q_rec4/mp4", ""); code != http.StatusAccepted {
		t.Fatalf("convert: %d %v, want 202", code, body)
	}
	var body map[string]any
	waitFor(t, "the end of the conversion", func() bool {
		body = mp4Status(t, "Q_rec4")
		return body["status"] != "pending"
	})
	if body["status"] != "failed" {
		t.Fatalf("%v, want failed", body)
	}
	expectMeasured(t, body, filepath.Join(dir, "Q_rec4.webm"), lastMs)
	waitFor(t, "the repair", func() bool {
		release, ok := recordingsInUse.holdAlone("Q_rec4")
		release()
		return ok
	})
}

// What cannot be read is left out: a zero would be taken for the duration.
func TestAnUnreadableMP4HasNoDuration(t *testing.T) {
	needFFmpeg(t)
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "Q_rec5.webm", "Q_rec5.mp4")
	restartSwitch(t, dir, "Q_rec5")
	body := mp4Status(t, "Q_rec5")
	if _, has := body["duration_ms"]; has || body["status"] != "ready" || body["size_bytes"] != float64(1) {
		t.Fatalf("%v, want ready with size_bytes=1 and no duration_ms", body)
	}
}

// A picture that is not finished must never have the name of one that is.
func TestAHalfWrittenPictureIsNotLeftBehind(t *testing.T) {
	dir := useRecordingsDir(t)
	bin := t.TempDir()
	script := "#!/bin/sh\nfor last; do :; done\nprintf half > \"$last\"\nexit 1\n"
	for _, name := range []string{"ffmpeg", "ffprobe"} {
		if err := os.WriteFile(filepath.Join(bin, name), []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	src := recordOnStream1(t, "Q_rec6")
	src.ingest(&seqWindow{}, "audio", makeOpusPkt(1, 0))
	t.Setenv("PATH", bin)
	call(t, roleServer, "POST", "/api/sources/stream-1/record/finalise", "")
	waitFor(t, "the end of the conversion", func() bool { return transcodeState("Q_rec6") == "failed" })
	if left := filesIn(t, dir); len(left) != 1 {
		t.Fatalf("files %v, want only the .webm", left)
	}
	waitDeleted(t, dir, "Q_rec6")
}

// One recording on a disk that hangs must not cost the others their end: the process is
// killed a few seconds after it was told to stop.
func TestAtShutdownRecordingsDoNotWaitForEachOther(t *testing.T) {
	dir := useRecordingsDir(t)
	src := recordOnStream1(t, "Q_rec7")
	stuck := mediaSwitch.GetRecorder("stream-1")
	stub := &stubBlockWriter{blockCh: make(chan struct{})}
	stuck.mu.Lock()
	stuck.audioTrack = stub
	stuck.mu.Unlock()
	src.ingest(&seqWindow{}, "audio", makeOpusPkt(1, 0))
	var others []*WebMRecorder
	for i := range 6 {
		id := fmt.Sprintf("stream-%d", i+2)
		mediaSwitch.AddSource(id, newTestWebRTCSource(id))
		if code, body := call(t, roleServer, "POST", "/api/sources/"+id+"/record", `{"recording_id":"`+id+`"}`); code != 200 {
			t.Fatalf("%s: %d %v", id, code, body)
		}
		others = append(others, mediaSwitch.GetRecorder(id))
	}
	done := make(chan int)
	go func() { done <- mediaSwitch.FinaliseAllRecorders() }()
	for _, rec := range others {
		select {
		case <-rec.done:
		case <-time.After(3 * time.Second):
			t.Errorf("%s was not closed while another recording hangs", rec.ID())
		}
	}
	close(stub.blockCh)
	if n := <-done; n != 7 {
		t.Errorf("%d recordings closed, want 7", n)
	}
	waitDeleted(t, dir, "Q_rec7")
}
