// SPDX-License-Identifier: Apache-2.0

package main

// Tests for the live-captions decoder side: memory, start, restart and clean-up. The
// decoder is a fake except in the last one, which needs ffmpeg.

import (
	"context"
	"errors"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4/pkg/media/oggreader"
)

// windowLog is a transcriber that notes the start time of every window.
type windowLog struct {
	mu      sync.Mutex
	t0s     []float64
	peak    int // loudest sample byte seen
	onAudio func(t0 float64)
}

func (w *windowLog) Transcribe(_ context.Context, wav []byte, t0 float64) (captionChunk, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.t0s = append(w.t0s, t0)
	for i := 44; i+1 < len(wav); i += 2 {
		if v := int(int16(uint16(wav[i]) | uint16(wav[i+1])<<8)); v > w.peak {
			w.peak = v
		}
	}
	if w.onAudio != nil {
		w.onAudio(t0)
	}
	return captionChunk{T0: t0}, nil
}

func (w *windowLog) starts() []float64 {
	w.mu.Lock()
	defer w.mu.Unlock()
	return append([]float64(nil), w.t0s...)
}

func decoderTap(tr captionTranscriber) *captionTap {
	tap := newCaptionTap(NewMediaSwitch(), "stream-abcdef01", "", tr, captionConfig{WindowSecs: 6, ShiftSecs: 3})
	tap.retryAfter = 50 * time.Millisecond
	return tap
}

// silence is n seconds of decoder output.
func silence(secs int) io.Reader {
	return io.LimitReader(zeros{}, int64(secs)*captionPCMBytesPerSec)
}

type zeros struct{}

func (zeros) Read(p []byte) (int, error) { clear(p); return len(p), nil }

func heapInUse() uint64 {
	runtime.GC()
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	return m.HeapAlloc
}

// An hour of audio is 115 MB of PCM. Only what the next window needs may stay in memory.
func TestCaptionAudioIsReleased(t *testing.T) {
	log := &windowLog{}
	var before, atEnd uint64
	log.onAudio = func(t0 float64) {
		if t0 == 3594 {
			atEnd = heapInUse()
		}
	}
	tap := decoderTap(log)
	before = heapInUse()
	end := tap.pcmLoop(silence(3600), 0)

	starts := log.starts()
	if len(starts) != 1199 || starts[1] != 3 || starts[len(starts)-1] != 3594 {
		t.Fatalf("%d windows, second at %v, last at %v; want 1199, 3 and 3594",
			len(starts), starts[1], starts[len(starts)-1])
	}
	if end != 3600 {
		t.Errorf("the clock ends at %v, want 3600", end)
	}
	if grown := int64(atEnd) - int64(before); grown > 2<<20 {
		t.Errorf("after an hour %d KB more are in use, want far below 2 MB", grown>>10)
	}
}

// fakeDecoder delivers pcm and then ends; with pcm nil it runs until its context ends.
func fakeDecoder(ctx context.Context, pcm io.Reader, stopped *atomic.Int32) *captionDecoder {
	if pcm == nil {
		pr, pw := io.Pipe()
		context.AfterFunc(ctx, func() { pw.Close() })
		pcm = pr
	}
	return &captionDecoder{pcm: pcm, send: func([]byte) {}, stop: func() { stopped.Add(1) }}
}

// The fan-out waits for every subscriber, so a decoder that takes long to start must not
// hold up the packets of the viewers.
func TestCaptionDecoderStartDoesNotHoldUpTheFanOut(t *testing.T) {
	tap := decoderTap(&windowLog{})
	started, release := make(chan struct{}), make(chan struct{})
	var stopped atomic.Int32
	tap.startDecoder = func(ctx context.Context, _ uint8) (*captionDecoder, error) {
		close(started)
		<-release
		return fakeDecoder(ctx, nil, &stopped), nil
	}
	src := newTestWebRTCSource("stream-abcdef01")
	src.Subscribe("captions", tap.onPacket)
	var viewer atomic.Int32
	src.Subscribe("viewer", func(string, *rtp.Packet) { viewer.Add(1) })

	done := make(chan struct{})
	go func() {
		defer close(done)
		for i := 0; i < 2*captionPacketQueue; i++ { // more than the queue holds
			src.fanout("audio", makeOpusPkt(uint16(i), uint32(i*960)))
		}
	}()
	<-started
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		t.Fatal("the fan-out waits for the decoder to start")
	}
	if n := viewer.Load(); n != 2*captionPacketQueue {
		t.Fatalf("the viewer got %d packets, want %d", n, 2*captionPacketQueue)
	}
	close(release)
	tap.stop()
	waitFor(t, "the decoder to be stopped", func() bool { return stopped.Load() == 1 })
}

