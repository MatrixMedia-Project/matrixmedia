// SPDX-License-Identifier: Apache-2.0
//
// What a failing disk does: it ends the recording that is written to it, and nothing else.
// Not the live stream that is being recorded, not the other recordings, not the process.
// These write through the real muxer, because the errors come out of it.

package main

import (
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/prometheus/client_golang/prometheus/testutil"
)

var errDiskFull = errors.New("no space left on device")

// testDisk is a disk that takes room more bytes; without a limit when room is negative. Of a
// write that is too long it takes what fits, as a real one does.
type testDisk struct {
	mu       sync.Mutex
	room     int
	full     chan struct{} // closed when a write did not fit
	closeErr error
}

// leave sets what the disk still takes. full is closed as soon as a write does not fit.
func (d *testDisk) leave(room int) (full <-chan struct{}) {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.room, d.full = room, make(chan struct{})
	return d.full
}

type fileOnTestDisk struct {
	*os.File
	disk *testDisk
}

func (f fileOnTestDisk) Write(b []byte) (int, error) {
	f.disk.mu.Lock()
	defer f.disk.mu.Unlock()
	if f.disk.room < 0 {
		return f.File.Write(b)
	}
	if len(b) > f.disk.room {
		n, _ := f.File.Write(b[:f.disk.room])
		f.disk.room = 0
		select {
		case <-f.disk.full:
		default:
			close(f.disk.full)
		}
		return n, errDiskFull
	}
	f.disk.room -= len(b)
	return f.File.Write(b)
}

func (f fileOnTestDisk) Close() error {
	f.disk.mu.Lock()
	defer f.disk.mu.Unlock()
	return errors.Join(f.File.Close(), f.disk.closeErr)
}

// onTestDisk puts the file of recording id on a disk of its own. The others stay where they are.
func onTestDisk(t *testing.T, id string) *testDisk {
	t.Helper()
	disk, before := &testDisk{}, recordingOutput
	disk.leave(-1)
	recordingOutput = func(f *os.File) io.WriteCloser {
		if filepath.Base(f.Name()) == id+".webm" {
			return fileOnTestDisk{f, disk}
		}
		return before(f)
	}
	t.Cleanup(func() { recordingOutput = before })
	return disk
}

// broadcast is one source that is watched and recorded, under a clock of its own.
type broadcast struct {
	source, recording string
	src               *WebRTCSource
	rec               *WebMRecorder
	host              host
	nowMs             atomic.Int64
	sent              int
	watched           atomic.Int64
}

// goLive adds a source with a viewer and starts recording it.
func goLive(t *testing.T, source, recording string) *broadcast {
	t.Helper()
	b := &broadcast{source: source, recording: recording, src: newTestWebRTCSource(source)}
	setCodec(b.src, "video/VP8")
	b.src.Subscribe("viewer", func(string, *rtp.Packet) { b.watched.Add(1) })
	mediaSwitch.AddSource(source, b.src)
	if code, body := b.press(t, recording); code != http.StatusOK {
		t.Fatalf("record start of %s: %d %v", source, code, body)
	}
	return b
}

func (b *broadcast) press(t *testing.T, recording string) (int, map[string]any) {
	t.Helper()
	code, body := call(t, roleServer, "POST", "/api/sources/"+b.source+"/record", `{"recording_id":"`+recording+`"}`)
	if code == http.StatusOK {
		b.rec = mediaSwitch.GetRecorder(b.source)
		begin := time.Now()
		b.rec.mu.Lock()
		b.rec.now = func() time.Time { return begin.Add(time.Duration(b.nowMs.Load()) * time.Millisecond) }
		b.rec.mu.Unlock()
	}
	return code, body
}

func (b *broadcast) finalise(t *testing.T) string {
	t.Helper()
	code, body := call(t, roleServer, "POST", "/api/sources/"+b.source+"/record/finalise", "")
	return fmt.Sprintf("%d %v", code, body["state"])
}

// send delivers picture and sound of [from, to) ms, which begins with a keyframe.
func (b *broadcast) send(from, to int) {
	pictures, sounds := b.host.video(from, to, from), b.host.audio(from, to)
	for len(sounds) > 0 {
		next := &sounds
		if len(pictures) > 0 && pictures[0].atMs <= sounds[0].atMs {
			next = &pictures
		}
		b.nowMs.Store(int64((*next)[0].atMs))
		b.src.fanout((*next)[0].kind, (*next)[0].pkt)
		*next = (*next)[1:]
		b.sent++
	}
}

