// SPDX-License-Identifier: Apache-2.0
//
// Slides, and screens on which nothing moves: our Android app sends a picture only when something
// changes, so one can stay for minutes, and nothing but filler comes behind it.

package main

import (
	"bytes"
	"fmt"
	"os"
	"slices"
	"testing"

	"github.com/at-wat/ebml-go"
	"github.com/pion/rtp"
)

// split sends every picture in n packets, and fill one packet of filler behind each of those
// captured at `after`.
func split(video []arrival, n int, after ...int) (out []arrival) {
	seq := uint16(65_000)
	for _, a := range video {
		for i := range n {
			p := a
			p.pkt = a.pkt.Clone()
			p.pkt.SequenceNumber, p.pkt.Marker = seq, i == n-1
			if i > 0 {
				p.pkt.Payload = []byte{0, byte(i)}
			}
			out, seq = append(out, p), seq+1
		}
		if slices.Contains(after, a.captured) {
			h := a.pkt.Header
			h.SequenceNumber, h.Marker, h.Padding = seq, false, true
			out, seq = append(out, arrival{atMs: a.atMs + 1, kind: "video", pkt: &rtp.Packet{Header: h, PaddingSize: 255}}), seq+1
		}
	}
	return out
}

// expectWhole fails unless every picture in the file has all its packets.
func expectWhole(t *testing.T, r *recordingRig, packets int) {
	t.Helper()
	raw, err := os.ReadFile(r.rec.Path())
	if err != nil {
		t.Fatal(err)
	}
	var doc webmDoc
	if err := ebml.Unmarshal(bytes.NewReader(raw), &doc); err != nil {
		t.Fatal(err)
	}
	for _, c := range doc.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			if size := len(b.Data[0]); b.TrackNumber == 1 && size != 5+packets-1 {
				t.Fatalf("the picture at %d ms has %d bytes, want %d", int(c.Timecode)+int(b.Timecode), size, 5+packets-1)
			}
		}
	}
}

// A picture stays, and the next one comes long after it.
func TestASlideThatStays(t *testing.T) {
	for _, stays := range []int{3_000, 40_000, 100_000} {
		for _, filler := range []bool{false, true} {
			t.Run(fmt.Sprint(stays, " filler ", filler), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				video, audio := every(stays, 0, 0, h.video(0, 4*stays+200, 0)), h.audio(0, 4*stays+200)
				var after []int
				if filler {
					after = []int{0, stays, 2 * stays}
				}
				r.deliver(split(video, 3, after...), audio)
				pictures, sounds := r.finish()
				expectAll(t, "pictures", pictures, video)
				expectAll(t, "sounds", sounds, audio)
				expectTogether(t, pictures, sounds, 0, 4*stays+200)
				expectWhole(t, r, 3)
				last := int64(0)
				_, times := blocksOf(t, r.rec.Path())
				for _, ms := range times {
					if ms < last-1_000 {
						t.Fatalf("a block of %d ms comes after one of %d ms", ms, last)
					}
					last = max(last, ms)
				}
			})
		}
	}
}

// The slide on the screen when the recording pauses, or gets a new connection, is in the file.
func TestTheLastSlideBeforeAPause(t *testing.T) {
	for _, stays := range []int{100, 20_000} {
		for _, moved := range []bool{false, true} {
			t.Run(fmt.Sprint(stays, " moved ", moved), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				end := 10_000 + stays
				first, audio := every(5_000, 0, 0, h.video(0, 10_040, 0)), h.audio(0, end)
				r.deliver(split(first, 3, 10_000), audio)
				next := &host{videoRTP: 777, audioRTP: 888}
				if moved {
					fresh := newTestWebRTCSource("sync")
					setCodec(fresh, "video/VP8")
					r.src = fresh
					r.rec.moveTo(fresh)
				} else {
					r.rec.Pause()
					r.nowMs = end + 5_000
					r.rec.Resume()
				}
				video, sound := next.video(end+6_000, end+9_000, end+6_000), next.audio(end+6_000, end+9_000)
				r.deliver(video, sound)
				pictures, sounds := r.finish()
				expectAll(t, "pictures", pictures, append(slices.Clone(first), video...))
				expectTogether(t, pictures, sounds, 0, end)
				expectTogether(t, pictures, sounds, end+6_000, end+9_000)
			})
		}
	}
}

