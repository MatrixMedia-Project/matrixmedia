// SPDX-License-Identifier: Apache-2.0
//
// The Android app sends no sound at all while its microphone is muted, and its clock stands
// still meanwhile: the first packet after the mute goes on where the last one stopped. A line
// that stalls looks the same at first, but then the sound catches up.

package main

import (
	"fmt"
	"os"
	"testing"

	"github.com/at-wat/ebml-go"
	"github.com/at-wat/ebml-go/webm"
)

// muted takes the sound captured in each [from, to) out, as a muted microphone does: the numbers
// and the clock of what follows go on as if no time had passed.
func muted(sound []arrival, mutes ...[2]int) []arrival {
	var out []arrival
	gone := 0
	for _, a := range sound {
		off := false
		for _, m := range mutes {
			off = off || a.captured >= m[0] && a.captured < m[1]
		}
		if off {
			gone++
			continue
		}
		a.pkt.SequenceNumber -= uint16(gone)
		a.pkt.Timestamp -= uint32(gone) * 960
		out = append(out, a)
	}
	return out
}

// A line says when what was captured at ms arrives. Sound and pictures take the same one.
type line func(ms int) int

func (l line) carry(tracks ...[]arrival) {
	for _, sent := range tracks {
		for i := range sent {
			sent[i].atMs = l(sent[i].captured)
		}
	}
}

// stall is a line on which nothing arrives from `from` to `to`. What has waited then comes `speed`
// times as fast as it was captured, until it is made good.
func stall(from, to int, speed float64) line {
	return func(ms int) int {
		if ms < from {
			return ms
		}
		return max(ms, to+int(float64(ms-from)/speed))
	}
}

// then is what arrives over the line l and next over the line n.
func (l line) then(n line) line { return func(ms int) int { return n(l(ms)) } }

func TestSoundAfterAMuteStaysWithThePicture(t *testing.T) {
	for _, mutes := range [][][2]int{
		{{2_000, 32_000}},
		{{2_000, 2_500}},
		{{2_000, 5_000}, {6_000, 6_400}, {6_500, 9_000}, {20_000, 30_000}},
	} {
		t.Run(fmt.Sprint(mutes), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{videoRTP: 5_000, audioRTP: 0xFFFFF000}
			video, audio := h.video(0, 36_000, 0), muted(h.audio(0, 36_000), mutes...)
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectAll(t, "pictures", pictures, video)
			expectAll(t, "sounds", sounds, audio)
			expectTogether(t, pictures, sounds, 0, 36_000)
		})
	}
}

// Right after the mute the recording ends, pauses, or gets a new connection of the same host:
// too early to have seen much of the sound.
func TestWhatFollowsRightAfterAMute(t *testing.T) {
	for _, after := range []int{80, 200, 400} {
		t.Run(fmt.Sprint("end ", after), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			end := 12_000 + after
			video, audio := h.video(0, end, 0), muted(h.audio(0, end), [2]int{2_000, 12_000})
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectAll(t, "sounds", sounds, audio)
			expectTogether(t, pictures, sounds, 12_000, end)
		})
		t.Run(fmt.Sprint("pause ", after), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			end := 12_000 + after
			video, audio := h.video(0, end, 0), muted(h.audio(0, end), [2]int{2_000, 12_000})
			r.deliver(video, audio)
			r.rec.Pause()
			r.nowMs = 20_000
			r.rec.Resume()
			more, sound := h.video(20_000, 23_000, 20_000), h.audio(20_000, 23_000)
			r.deliver(more, sound)
			pictures, sounds := r.finish()
			expectAll(t, "sounds", sounds, append(audio, sound...))
			expectTogether(t, pictures, sounds, 12_000, end)
			expectTogether(t, pictures, sounds, 20_000, 23_000)
			if last, first := sounds[end-20], pictures[20_000]; first <= last {
				t.Errorf("after the pause the file goes on at %d ms, but the sound before it is at %d ms", first, last)
			}
		})
		t.Run(fmt.Sprint("new connection ", after), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			end := 12_000 + after
			video, audio := h.video(0, end, 0), muted(h.audio(0, end), [2]int{2_000, 12_000})
			r.deliver(video, audio)
			fresh := newTestWebRTCSource("sync")
			setCodec(fresh, "video/VP8")
			r.src = fresh
			r.rec.moveTo(fresh)
			again := &host{videoRTP: 123_456, audioRTP: 654_321}
			more, sound := again.video(14_000, 17_000, 14_000), again.audio(14_000, 17_000)
			r.deliver(more, sound)
			pictures, sounds := r.finish()
			expectAll(t, "sounds", sounds, append(audio, sound...))
			expectTogether(t, pictures, sounds, 12_000, end)
			expectTogether(t, pictures, sounds, 14_000, 17_000)
		})
	}
}