// feed sends audio packets to the tap until the returned func is called.
func feed(tap *captionTap) (stop func()) {
	done := make(chan struct{})
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		for i := 0; ; i++ {
			select {
			case <-done:
				return
			case <-time.After(time.Millisecond):
				tap.onPacket("audio", makeOpusPkt(uint16(i), uint32(i*960)))
			}
		}
	}()
	return func() { close(done); wg.Wait() }
}

func TestCaptionDecoderWaitsAfterAFailedStart(t *testing.T) {
	tap := decoderTap(&windowLog{})
	var mu sync.Mutex
	var tries []time.Time
	tap.startDecoder = func(context.Context, uint8) (*captionDecoder, error) {
		mu.Lock()
		defer mu.Unlock()
		tries = append(tries, time.Now())
		return nil, errors.New("no ffmpeg")
	}
	stop := feed(tap)
	count := func() int { mu.Lock(); defer mu.Unlock(); return len(tries) }
	waitFor(t, "three tries", func() bool { return count() >= 3 })
	stop()
	tap.stop()
	mu.Lock()
	defer mu.Unlock()
	for i := 1; i < len(tries); i++ {
		if gap := tries[i].Sub(tries[i-1]); gap < tap.retryAfter {
			t.Errorf("try %d came %s after the one before, want at least %s", i, gap, tap.retryAfter)
		}
	}
	if got := newCaptionTap(NewMediaSwitch(), "s", "", nil, captionConfig{}).retryAfter; got != 5*time.Second {
		t.Errorf("production waits %s, want 5s", got)
	}
}

// Recording windows and caption times share the tap clock. After a crash of the decoder it
// must go on, or the captions of the rest land at the start of the recording.
func TestCaptionClockGoesOnAfterADecoderRestart(t *testing.T) {
	log := &windowLog{}
	tap := decoderTap(log)
	var starts, stopped atomic.Int32
	tap.startDecoder = func(ctx context.Context, _ uint8) (*captionDecoder, error) {
		if starts.Add(1) > 2 {
			return fakeDecoder(ctx, nil, &stopped), nil
		}
		return fakeDecoder(ctx, silence(10), &stopped), nil
	}
	stop := feed(tap)
	waitFor(t, "a third decoder", func() bool { return starts.Load() == 3 })
	stop()
	tap.stop()
	waitFor(t, "every decoder to be stopped", func() bool { return stopped.Load() == 3 })

	got := log.starts() // 0 and 3 from the first decoder, then two from the second
	if len(got) != 4 {
		t.Fatalf("windows at %v, want four", got)
	}
	// 10 s of audio, then the pause before the next try.
	if got[2] < 10+tap.retryAfter.Seconds() || got[2] > 15 || math.Abs(got[3]-got[2]-3) > 0.001 {
		t.Fatalf("the second decoder's windows start at %v and %v, want just after 10 and 3 s later", got[2], got[3])
	}
}

func TestCaptionsStoppedWhileTheDecoderStarts(t *testing.T) {
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg not installed")
	}
	tmp := t.TempDir()
	t.Setenv("TMPDIR", tmp)
	tap := decoderTap(&windowLog{})
	returned := make(chan error, 1)
	tap.startDecoder = func(ctx context.Context, pt uint8) (*captionDecoder, error) {
		dec, err := startFFmpegDecoder(ctx, pt)
		returned <- err
		return dec, err
	}
	tap.onPacket("audio", makeOpusPkt(1, 0))
	waitFor(t, "ffmpeg to be started", func() bool { return len(filesIn(t, tmp)) == 1 })
	tap.stop()
	select {
	case err := <-returned:
		// Usually cancelled within the start; a fast start is cleaned up by decodeLoop.
		t.Logf("start returned %v", err)
	case <-time.After(10 * time.Second):
		t.Fatal("the start did not notice the stop")
	}
	waitFor(t, "the temp file to be removed", func() bool { return len(filesIn(t, tmp)) == 0 })
}

