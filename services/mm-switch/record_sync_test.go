// SPDX-License-Identifier: Apache-2.0
//
// A recording keeps every picture it can show, and sound and picture stay together: when
// the first keyframe comes late, when pictures arrive late, across pauses and across a
// re-publish. These read the finished .webm, because pictures used to get lost in the
// writer that sorts the two tracks, after the recorder had handed them over.

package main

import (
	"encoding/binary"
	"fmt"
	"os"
	"slices"
	"sort"
	"testing"
	"time"

	"github.com/at-wat/ebml-go"
	"github.com/at-wat/ebml-go/webm"
	"github.com/pion/rtp"
)

// arrival is one packet and when it reaches the switch, in ms since the test began. The
// packet's payload carries the ms at which its picture or sound was captured.
type arrival struct {
	atMs     int
	kind     string
	pkt      *rtp.Packet
	captured int
	key      bool
}

// host is a publisher: each track has its own RTP clock with its own random start.
type host struct {
	videoRTP, audioRTP uint32
	videoSeq, audioSeq uint16
}

// video captures a picture every 40 ms in [from, to); keyAt are the captures that are keyframes.
func (h *host) video(from, to int, keyAt ...int) []arrival {
	var out []arrival
	for ms := from; ms < to; ms += 40 {
		key := false
		for _, k := range keyAt {
			key = key || k == ms
		}
		frame := []byte{0x01, 0, 0, 0, 0}
		if key {
			frame[0] = 0
		}
		binary.BigEndian.PutUint32(frame[1:], uint32(ms))
		h.videoSeq++
		out = append(out, arrival{ms, "video", &rtp.Packet{
			Header: rtp.Header{Version: 2, PayloadType: 96, SSRC: 1, Marker: true,
				SequenceNumber: h.videoSeq, Timestamp: h.videoRTP + uint32(ms)*90},
			Payload: append([]byte{0x10}, frame...),
		}, ms, key})
	}
	return out
}

// audio captures a 20 ms sound frame every 20 ms in [from, to).
func (h *host) audio(from, to int) []arrival {
	var out []arrival
	for ms := from; ms < to; ms += 20 {
		h.audioSeq++
		out = append(out, arrival{ms, "audio", &rtp.Packet{
			Header: rtp.Header{Version: 2, PayloadType: 111, SSRC: 2,
				SequenceNumber: h.audioSeq, Timestamp: h.audioRTP + uint32(ms)*48},
			Payload: binary.BigEndian.AppendUint32([]byte{0xF8}, uint32(ms)),
		}, ms, true})
	}
	return out
}

// recordingRig is a recorder writing a real file, under a clock the test moves.
type recordingRig struct {
	t     *testing.T
	src   *WebRTCSource
	rec   *WebMRecorder
	nowMs int
}

func newRecordingRig(t *testing.T, mime string) *recordingRig {
	t.Helper()
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	src := newTestWebRTCSource("sync")
	if mime != "" {
		setCodec(src, mime)
	}
	r := &recordingRig{t: t, src: src, rec: newTestRecorder(t, src, "sync")}
	begin := time.Now()
	r.rec.mu.Lock()
	r.rec.now = func() time.Time { return begin.Add(time.Duration(r.nowMs) * time.Millisecond) }
	r.rec.mu.Unlock()
	return r
}

// newLongRecordingRig is for tests that read the .webm only. Without ffmpeg nothing is converted
// behind them: that is done one after the other, and tests that wait for an MP4 would wait for all.
func newLongRecordingRig(t *testing.T, mime string) *recordingRig {
	t.Setenv("PATH", "")
	return newRecordingRig(t, mime)
}

// deliver hands the packets over in the order they arrive.
func (r *recordingRig) deliver(parts ...[]arrival) {
	var all []arrival
	for _, p := range parts {
		all = append(all, p...)
	}
	sort.SliceStable(all, func(i, j int) bool { return all[i].atMs < all[j].atMs })
	for _, a := range all {
		r.nowMs = a.atMs
		r.src.fanout(a.kind, a.pkt)
	}
}

// finish closes the recording and returns, for each track of the file, where each capture
// (ms) ended up (ms).
func (r *recordingRig) finish() (pictures, sounds map[int]int) {
	r.t.Helper()
	r.rec.Finalise()
	f, err := os.Open(r.rec.Path())
	if err != nil {
		r.t.Fatal(err)
	}
	defer f.Close()
	var file struct {
		Header  webm.EBMLHeader `ebml:"EBML"`
		Segment webm.Segment    `ebml:"Segment"`
	}
	if err := ebml.Unmarshal(f, &file); err != nil {
		r.t.Fatalf("reading the recording: %v", err)
	}
	tracks := map[uint64]map[int]int{1: {}, 2: {}}
	for _, c := range file.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			captured := int(binary.BigEndian.Uint32(b.Data[0][1:5]))
			tracks[b.TrackNumber][captured] = int(c.Timecode) + int(b.Timecode)
		}
	}
	return tracks[1], tracks[2]
}