// The packet numbers come round after 65,536 packets, a few minutes. Filler from the beginning must
// be forgotten by then.
func TestFillerFromLongAgoCostsNothing(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 100_000, 0), h.audio(0, 100_000)
	r.deliver(split(video, 30, 400, 440), audio)
	pictures, _ := r.finish()
	expectAll(t, "pictures", pictures, video)
	expectWhole(t, r, 30)
}

// Filler arrives in another order than it was sent, among itself or behind the next slide.
func TestFillerInAnotherOrder(t *testing.T) {
	for name, order := range map[string][]int{"swapped": {2, 1, 3}, "behind the next slide": {60_020, 60_020, 60_020}, "one of three": {1, 60_020, 2}} {
		t.Run(name, func(t *testing.T) {
			r := newLongRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := every(1_000, 0, 0, h.video(0, 30_000, 0)), h.audio(0, 30_000)
			sent, k := numbered(video, 3, 5_000, 6_000, 12_000), 0
			for i := range sent {
				if len(sent[i].pkt.Payload) == 0 {
					sent[i].atMs += order[k%3]%59_000 - 1
					k++
				}
			}
			r.deliver(sent, audio)
			pictures, _ := r.finish()
			expectAll(t, "pictures", pictures, video)
		})
	}
}

// What waits is given out only when it is whole: a slide whose end is missing is not written, and
// neither is one that needs a lost one.
func TestAHalfSlideIsNotWritten(t *testing.T) {
	for name, gone := range map[string]func(a arrival) bool{
		"end":    func(a arrival) bool { return a.captured == 10_000 && a.pkt.Marker },
		"middle": func(a arrival) bool { return a.captured == 10_000 && bytes.Equal(a.pkt.Payload, []byte{0, 1}) },
		"begin":  func(a arrival) bool { return a.captured == 10_000 && !a.pkt.Marker && len(a.pkt.Payload) > 2 },
		"all":    func(a arrival) bool { return a.captured == 10_000 },
	} {
		for _, ids := range []bool{true, false} {
			t.Run(fmt.Sprint(name, " ids ", ids), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				video, audio := every(5_000, 0, 0, h.video(0, 40_000, 0, 25_000)), h.audio(0, 40_000)
				if ids {
					for i := range video {
						p := video[i].pkt
						p.Payload = append([]byte{0x90, 0x80, 0x80, byte(i)}, p.Payload[1:]...)
					}
				}
				r.deliver(slices.DeleteFunc(split(video, 3), gone), audio)
				pictures, _ := r.finish()
				expectAll(t, "pictures", pictures, append(slices.Clone(video[:2]), video[5:]...))
				for _, ms := range []int{10_000, 15_000, 20_000} {
					if _, ok := pictures[ms]; ok {
						t.Errorf("the picture of %d ms is in the file", ms)
					}
				}
				expectWhole(t, r, 3)
			})
		}
	}
}

// While nothing else waits, a slide has all the time there is until its repair comes.
func TestASlideRepairedLate(t *testing.T) {
	for _, late := range []int{300, 540, 1_500} {
		t.Run(fmt.Sprint(late), func(t *testing.T) {
			r := newLongRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := every(3_000, 0, 0, h.video(0, 30_000, 0)), h.audio(0, 30_000)
			sent := split(video, 6)
			sent[3*6+2].atMs += late
			r.deliver(sent, audio)
			pictures, _ := r.finish()
			expectAll(t, "pictures", pictures, video)
			expectWhole(t, r, 6)
		})
	}
}