// inTime fails the test when what takes longer than the switch may keep anybody waiting.
func inTime(t *testing.T, what string, f func()) {
	t.Helper()
	done := make(chan struct{})
	go func() { defer close(done); f() }()
	select {
	case <-done:
	case <-time.After(15 * time.Second):
		t.Fatalf("%s hangs", what)
	}
}

// bothModes runs f in either recorder mode. There is no ffmpeg: what is made of a recording
// afterwards does not matter here, and fails at once.
func bothModes(t *testing.T, f func(t *testing.T)) {
	for _, mode := range []string{recorderModeAsync, recorderModeInline} {
		t.Run(mode, func(t *testing.T) {
			t.Setenv(recorderIsolationEnv, mode)
			t.Setenv("PATH", "")
			f(t)
		})
	}
}

// endOfBlocks is where the last block of a recording of [0, to) ms ends. Only an empty cluster
// follows it.
func endOfBlocks(t *testing.T, to int) int {
	t.Helper()
	b := goLive(t, "stream-size", "D_size")
	b.send(0, to)
	b.finalise(t)
	raw, err := os.ReadFile(b.rec.Path())
	if err != nil {
		t.Fatal(err)
	}
	waitDeleted(t, recordingsDir, "D_size")
	return strings.LastIndex(string(raw), "\x1F\x43\xB6\x75")
}

func TestADiskErrorEndsOnlyItsRecording(t *testing.T) {
	const (
		half, end = 1000, 2000 // ms
		blocks    = end/40 + end/20
	)
	for _, tc := range []struct {
		name string
		at   int // when the disk is made to fail
		fail func(t *testing.T, d *testDisk)
		live bool // the error shows while the stream goes on; otherwise at the latest when the file is closed
	}{
		{"at the first block", 0, func(_ *testing.T, d *testDisk) { d.leave(0) }, true},
		{"in the middle of a block", half, func(_ *testing.T, d *testDisk) { d.leave(50) }, true},
		{"at the last blocks", end, func(_ *testing.T, d *testDisk) { d.leave(3) }, false},
		{"after the last block", 0, func(t *testing.T, d *testDisk) { d.leave(endOfBlocks(t, end) - endOfBlocks(t, 0)) }, false},
		{"when it is closed", 0, func(_ *testing.T, d *testDisk) { d.closeErr = errDiskFull }, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			bothModes(t, func(t *testing.T) {
				dir := useRecordingsDir(t)
				setSwitch(NewMediaSwitch())
				disk := onTestDisk(t, "D_rec1")
				bad, second, third := goLive(t, "stream-1", "D_rec1"), goLive(t, "stream-2", "D_rec2"), goLive(t, "stream-3", "D_rec3")
				streams, others := []*broadcast{bad, second, third}, []*broadcast{second, third}
				errorsBefore, panicsBefore := testutil.ToFloat64(recorderWriteErrorsTotal), testutil.ToFloat64(recorderPanicsTotal)

				for now := 0; ; now += half {
					if now == tc.at {
						tc.fail(t, disk)
					}
					if now == end {
						break
					}
					inTime(t, "live delivery", func() {
						var all sync.WaitGroup
						for _, b := range streams {
							all.Go(func() { b.send(now, now+half) })
						}
						all.Wait()
					})
				}
				for _, b := range streams {
					if got := int(b.watched.Load()); got != b.sent {
						t.Errorf("the viewer of %s got %d of %d packets", b.source, got, b.sent)
					}
				}
				if tc.live {
					waitForState(t, bad.rec, RecordingFailed)
				}

				inTime(t, "finalise", func() {
					if got := bad.finalise(t); got != "200 failed" {
						t.Errorf("finalise of the recording on the failed disk: %s, want 200 failed", got)
					}
					for _, b := range others {
						if got := b.finalise(t); got != "200 finished" {
							t.Errorf("finalise of %s: %s, want 200 finished", b.recording, got)
						}
					}
				})
				if d := testutil.ToFloat64(recorderWriteErrorsTotal) - errorsBefore; d != 1 {
					t.Errorf("%v write errors counted, want 1 for the recording that ended", d)
				}
				if d := testutil.ToFloat64(recorderPanicsTotal) - panicsBefore; d != 0 {
					t.Errorf("%v panics counted", d)
				}
				for _, b := range others {
					if tracks, _ := blocksOf(t, b.rec.Path()); len(tracks) != blocks {
						t.Errorf("%s has %d blocks, want all %d", b.recording, len(tracks), blocks)
					}
				}

				// What was written until then is kept, and nothing holds or uses it any more.
				if !hasContent(bad.rec.Path()) {
					t.Error("the part that was recorded is gone")
				}
				if tc.name == "after the last block" {
					if tracks, _ := blocksOf(t, bad.rec.Path()); len(tracks) != blocks {
						t.Errorf("the disk failed too early: %d blocks, want all %d", len(tracks), blocks)
					}
				}
				if st := transcodeState("D_rec1"); st != "unknown" {
					t.Errorf("the failed recording is converted: %q", st)
				}
				if code := deleteRecording(t, "D_rec1"); code != http.StatusOK {
					t.Errorf("delete of the failed recording: %d, want 200", code)
				}
				for _, b := range others {
					waitDeleted(t, dir, b.recording)
				}
			})
		})
	}
}