// expectAll fails unless every capture of want is in the file.
func expectAll(t *testing.T, what string, got map[int]int, want []arrival) {
	t.Helper()
	var missing []int
	for _, a := range want {
		if _, ok := got[a.captured]; !ok {
			missing = append(missing, a.captured)
		}
	}
	if len(missing) > 0 {
		t.Errorf("%d of %d %s are not in the file, first the one of %d ms", len(missing), len(want), what, missing[0])
	}
}

// expectTogether fails unless pictures and sounds captured at the same moment in
// [from, to) are at the same place in the file, give or take 20 ms.
func expectTogether(t *testing.T, pictures, sounds map[int]int, from, to int) {
	t.Helper()
	compared := 0
	for captured, p := range pictures {
		s, ok := sounds[captured]
		if !ok || captured < from || captured >= to {
			continue
		}
		compared++
		if d := p - s; d < -20 || d > 20 {
			t.Fatalf("captured at %d ms: the picture is at %d ms in the file, the sound at %d ms", captured, p, s)
		}
	}
	if compared == 0 {
		t.Fatalf("no moment between %d and %d ms has both sound and picture", from, to)
	}
}

func TestALateFirstKeyframeLosesNoPictures(t *testing.T) {
	for _, keyAt := range []int{0, 200, 400, 1000} {
		t.Run(fmt.Sprint(keyAt), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{videoRTP: 0xFFFFF000, audioRTP: 77_000}
			video, audio := h.video(0, 4000, keyAt), h.audio(0, 4000)
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectAll(t, "pictures", pictures, video[keyAt/40:])
			expectAll(t, "sounds", sounds, audio[keyAt/20:])
			expectTogether(t, pictures, sounds, keyAt, 4000)
			if at := pictures[keyAt]; at != 0 {
				t.Errorf("the first picture is at %d ms, want the file to begin with it", at)
			}
		})
	}
}

// A lost packet that is repaired late holds the pictures back while the sound goes on.
func TestPicturesThatArriveLateAreKept(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 4000, 0), h.audio(0, 4000)
	video[25].atMs += 450
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, video)
	expectTogether(t, pictures, sounds, 0, 4000)
}

// numbered gives every picture a PictureID, as browsers and the apps do, and puts n packets of
// filler behind the pictures captured at after. A sender measures the line with it: packets
// with nothing but padding, with the next sequence numbers and the last picture's time.
func numbered(video []arrival, n int, after ...int) []arrival {
	var out []arrival
	added := uint16(0)
	for i, a := range video {
		pid := uint16(0x7FFA + i) // so that it wraps on the way
		a.pkt.Payload = append([]byte{0x90, 0x80, 0x80 | byte(pid>>8), byte(pid)}, a.pkt.Payload[1:]...)
		a.pkt.SequenceNumber += added
		out = append(out, a)
		if !slices.Contains(after, a.captured) {
			continue
		}
		for j := range n {
			h := a.pkt.Header
			h.SequenceNumber, h.Marker, h.Padding = h.SequenceNumber+uint16(j)+1, false, true
			out = append(out, arrival{atMs: a.atMs + 1, kind: "video", pkt: &rtp.Packet{Header: h, PaddingSize: 255}})
		}
		added += uint16(n)
	}
	return out
}

// Chrome and the apps send filler while they find out how much the line carries. The sample
// builder took it for the beginning of the next picture and threw that away with it; without
// that one the recorder dropped everything up to the next keyframe, for a second or more.
func TestFillerCostsNoPictures(t *testing.T) {
	for _, n := range []int{1, 2, 25} {
		t.Run(fmt.Sprint(n), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{videoSeq: 65_500, videoRTP: 9_000}
			video, audio := h.video(0, 4000, 0), h.audio(0, 4000)
			r.deliver(numbered(video, n, 0, 1000, 1040, 2000, 3960), audio)
			pictures, sounds := r.finish()
			expectAll(t, "pictures", pictures, video)
			expectTogether(t, pictures, sounds, 0, 4000)
		})
	}
}

