// SPDX-License-Identifier: Apache-2.0
//
// The order in which blocks reach the file: when both tracks arrive at the same moment, and
// when the writer that sorts them has many waiting.

package main

import (
	"bytes"
	"encoding/binary"
	"os"
	"sync"
	"testing"
	"time"

	"github.com/at-wat/ebml-go"
	"github.com/pion/rtp"
)

// orderWriter is a track that notes when its blocks belong in the file, in the order they are
// written. With gate set, a Write tells entered and then waits for gate.
type orderWriter struct {
	mu            sync.Mutex
	times         []int64
	entered, gate chan struct{}
}

func (w *orderWriter) Write(_ bool, ms int64, b []byte) (int, error) {
	if w.gate != nil {
		w.entered <- struct{}{}
		<-w.gate
	}
	w.mu.Lock()
	defer w.mu.Unlock()
	w.times = append(w.times, ms)
	return len(b), nil
}

func (w *orderWriter) Close() error { return nil }

func (w *orderWriter) written() []int64 {
	w.mu.Lock()
	defer w.mu.Unlock()
	return append([]int64(nil), w.times...)
}

// Inline, each track is written on the goroutine that receives it. The picture that begins
// the file brings the sound that waited for it, and sound that arrives meanwhile comes after.
func TestInlineSoundIsWrittenInOrderWhileAPictureIsWritten(t *testing.T) {
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	src := newTestWebRTCSource("order")
	setCodec(src, "video/VP8")
	rec := newTestRecorder(t, src, "order")
	video := &orderWriter{entered: make(chan struct{}, 8), gate: make(chan struct{})}
	audio := &orderWriter{}
	rec.mu.Lock()
	rec.videoTrack, rec.audioTrack = video, audio
	rec.mu.Unlock()

	src.fanout("audio", makeOpusPkt(1, 0))
	src.fanout("audio", makeOpusPkt(2, 20*48))
	var tracks sync.WaitGroup
	tracks.Go(func() {
		src.fanout("video", makeVP8Pkt(true, 1, 0))
		src.fanout("video", makeVP8Pkt(false, 2, 40*90)) // completes the picture before
	})
	<-video.entered
	tracks.Go(func() { src.fanout("audio", makeOpusPkt(3, 40*48)) })
	time.Sleep(100 * time.Millisecond) // the sound is there while the picture is written
	close(video.gate)
	tracks.Wait()

	got := audio.written()
	for i := 1; i < len(got); i++ {
		if got[i] <= got[i-1] {
			t.Fatalf("sound written at %v ms, want ascending", got)
		}
	}
	if len(got) < 2 {
		t.Fatalf("sound written at %v ms", got)
	}
	rec.Finalise()
}

// Pauses, a re-publish, subscribers that come and go, and the end of the source, all while
// both tracks arrive: nothing may wait for ever, and no block is out of order.
func TestInlineRecordingWithBothTracksAtOnce(t *testing.T) {
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	t.Setenv("PATH", "") // no ffmpeg: these are no pictures it could convert
	dir := useRecordingsDir(t)
	old := recordOnStream1(t, "I_rec1")
	fresh := newTestWebRTCSource("stream-1")
	stop := make(chan struct{})
	stopHosts := sync.OnceFunc(func() { close(stop) })
	defer stopHosts() // also after a failure: they would slow down the tests after this one
	var tracks sync.WaitGroup
	for _, src := range []*WebRTCSource{old, fresh} {
		setCodec(src, "video/VP8")
		for kind, packet := range map[string]func(i int) *rtp.Packet{
			"video": func(i int) *rtp.Packet { return makeVP8Pkt(i%20 == 0, uint16(i), uint32(i*90)) },
			"audio": func(i int) *rtp.Packet { return makeOpusPkt(uint16(i), uint32(i*48)) },
		} {
			tracks.Go(func() {
				for i := 0; ; i++ {
					select {
					case <-stop:
						return
					default:
						src.fanout(kind, packet(i))
					}
				}
			})
		}
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		rounds := func() {
			// On a busy machine the four hosts leave little time for this, and fewer do.
			i := 0
			for begin := time.Now(); i < 150 && time.Since(begin) < 10*time.Second; i++ {
				mediaSwitch.GetSource("stream-1").(*WebRTCSource).Subscribe("viewer", func(string, *rtp.Packet) {})()
				call(t, roleServer, "DELETE", "/api/sources/stream-1/record", "")
				startRecording(t, "I_rec1")
			}
			if i < 10 {
				t.Errorf("only %d pauses and presses in 10 s", i)
			}
		}
		rounds()
		mediaSwitch.ReplaceProgramme("stream-1", fresh)
		rounds()
		mediaSwitch.RemoveSource("stream-1")
		<-mediaSwitch.GetRecorder("stream-1").done
	}()
	select {
	case <-done:
	case <-time.After(60 * time.Second):
		t.Fatal("the recording and its source wait for each other")
	}
	stopHosts()
	tracks.Wait()
	last := map[uint64]int64{}
	tracksOf, times := blocksOf(t, dir+"/I_rec1.webm")
	for i, track := range tracksOf {
		if times[i] < last[track] {
			t.Fatalf("block %d (track %d) is for %d ms and comes after one for %d ms", i, track, times[i], last[track])
		}
		last[track] = times[i]
	}
	if len(last) != 2 {
		t.Errorf("%d blocks of %d tracks", len(times), len(last))
	}
	waitDeleted(t, dir, "I_rec1")
}