func TestAMuteBeforeTheFirstPicture(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 6_000, 1_600), muted(h.audio(0, 6_000), [2]int{400, 1_400})
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "pictures", pictures, video[40:])
	expectTogether(t, pictures, sounds, 1_600, 6_000)
}

func TestAMuteInARecordingWithoutPictures(t *testing.T) {
	r := newRecordingRig(t, "")
	audio := muted((&host{}).audio(0, 20_000), [2]int{5_000, 15_000})
	r.deliver(audio)
	_, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
	if d := sounds[15_000] - sounds[4_980]; d < 10_000 || d > 10_040 {
		t.Errorf("the mute of 10 s is %d ms long in the file", d)
	}
}

// A line that stalls holds back the pictures as well, however slowly that is made good.
func TestAStallIsNoMute(t *testing.T) {
	for _, ms := range []int{250, 600, 1_500, 3_000} {
		for _, speed := range []float64{1.1, 1.2, 1.3, 1.7, 3, 50} {
			t.Run(fmt.Sprint(ms, " ", speed), func(t *testing.T) {
				r := newRecordingRig(t, "video/VP8")
				h := &host{audioRTP: 99}
				video, audio := h.video(0, 40_000, 0), h.audio(0, 40_000)
				stall(2_000, 2_000+ms, speed).then(stall(36_000, 36_000+ms, speed)).carry(video, audio)
				r.deliver(video, audio)
				pictures, sounds := r.finish()
				expectAll(t, "sounds", sounds, audio)
				expectTogether(t, pictures, sounds, 0, 40_000)
			})
		}
	}
}

// After a stall the sound is not held for long, so that it is not written behind the pictures.
func TestAfterAStallTheFileStaysInOrder(t *testing.T) {
	for _, speed := range []float64{1.2, 3, 6, 50} {
		t.Run(fmt.Sprint(speed), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 20_000, 0), h.audio(0, 20_000)
			stall(2_000, 5_000, speed).carry(video, audio)
			r.deliver(video, audio)
			r.rec.Finalise()
			f, err := os.Open(r.rec.Path())
			if err != nil {
				t.Fatal(err)
			}
			defer f.Close()
			var file struct {
				Header  webm.EBMLHeader `ebml:"EBML"`
				Segment webm.Segment    `ebml:"Segment"`
			}
			if err := ebml.Unmarshal(f, &file); err != nil {
				t.Fatal(err)
			}
			last := 0
			for _, c := range file.Segment.Cluster {
				for _, b := range c.SimpleBlock {
					at := int(c.Timecode) + int(b.Timecode)
					if at < last {
						t.Fatalf("a block of %d ms comes after one of %d ms", at, last)
					}
					last = at
				}
			}
		})
	}
}

// A line that delivers in clumps: a stall, a little, and the next stall.
func TestStallsCloseTogetherAreNoMute(t *testing.T) {
	for _, between := range []int{20, 100, 160, 300} {
		t.Run(fmt.Sprint(between), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 10_000, 0), h.audio(0, 10_000)
			stall(2_000, 2_600, 1).then(stall(2_600+between, 3_000+between, 50)).carry(video, audio)
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectTogether(t, pictures, sounds, 0, 10_000)
		})
	}
}

// From Wi-Fi to the mobile network: from one packet to the next, everything takes longer.
func TestALongerWayIsNoMute(t *testing.T) {
	for _, ms := range []int{210, 400, 1_000} {
		t.Run(fmt.Sprint(ms), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 10_000, 0), h.audio(0, 10_000)
			stall(3_000, 3_000+ms, 1).carry(video, audio)
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectTogether(t, pictures, sounds, 0, 10_000)
		})
	}
}