// The same with slides, or a screen on which little happens: the next picture comes long after the
// filler.
func TestFillerCostsNoSlides(t *testing.T) {
	for _, apart := range []int{400, 520, 1_000, 3_000} {
		for _, n := range []int{1, 2, 25} {
			t.Run(fmt.Sprint(apart, " ", n), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{videoSeq: 65_500, videoRTP: 9_000}
				video, audio := every(apart, 0, 0, h.video(0, 30_000, 0)), h.audio(0, 30_000)
				var after []int
				for i := 0; i < len(video); i += 2 {
					after = append(after, video[i].captured)
				}
				r.deliver(numbered(video, n, after...), audio)
				pictures, sounds := r.finish()
				expectAll(t, "pictures", pictures, video)
				expectAll(t, "sounds", sounds, audio)
				expectTogether(t, pictures, sounds, 0, 30_000)
			})
		}
	}
}

// Filler does not hide a loss: without its reference a picture must not be written.
func TestALostPictureBetweenFillerIsStillNoticed(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 4000, 0, 2000), h.audio(0, 4000)
	sent := numbered(video, 3, 960, 1000)
	r.deliver(slices.DeleteFunc(sent, func(a arrival) bool { return a.captured == 1000 && len(a.pkt.Payload) > 0 }), audio)
	pictures, _ := r.finish()
	expectAll(t, "pictures", pictures, append(slices.Clone(video[:25]), video[50:]...))
	for ms := 1000; ms < 2000; ms += 40 {
		if _, ok := pictures[ms]; ok {
			t.Fatalf("the picture of %d ms is in the file, but it needs the lost one of 1000 ms", ms)
		}
	}
}

func TestALostSlideBetweenFillerIsStillNoticed(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := every(1_000, 0, 0, h.video(0, 30_000, 0, 20_000)), h.audio(0, 30_000)
	sent := numbered(video, 3, 9_000, 10_000, 11_000)
	r.deliver(slices.DeleteFunc(sent, func(a arrival) bool { return a.captured == 10_000 && len(a.pkt.Payload) > 0 }), audio)
	pictures, _ := r.finish()
	expectAll(t, "pictures", pictures, append(slices.Clone(video[:10]), video[20:]...))
	for ms := 10_000; ms < 20_000; ms += 1_000 {
		if _, ok := pictures[ms]; ok {
			t.Fatalf("the picture of %d ms is in the file, but it needs the lost one of 10000 ms", ms)
		}
	}
}

// After a loss comes a keyframe, and filler stands between the two: the keyframe is kept.
func TestAKeyframeBehindALossAndFillerIsKept(t *testing.T) {
	for _, apart := range []int{40, 1_000} {
		for _, n := range []int{1, 2, 3} {
			t.Run(fmt.Sprint(apart, " ", n), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				lost, key := 10*apart, 11*apart
				video, audio := every(apart, 0, 0, h.video(0, 30*apart, 0, key)), h.audio(0, 30*apart)
				sent := numbered(video, n, lost)
				r.deliver(slices.DeleteFunc(sent, func(a arrival) bool { return a.captured == lost && len(a.pkt.Payload) > 0 }), audio)
				pictures, _ := r.finish()
				expectAll(t, "pictures", pictures, append(slices.Clone(video[:10]), video[11:]...))
			})
		}
	}
}

// Without PictureIDs only the packet numbers tell whether a picture is missing. Filler is none.
func TestFillerIsNoLossWithoutPictureIDs(t *testing.T) {
	for _, apart := range []int{40, 1_000} {
		t.Run(fmt.Sprint(apart), func(t *testing.T) {
			r := newLongRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := every(apart, 0, 0, h.video(0, 30*apart, 0)), h.audio(0, 30*apart)
			sent := numbered(video, 2, 5*apart, 6*apart, 20*apart)
			for _, a := range sent {
				if len(a.pkt.Payload) > 0 {
					a.pkt.Payload = append([]byte{0x10}, a.pkt.Payload[4:]...)
				}
			}
			r.deliver(sent, audio)
			pictures, _ := r.finish()
			expectAll(t, "pictures", pictures, video)
		})
	}
}

// Filler that arrives after the next picture, or never.
func TestFillerThatComesLateOrNever(t *testing.T) {
	for _, apart := range []int{40, 1_000} {
		for _, late := range []int{apart + 10, 3*apart + 10, 1_000_000} {
			t.Run(fmt.Sprint(apart, " ", late), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				video, audio := every(apart, 0, 0, h.video(0, 60*apart, 0)), h.audio(0, 60*apart)
				sent := numbered(video, 1, 10*apart, 11*apart, 30*apart)
				for i := range sent {
					if len(sent[i].pkt.Payload) == 0 {
						sent[i].atMs += late
					}
				}
				sent = slices.DeleteFunc(sent, func(a arrival) bool { return a.atMs > 60*apart })
				r.deliver(sent, audio)
				pictures, sounds := r.finish()
				expectAll(t, "pictures", pictures, video)
				expectTogether(t, pictures, sounds, 0, 60*apart)
			})
		}
	}
}