// The recording does not begin when not even its header can be written. Nothing is left of the
// attempt, so the same id can be used once there is room again.
func TestARecordingDoesNotStartOnAFullDisk(t *testing.T) {
	bothModes(t, func(t *testing.T) {
		dir := useRecordingsDir(t)
		setSwitch(NewMediaSwitch())
		disk := onTestDisk(t, "D_rec1")
		disk.leave(20)
		src := newTestWebRTCSource("stream-1")
		mediaSwitch.AddSource("stream-1", src)
		before := testutil.ToFloat64(recorderWriteErrorsTotal)

		code, body := startRecording(t, "D_rec1")
		if st, left := recorderState(t, "stream-1"), filesIn(t, dir); code != 500 || st != "none" || len(left) != 0 {
			t.Errorf("record start: %d %v, recorder %s, files %v; want 500 and nothing", code, body, st, left)
		}
		if d := testutil.ToFloat64(recorderWriteErrorsTotal) - before; d != 1 {
			t.Errorf("%v write errors counted, want 1", d)
		}
		disk.leave(-1)
		if code, body := startRecording(t, "D_rec1"); code != http.StatusOK {
			t.Errorf("record start with room again: %d %v", code, body)
		}
		finaliseStream1(t, "")
		waitDeleted(t, dir, "D_rec1")
	})
}

func TestAPressAfterADiskError(t *testing.T) {
	bothModes(t, func(t *testing.T) {
		dir := useRecordingsDir(t)
		setSwitch(NewMediaSwitch())
		disk := onTestDisk(t, "D_rec1")
		b := goLive(t, "stream-1", "D_rec1")
		fail := func() {
			disk.leave(0)
			inTime(t, "live delivery", func() { b.send(0, 1000) })
			waitForState(t, b.rec, RecordingFailed)
			disk.leave(-1)
		}

		fail()
		if code, body := b.press(t, "D_rec1"); code != http.StatusConflict || body["error"] != "recording_failed" || body["recording_id"] != "D_rec1" {
			t.Errorf("a press for the recording that failed: %d %v, want 409 recording_failed", code, body)
		}
		if st := recorderState(t, "stream-1"); st != "none" {
			t.Errorf("after that the recorder is %s, want none", st)
		}
		waitDeleted(t, dir, "D_rec1") // so that its id is free for the second round

		if code, body := b.press(t, "D_rec1"); code != http.StatusOK {
			t.Fatalf("record start: %d %v", code, body)
		}
		fail()
		if code, body := b.press(t, "D_rec2"); code != http.StatusOK || body["recording_id"] != "D_rec2" {
			t.Fatalf("a press for the next recording: %d %v, want 200", code, body)
		}
		b.send(2000, 3000)
		if got := b.finalise(t); got != "200 finished" {
			t.Errorf("finalise of the next recording: %s, want 200 finished", got)
		}
		if tracks, _ := blocksOf(t, b.rec.Path()); len(tracks) != 1000/40+1000/20 {
			t.Errorf("the next recording has %d blocks, want all %d", len(tracks), 1000/40+1000/20)
		}
	})
}