// blocksOf reads the blocks of a .webm in the order they are in the file.
func blocksOf(t *testing.T, path string) (tracks []uint64, times []int64) {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var doc webmDoc
	if err := ebml.Unmarshal(bytes.NewReader(raw), &doc); err != nil {
		t.Fatal(err)
	}
	for _, c := range doc.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			tracks = append(tracks, b.TrackNumber)
			times = append(times, int64(c.Timecode)+int64(b.Timecode))
		}
	}
	return tracks, times
}

// denseAudio is sound in frames of 2.5 ms, the shortest Opus has: 400 a second.
func denseAudio(from, to int) []arrival {
	var out []arrival
	for i := from * 2 / 5; i < to*2/5; i++ {
		ms := i * 5 / 2
		out = append(out, arrival{ms, "audio", &rtp.Packet{
			Header:  rtp.Header{Version: 2, SSRC: 2, SequenceNumber: uint16(i), Timestamp: uint32(i * 120)},
			Payload: binary.BigEndian.AppendUint32([]byte{0xE0}, uint32(i)),
		}, i, true})
	}
	return out
}

// The writer waits up to a second for the other track. The number of blocks it keeps
// meanwhile is limited, but never so that a normal stream gets out of order.
func TestTheSorterHoldsEverythingANormalStreamNeeds(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	audio := denseAudio(0, 5000)
	video := (&host{}).video(0, 5000, 0)
	for i := range video {
		if video[i].atMs >= 2000 && video[i].atMs < 2900 {
			video[i].atMs = 2900 // nothing for 0.9 s, then all of it at once
		}
	}
	r.deliver(video, audio)
	r.finish()
	tracks, times := blocksOf(t, r.rec.Path())
	if want := len(video) + len(audio); len(times) != want {
		t.Errorf("%d blocks in the file, want %d", len(times), want)
	}
	for i := 1; i < len(times); i++ {
		if times[i] < times[i-1] {
			t.Fatalf("block %d (track %d) is for %d ms and comes after one for %d ms", i, tracks[i], times[i], times[i-1])
		}
	}
}

// The number of blocks of one track that wait for the other is limited: with more, the oldest
// is written, and none is lost.
func TestTheSorterWritesWhenItIsFull(t *testing.T) {
	r := newRecordingRig(t, "")
	const packets = 5000
	for i := range packets {
		r.nowMs = i * 20
		r.src.fanout("audio", makeOpusPkt(uint16(i), uint32(i))) // one tick, a 48th of a ms
	}
	const block = 10 // bytes in the file, at least
	fi, err := os.Stat(r.rec.Path())
	if err != nil {
		t.Fatal(err)
	}
	if least := int64(packets-recorderSorterBlocks-10) * block; fi.Size() < least {
		t.Errorf("%d bytes written during the recording, want at least %d", fi.Size(), least)
	}
	r.rec.Finalise()
	if _, times := blocksOf(t, r.rec.Path()); len(times) != packets {
		t.Errorf("%d blocks in the file, want %d", len(times), packets)
	}
}