// A recording that begins while the screen stands still may get filler first. It has the time of a
// picture from long ago, and says nothing about the place of the next one.
func TestARecordingThatBeginsWithFiller(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	old := h.video(0, 40)
	video, audio := h.video(9_000, 14_000, 9_000), h.audio(8_000, 14_000)
	filler := old[0]
	filler.atMs, filler.pkt.Payload, filler.pkt.Padding, filler.pkt.PaddingSize = 8_100, nil, true, 255
	r.deliver([]arrival{filler}, video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, video)
	expectTogether(t, pictures, sounds, 9_000, 14_000)
}

// A slide that is lost first and repaired 400 ms later, behind filler, is not lost.
func TestARepairedSlideBehindFillerIsKept(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := every(1_000, 0, 0, h.video(0, 30_000, 0)), h.audio(0, 30_000)
	sent := numbered(video, 2, 9_000, 10_000, 11_000)
	for i := range sent {
		if sent[i].captured == 10_000 && len(sent[i].pkt.Payload) > 0 {
			sent[i].atMs += 400
		}
	}
	r.deliver(sent, audio)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, video)
	expectTogether(t, pictures, sounds, 0, 30_000)
}

// The picture comes back later than the sound after each pause (it waits for a keyframe),
// which must not add up.
func TestPausesKeepSoundAndPictureTogether(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{videoRTP: 5, audioRTP: 0xFFFFFF00}
	var kept []arrival
	for i := 0; i < 4; i++ {
		start := i * 5000
		r.nowMs = start
		r.rec.Resume()
		video, audio := h.video(start, start+3000, start+600), h.audio(start, start+3000)
		r.deliver(video, audio)
		// The picture before a pause waits for the next packet, which is not recorded.
		kept = append(kept, video[15:len(video)-1]...)
		r.rec.Pause()
		// The host goes on sending.
		r.deliver(h.video(start+3000, start+5000), h.audio(start+3000, start+5000))
	}
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, kept)
	for i := 0; i < 4; i++ {
		expectTogether(t, pictures, sounds, i*5000, i*5000+3000)
	}
	// The pauses themselves are not in the file.
	if end := sounds[17980]; end < 11000 || end > 12200 {
		t.Errorf("four parts of 3 s end at %d ms", end)
	}
}

// The new connection's sound arrives a second before its picture.
func TestARepublishKeepsSoundAndPictureTogether(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	before := &host{videoRTP: 1000, audioRTP: 2000}
	r.deliver(before.video(0, 2000, 0), before.audio(0, 2000))

	fresh := newTestWebRTCSource("sync")
	setCodec(fresh, "video/VP8")
	r.rec.moveTo(fresh)
	r.src = fresh
	after := &host{videoRTP: 0xF0000000, audioRTP: 0x80000000, videoSeq: 9000, audioSeq: 500}
	video, audio := after.video(6000, 9000, 6000), after.audio(5000, 9000)
	r.deliver(video, audio)

	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, video)
	expectAll(t, "sounds", sounds, audio)
	expectTogether(t, pictures, sounds, 0, 2000)
	expectTogether(t, pictures, sounds, 6000, 9000)
	if gap := sounds[5000] - sounds[1980]; gap < 0 || gap > 60 {
		t.Errorf("the time without a host is %d ms long in the file", gap)
	}
}

func TestARecordingWithoutPicturesKeepsAllSound(t *testing.T) {
	r := newRecordingRig(t, "")
	audio := (&host{}).audio(0, 6000)
	r.deliver(audio)
	pictures, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
	if len(pictures) != 0 || sounds[0] != 0 || sounds[5980] != 5980 {
		t.Fatalf("%d pictures, sound from %d to %d ms", len(pictures), sounds[0], sounds[5980])
	}
}

// A camera that is on but sends no keyframe for a long time does not cost the sound.
func TestSoundDoesNotWaitForeverForThePicture(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 9000, 6000), h.audio(0, 9000)
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
	expectAll(t, "pictures", pictures, video[6000/40:])
	expectTogether(t, pictures, sounds, 6000, 9000)
}

// A recording that ends before its first keyframe still has its sound.
func TestAShortRecordingWithoutAKeyframeKeepsItsSound(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	audio := h.audio(0, 1000)
	r.deliver(h.video(0, 1000), audio)
	_, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
}
