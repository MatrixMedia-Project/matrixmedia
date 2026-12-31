// SPDX-License-Identifier: Apache-2.0
//
// VP8 recordings are the same files, byte for byte, as before the recorder learned H.264.

package main

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"testing"
)

// vp8RecordingSHA256 is of the file the recorder wrote for these packets when VP8 was the only
// video it knew, and with the last picture before the pause and before the re-publish, which got
// lost then. Change it only together with a wanted change of VP8 recordings.
const vp8RecordingSHA256 = "cca646c18d17b2154fe53d08546da854c684f0d95f3381201656846e56765634"

func TestAVP8RecordingIsTheSameFileAsEver(t *testing.T) {
	r := newRecordingRig(t, "video/VP8")
	a := &host{videoRTP: 4_294_900_000, audioRTP: 777, videoSeq: 65_500}
	// The first keyframe is late, one picture is lost, one arrives late.
	video := a.video(0, 4000, 400, 2000)
	video = append(video[:30], video[31:]...)
	video[40].atMs += 90
	r.deliver(a.audio(0, 4000), video)
	// A pause, and then a re-publish, whose sound comes first.
	r.rec.Pause()
	r.deliver(a.audio(4000, 5000), a.video(4000, 5000))
	r.rec.Resume()
	r.deliver(a.audio(5000, 7000), a.video(5000, 7000, 5120))
	again := newTestWebRTCSource("sync")
	setCodec(again, "video/VP8")
	r.rec.moveTo(again)
	r.src = again
	b := &host{videoRTP: 5, audioRTP: 4_294_967_000}
	r.deliver(b.audio(9000, 11000), b.video(9200, 11000, 9240))
	r.rec.Finalise()
	expectSHA256(t, vp8RecordingSHA256, r.rec.Path())
}

// The same for pictures of several packets, with packets lost at the end, where the recorder has
// to decide what to do with pictures that are not complete.
const vp8EndingsSHA256 = "960a0b3eb3caa7d5688d3aca8132120756b1c9c5abccd8d14dca83f623d45027"

func TestVP8RecordingsEndAsEver(t *testing.T) {
	var paths []string
	for packets := 1; packets <= 4; packets++ {
		for lost := 0; lost <= 7; lost++ { // counted from the last packet; 0 is none
			r := newRecordingRig(t, "video/VP8")
			h := &host{videoSeq: 65_500}
			var video []arrival
			for _, a := range h.video(0, 1200, 0) {
				frame := a.pkt.Payload[1:]
				for i := range packets {
					p := a
					p.pkt = a.pkt.Clone()
					p.pkt.SequenceNumber = 65_500 + uint16(len(video))
					p.pkt.Marker = i == packets-1
					p.pkt.Payload = append([]byte{0}, frame...) // a later part of the picture
					if i == 0 {
						p.pkt.Payload[0] = 0x10
					}
					video = append(video, p)
				}
			}
			if n := len(video) - lost; lost > 0 {
				video = append(video[:n:n], video[n+1:]...)
			}
			r.deliver(h.audio(0, 1200), video)
			r.rec.Finalise()
			paths = append(paths, r.rec.Path())
		}
	}
	expectSHA256(t, vp8EndingsSHA256, paths...)
}

// expectSHA256 compares the files, one after the other, with a sum from before.
func expectSHA256(t *testing.T, want string, paths ...string) {
	t.Helper()
	sum, size := sha256.New(), 0
	for _, path := range paths {
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		size += len(raw)
		sum.Write(raw)
	}
	if got := hex.EncodeToString(sum.Sum(nil)); got != want {
		t.Errorf("VP8 recordings changed: %d bytes in %d files, sha256 %s", size, len(paths), got)
	}
}