// The line fills up quickly, and then a quarter of a second of sound is lost: its clock ran on.
func TestALossOnALineThatFillsUpIsNoMute(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 10_000, 0), h.audio(0, 10_000)
	line(func(ms int) int { return ms + min(max(ms-3_000, 0)*8/10, 800) }).carry(video, audio)
	r.deliver(video, append(audio[:200:200], audio[212:]...))
	pictures, sounds := r.finish()
	expectTogether(t, pictures, sounds, 0, 10_000)
}

// A few packets come after a stall, and then the recording ends or pauses.
func TestTheEndRightAfterAStall(t *testing.T) {
	for _, more := range []int{20, 80, 200} {
		t.Run(fmt.Sprint(more), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 5_200, 0), h.audio(0, 5_200)
			stall(2_000, 5_000, 1.2).carry(video, audio)
			until := func(sent []arrival) (out []arrival) {
				for _, a := range sent {
					if a.atMs < 5_000+more {
						out = append(out, a)
					}
				}
				return out
			}
			r.deliver(until(video), until(audio))
			pictures, sounds := r.finish()
			expectTogether(t, pictures, sounds, 0, 5_200)
		})
	}
}

// The line stalls at the moment the sound comes back, or before it, or gets slower during the
// mute. The mute is made good, and only the mute.
func TestAMuteOnABadLine(t *testing.T) {
	for name, l := range map[string]line{
		"stall as it ends":          stall(9_000, 9_600, 50),
		"slow stall as it ends":     stall(9_000, 9_600, 1.2),
		"stall across its end":      stall(8_700, 9_300, 1.5),
		"stall before it":           stall(4_000, 4_900, 1.2),
		"stall in the middle of it": stall(6_000, 7_500, 1.2),
		"a longer way since then":   stall(7_000, 7_400, 1),
		"slower and slower":         func(ms int) int { return ms + min(max(ms-3_000, 0)/5, 400) },
	} {
		t.Run(name, func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := h.video(0, 20_000, 0), muted(h.audio(0, 20_000), [2]int{5_000, 9_000})
			l.carry(video, audio)
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectAll(t, "sounds", sounds, audio)
			expectTogether(t, pictures, sounds, 0, 20_000)
		})
	}
}

// One word between two long mutes: nothing but pictures arrives after it.
func TestAWordBetweenTwoMutes(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 230_000, 0), muted(h.audio(0, 230_000), [2]int{5_000, 110_000}, [2]int{110_200, 220_000})
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
	expectTogether(t, pictures, sounds, 0, 230_000)
}

// every keeps one picture in `ms`, as a screen share does while nothing moves, and none in [off, on).
func every(ms, off, on int, video []arrival) (out []arrival) {
	for i, a := range video {
		if a.captured%ms == 0 && (a.captured < off || a.captured >= on) {
			a.pkt.SequenceNumber -= uint16(i - len(out))
			out = append(out, a)
		}
	}
	return out
}

// A word between two mutes with the camera off: too short to decide about, but the second mute
// makes good for both.
func TestAWordBetweenTwoMutesWithoutPictures(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video := every(40, 4_000, 28_000, h.video(0, 40_000, 0, 28_000))
	audio := muted(h.audio(0, 40_000), [2]int{5_000, 24_200}, [2]int{24_400, 24_700})
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectAll(t, "sounds", sounds, audio)
	expectTogether(t, pictures, sounds, 28_000, 40_000)
}

func TestAMuteWithFewPictures(t *testing.T) {
	for _, ms := range []int{1_000, 3_000} {
		t.Run(fmt.Sprint(ms), func(t *testing.T) {
			r := newRecordingRig(t, "video/VP8")
			h := &host{}
			video, audio := every(ms, 0, 0, h.video(0, 20_000, 0)), muted(h.audio(0, 20_000), [2]int{5_000, 9_020})
			r.deliver(video, audio)
			pictures, sounds := r.finish()
			expectAll(t, "sounds", sounds, audio)
			expectTogether(t, pictures, sounds, 0, 20_000)
		})
	}
}