// The source is gone and its recording is being closed. How it ended is known only when that is
// done: the last blocks can still fail.
func TestAPressWhileTheRecordingIsBeingClosed(t *testing.T) {
	for want, closeErr := range map[string]error{"recording_exists": nil, "recording_failed": errDiskFull} {
		t.Run(want, func(t *testing.T) {
			bothModes(t, func(t *testing.T) {
				dir := useRecordingsDir(t)
				setSwitch(NewMediaSwitch())
				disk := onTestDisk(t, "D_rec1")
				disk.closeErr = closeErr
				b := goLive(t, "stream-1", "D_rec1")
				b.send(0, 1000)

				disk.mu.Lock() // nothing is written, and the file cannot be closed
				mediaSwitch.RemoveSource("stream-1")
				waitForState(t, b.rec, RecordingFinished)
				var code int
				var body map[string]any
				answered := make(chan struct{})
				go func() { defer close(answered); code, body = startRecording(t, "D_rec1") }()
				select {
				case <-answered:
					t.Errorf("answered %v before the file was closed", body)
				case <-time.After(100 * time.Millisecond):
				}
				disk.mu.Unlock()
				<-answered
				if code != http.StatusConflict || body["error"] != want {
					t.Errorf("%d %v, want 409 %s", code, body, want)
				}
				waitDeleted(t, dir, "D_rec1")
			})
		})
	}
}

// The disk can fail at any moment: while the recording starts, while it moves to a re-published
// source and while it is finalised. It never keeps the stream waiting, and the recorder never
// writes to a track that is closed already, which would be a panic.
func TestADiskErrorAtAnyMoment(t *testing.T) {
	bothModes(t, func(t *testing.T) {
		dir := useRecordingsDir(t)
		disk := onTestDisk(t, "D_rec1")
		panicsBefore := testutil.ToFloat64(recorderPanicsTotal)
		for i := range 30 {
			setSwitch(NewMediaSwitch())
			full := disk.leave(400 + 74*i) // a little more than the header
			src := newTestWebRTCSource("stream-1")
			mediaSwitch.AddSource("stream-1", src)
			stop := make(chan struct{})
			var host sync.WaitGroup
			for _, kind := range []string{"audio", "video"} {
				host.Go(func() {
					for seq := uint16(1); ; seq++ {
						select {
						case <-stop:
							return
						default:
						}
						cur := mediaSwitch.GetSource("stream-1").(*WebRTCSource)
						if kind == "audio" {
							cur.fanout(kind, makeOpusPkt(seq, uint32(seq)*960))
						} else {
							cur.fanout(kind, makeVP8Pkt(seq%10 == 1, seq, uint32(seq)*3000))
						}
					}
				})
			}
			inTime(t, "a broadcast on a full disk", func() {
				code, _ := startRecording(t, "D_rec1")
				if code == http.StatusOK && i%2 == 0 {
					host.Go(func() { mediaSwitch.ReplaceProgramme("stream-1", newTestWebRTCSource("stream-1")) })
				}
				if i%3 == 0 {
					<-full // it is finalised while it fails
				}
				_, body := finaliseStream1(t, "")
				close(stop)
				host.Wait()
				switch end := fmt.Sprint(code, " ", body["state"]); {
				case end == "200 failed":
				case end == "200 finished" && i%3 != 0: // before the disk was full
				case end == "409 <nil>": // it failed before the answer: nothing is left to finalise
				default:
					t.Errorf("round %d: start and end are %s", i, end)
				}
			})
			waitDeleted(t, dir, "D_rec1")
		}
		if d := testutil.ToFloat64(recorderPanicsTotal) - panicsBefore; d != 0 {
			t.Errorf("%v panics counted", d)
		}
	})
}

// The part that was recorded until the disk failed ends in the middle of a block. It can be
// played all the same, and converted when mm-core asks for that.
func TestThePartBeforeADiskErrorCanBeConverted(t *testing.T) {
	dir := useRecordingsDir(t)
	onTestDisk(t, "D_rec1").leave(60_000)
	lastMs := recordReal(t, "D_rec1", "4")
	waitForState(t, mediaSwitch.GetRecorder("stream-1"), RecordingFailed)
	finaliseStream1(t, "")
	t.Cleanup(func() { forgetRecording("D_rec1") })

	if code, body := call(t, roleServer, "POST", "/api/recordings/D_rec1/mp4", ""); code != http.StatusAccepted {
		t.Fatalf("asking for the conversion: %d %v", code, body)
	}
	waitFor(t, "the conversion", func() bool { return mp4Status(t, "D_rec1")["status"] != "pending" })
	body := mp4Status(t, "D_rec1")
	if ms, _ := body["duration_ms"].(float64); body["status"] != "ready" || ms < 500 || ms >= float64(lastMs) {
		t.Errorf("%v: want an MP4 shorter than the %d ms that were sent", body, lastMs)
	}
	waitDeleted(t, dir, "D_rec1")
}