// The line stalls while a repair is on its way: the stall is no time in which it could have come.
func TestARepairAfterAStall(t *testing.T) {
	for _, ms := range []int{200, 450, 600} {
		t.Run(fmt.Sprint(ms), func(t *testing.T) {
			r := newLongRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 10_000, 0), h.audio(0, 10_000)
			sent := split(video, 4)
			stall(1_045, 1_045+ms, 2).carry(sent, audio)
			sent[25*4+1].atMs = 1_045 + ms + 150 // captured at 1000
			r.deliver(sent, audio)
			pictures, sounds := r.finish()
			expectAll(t, "pictures", pictures, video)
			expectTogether(t, pictures, sounds, 0, 10_000)
		})
	}
}

// A slide is lost with everything of it. The next one is a keyframe and stays for a long time: it is
// not held back for the lost one.
func TestASlideBehindALostOne(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := every(5_000, 0, 0, h.video(0, 15_040, 0, 15_000)), h.audio(0, 90_000)
	sent := slices.DeleteFunc(split(video, 3), func(a arrival) bool { return a.captured == 10_000 })
	r.deliver(sent, audio)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, []arrival{video[0], video[1], video[3]})
	expectTogether(t, pictures, sounds, 0, 90_000)
}

// The sound of a new section comes before its first picture, while a picture of the old one still
// has a gap. What is whole behind the gap belongs to the old section.
func TestANewSectionWhileAPictureHasAGap(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 2_000, 0, 1_720), muted(h.audio(0, 2_000), [2]int{1_000, 2_000})
	sent := slices.Delete(split(video, 3), 40*3+1, 40*3+2)
	r.deliver(sent, audio)
	r.rec.Pause()
	r.nowMs = 5_000
	r.rec.Resume()
	next := &host{videoRTP: 777, audioRTP: 888}
	more, sound := next.video(5_100, 9_000, 5_100), next.audio(5_000, 9_000)
	r.deliver(more, sound)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, append(slices.Clone(video[43:]), more...))
	expectAll(t, "sounds", sounds, append(audio, sound...))
	if last, first := pictures[1_960], sounds[5_000]; first <= last {
		t.Errorf("the new section begins at %d ms, but the old one has a picture at %d ms", first, last)
	}
	expectTogether(t, pictures, sounds, 5_100, 9_000)
}

// A sender that starts its numbers again, lower or anywhere.
func TestNumbersThatBeginAnew(t *testing.T) {
	for _, step := range []uint16{2_000, 20_000, 32_768, 40_000} {
		for _, at := range []int{1, 50} {
			t.Run(fmt.Sprint(step, " after ", at), func(t *testing.T) {
				r := newLongRecordingRig(t, "video/VP8")
				h := &host{}
				video, audio := h.video(0, 8_000, 0, at*40), h.audio(0, 8_000)
				sent := split(video, 3)
				for i := at * 3; i < len(sent); i++ {
					sent[i].pkt.SequenceNumber -= step
				}
				if at == 1 {
					sent = slices.Delete(sent, 2, 3) // nothing is given out before
				}
				r.deliver(sent, audio)
				pictures, _ := r.finish()
				expectAll(t, "pictures", pictures, video[at:])
			})
		}
	}
}

// VP8 can send a picture in partitions. The second one begins too, but no picture.
func TestTheSecondPartitionIsNoPicture(t *testing.T) {
	r := newLongRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 4_000, 0, 2_000), h.audio(0, 4_000)
	sent := split(video, 3)
	for i := range sent {
		if i%3 == 1 {
			sent[i].pkt.Payload = []byte{0x11, 1}
		}
	}
	r.deliver(slices.Delete(sent, 20*3, 20*3+1), audio)
	pictures, _ := r.finish()
	expectAll(t, "pictures", pictures, append(slices.Clone(video[:20]), video[50:]...))
	expectWhole(t, r, 3)
}
