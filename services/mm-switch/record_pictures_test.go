// SPDX-License-Identifier: Apache-2.0

package main

import (
	"math/rand"
	"testing"

	"github.com/pion/rtp"
)

// The builder works under the recorder's lock, so it must never panic, whatever arrives, and never
// hold more than its limit.
func TestThePictureBuilderTakesAnything(t *testing.T) {
	for name, format := range map[string]recordedVideo{"VP8": &vp8Recording{}, "H264": &h264Recording{}} {
		t.Run(name, func(t *testing.T) {
			rng := rand.New(rand.NewSource(1))
			for range 50 {
				b := format.newBuilder()
				seq, ts := uint16(rng.Uint32()), rng.Uint32()
				for range 1_000 {
					switch rng.Intn(60) {
					case 0:
						seq = uint16(rng.Uint32())
					case 1:
						ts = rng.Uint32()
					case 2:
						seq += uint16(rng.Intn(3_000))
					case 3, 4, 5, 6:
						seq -= uint16(rng.Intn(8))
					case 7, 8, 9, 10, 11, 12, 13:
						ts += uint32(rng.Intn(200_000))
					default:
						seq++
					}
					payload := make([]byte, max(0, rng.Intn(8)-2))
					rng.Read(payload)
					if len(payload) > 0 && rng.Intn(2) == 0 {
						payload[0] = []byte{0x10, 0x90, 0x00, 0x7C, 0x67, 0x78, 0x65}[rng.Intn(7)]
					}
					p := &rtp.Packet{Header: rtp.Header{SequenceNumber: seq, Timestamp: ts, Marker: rng.Intn(3) == 0}, Payload: payload}
					for _, in := range append(b.push(p), b.take(ts+uint32(rng.Intn(200_000)), rng.Intn(200) == 0)...) {
						if len(in.data) > 0 {
							format.inspect(in)
							format.lost(in)
						}
					}
					if len(b.waiting) > recorderVideoMaxLate {
						t.Fatalf("%d packets wait", len(b.waiting))
					}
				}
			}
		})
	}
}