// With slides, or with the camera off, there may be no picture to compare the sound with.
func TestAStallWithFewPicturesIsNoMute(t *testing.T) {
	for name, l := range map[string]line{
		"a longer way":     stall(10_100, 10_400, 1),
		"1 s, slowly":      stall(10_100, 11_100, 1.2),
		"3 s, slowly":      stall(10_100, 13_100, 1.2),
		"3 s, all at once": stall(10_100, 13_100, 50),
	} {
		for _, slides := range []bool{true, false} {
			t.Run(fmt.Sprint(name, ", slides ", slides), func(t *testing.T) {
				r := newRecordingRig(t, "video/VP8")
				h := &host{}
				video, audio := h.video(0, 60_000, 0, 30_000), h.audio(0, 60_000)
				if slides {
					video = every(3_000, 0, 0, video)
				} else {
					video = every(40, 5_000, 30_000, video)
				}
				l.carry(video, audio)
				r.deliver(video, audio)
				pictures, sounds := r.finish()
				expectTogether(t, pictures, sounds, 0, 60_000)
			})
		}
	}
}

// Packets that say nothing about how late the pictures are: filler and repairs carry the time of
// an old picture, and a big one takes a while until its last packet is there.
func TestPacketsOfOldPicturesDoNotCount(t *testing.T) {
	t.Run("filler while the screen stands still", func(t *testing.T) {
		r := newRecordingRig(t, "video/VP8")
		h := &host{}
		video, audio := h.video(0, 10_000, 0), h.audio(0, 40_000)
		filler := h.video(20_000, 20_040)
		filler[0].pkt.Payload, filler[0].pkt.Marker = nil, false
		filler[0].pkt.Padding, filler[0].pkt.PaddingSize = true, 255
		filler[0].pkt.Timestamp = video[len(video)-1].pkt.Timestamp
		video = append(append(video, filler...), h.video(30_000, 40_000, 30_000)...)
		stall(30_000, 31_000, 1.2).carry(video, audio)
		r.deliver(video, audio)
		pictures, sounds := r.finish()
		expectTogether(t, pictures, sounds, 0, 40_000)
	})
	t.Run("repair as the sound comes back", func(t *testing.T) {
		r := newRecordingRig(t, "video/VP8")
		h := &host{}
		video, audio := h.video(0, 10_000, 0), muted(h.audio(0, 10_000), [2]int{5_020, 5_420})
		video[125].atMs = 5_421 // captured at 5000
		r.deliver(video, audio)
		pictures, sounds := r.finish()
		expectTogether(t, pictures, sounds, 0, 10_000)
	})
	t.Run("a big slide", func(t *testing.T) {
		r := newRecordingRig(t, "video/VP8")
		h := &host{}
		video, audio := every(3_000, 0, 0, h.video(0, 24_000, 0)), muted(h.audio(0, 24_000), [2]int{5_000, 9_400})
		var packets []arrival
		for _, a := range video {
			for i := range 40 {
				p := a
				p.atMs += i * 20
				p.pkt = a.pkt.Clone()
				p.pkt.SequenceNumber = uint16(len(packets))
				p.pkt.Marker = i == 39
				if i > 0 {
					p.pkt.Payload = []byte{0, 0}
				}
				packets = append(packets, p)
			}
		}
		r.deliver(packets, audio)
		pictures, sounds := r.finish()
		expectTogether(t, pictures, sounds, 0, 24_000)
	})
}

// Other senders let the clock run on while they are silent.
func TestSilenceWithARunningClockStaysWhereItIs(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, before, after := h.video(0, 120_000, 0), h.audio(0, 2_060), h.audio(110_000, 120_000)
	stall(2_000, 2_600, 1.2).carry(video, before, after)
	r.deliver(video, before, after)
	pictures, sounds := r.finish()
	expectAll(t, "sounds", sounds, append(before, after...))
	expectTogether(t, pictures, sounds, 0, 120_000)
}

// Packets never come evenly, and the clocks of two machines never agree: in a long broadcast they
// drift half a second apart. Neither is a mute, and a mute then is still repaired.
func TestAMuteAfterALongDrift(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	h := &host{}
	video, audio := h.video(0, 620_000, 0), muted(h.audio(0, 620_000), [2]int{600_000, 610_000})
	line(func(ms int) int { return ms + ms*8/10_000 + ms*7919%60 }).carry(video, audio)
	r.deliver(video, audio)
	pictures, sounds := r.finish()
	expectTogether(t, pictures, sounds, 0, 620_000)
}