// The speech server may take minutes for a window, or never answer. Captions that were turned
// off do not wait for it: the decoder, its temp file and the goroutines go at once. What was
// understood until then is stored first, for the captions of the recording.
func TestStoppingTheCaptionsEndsTheRequestToTheSpeechServer(t *testing.T) {
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg not installed")
	}
	useRecordingsDir(t)
	tmp := t.TempDir()
	t.Setenv("TMPDIR", tmp)
	asked, left, answer := make(chan struct{}, 1), make(chan struct{}, 1), make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.Copy(io.Discard, r.Body)
		asked <- struct{}{}
		select {
		case <-r.Context().Done():
			left <- struct{}{}
		case <-answer:
		}
	}))
	defer srv.Close()
	defer close(answer)

	cfg := captionConfig{EngineURL: srv.URL, WindowSecs: 0.5, ShiftSecs: 0.25}
	ms := NewMediaSwitch()
	tap := newCaptionTap(ms, "stream-abcdef01", "", newEngineTranscriber(newCaptionEngine(cfg), srv.URL), cfg)
	ms.captionTaps[tap.sourceID] = tap
	ended := make(chan struct{})
	tap.startDecoder = func(ctx context.Context, pt uint8) (*captionDecoder, error) {
		dec, err := startFFmpegDecoder(ctx, pt)
		if err == nil {
			stop := dec.stop
			dec.stop = func() { stop(); close(ended) }
		}
		return dec, err
	}
	tap.attachRecording("C_rec2")
	stop := feed(tap)
	defer stop()
	<-asked
	tap.mu.Lock()
	tap.pending, tap.pendingT0, tap.pendingT1, tap.clockSec = "the last words", 1, 2, 2
	tap.mu.Unlock()

	ms.StopCaptionTap(tap.sourceID)
	for _, gone := range []chan struct{}{ended, left} {
		select {
		case <-gone:
		case <-time.After(5 * time.Second):
			t.Fatal("still waiting for the speech server 5 s after the stop")
		}
	}
	if files := filesIn(t, tmp); len(files) != 0 {
		t.Errorf("temp files left: %v", files)
	}
	finals, windows := readLiveCaptions("C_rec2")
	if len(finals) != 1 || finals[0].Text != "the last words" || len(windows) != 1 || windows[0].End != 2 {
		t.Errorf("stored: %+v in %+v, want the last words in one window to 2 s", finals, windows)
	}
}

// The real thing: Opus packets in, windows with sound out, nothing left behind.
func TestCaptionDecoderWithFFmpeg(t *testing.T) {
	if _, err := exec.LookPath("ffmpeg"); err != nil {
		t.Skip("ffmpeg not installed")
	}
	ogg := filepath.Join(t.TempDir(), "tone.ogg")
	if out, err := exec.Command("ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=12",
		"-c:a", "libopus", "-ac", "2", "-page_duration", "20000", ogg).CombinedOutput(); err != nil {
		t.Fatalf("make the tone: %v %s", err, out)
	}
	f, err := os.Open(ogg)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	pages, _, err := oggreader.NewWith(f)
	if err != nil {
		t.Fatal(err)
	}
	tmp := t.TempDir()
	t.Setenv("TMPDIR", tmp)
	log := &windowLog{}
	tap := decoderTap(log)
	sent := 0
	for {
		page, _, err := pages.ParseNextPage()
		if err != nil {
			break
		}
		if sent == 0 && len(page) > 4 && string(page[:4]) == "Opus" {
			continue // OpusTags
		}
		pkt := makeOpusPkt(uint16(sent), uint32(sent*960))
		pkt.Payload = page
		tap.onPacket("audio", pkt)
		sent++
		if sent < 40 {
			time.Sleep(20 * time.Millisecond) // real time while ffmpeg starts
		} else {
			time.Sleep(4 * time.Millisecond)
		}
	}
	waitFor(t, "a caption window", func() bool { return len(log.starts()) > 0 })
	log.mu.Lock()
	peak := log.peak
	log.mu.Unlock()
	if peak < 500 {
		t.Errorf("the decoded audio peaks at %d, want a clear tone", peak)
	}
	tap.stop()
	waitFor(t, "the temp file to be removed", func() bool { return len(filesIn(t, tmp)) == 0 })
	waitFor(t, "the ffmpeg process to be reaped", func() bool {
		out, _ := exec.Command("pgrep", "-P", strconv.Itoa(os.Getpid()), "ffmpeg").Output()
		return len(out) == 0
	})
}
