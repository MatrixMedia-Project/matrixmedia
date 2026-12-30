// SPDX-License-Identifier: Apache-2.0

package main

import (
	"encoding/hex"
	"testing"
)

func unhex(t testing.TB, s string) []byte {
	t.Helper()
	b, err := hex.DecodeString(s)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

// Parameter sets that x264 wrote, and how ffmpeg put them into the head of a Matroska file.
var h264Real = []struct {
	name, sps, pps, avcC string
	w, h                 int
}{
	{"baseline 854x480", "6742c01fd900d83de6f0110000030001000003003c8f183248", "68cb83cb20",
		"0142c01fffe100196742c01fd900d83de6f0110000030001000003003c8f18324801000568cb83cb20", 854, 480},
	{"baseline 1280x720", "6742c01fd9005005bb0110000003001000000303c8f1832480", "68cb83cb20",
		"0142c01fffe100196742c01fd9005005bb0110000003001000000303c8f183248001000568cb83cb20", 1280, 720},
	{"high, 1080 lines out of 1088", "67640028acb200f0044fcb8088000003000800000301e078c19240", "68ebc3cb22c0",
		"01640028ffe1001b67640028acb200f0044fcb8088000003000800000301e078c1924001000668ebc3cb22c0fdf8f800", 1920, 1080},
	{"4:4:4 with 10 bits", "67f4002890d96401e0089f89c044000003000400000300f03c60c920", "68ebc3c44844",
		"01f40028ffe1001c67f4002890d96401e0089f89c044000003000400000300f03c60c92001000668ebc3c44844fffafa00", 1920, 1080},
	{"4:2:2 interlaced", "677a001fbce402d0936022000003000200000300783e2c5c90", "68fb83cb22c0",
		"017a001fffe10019677a001fbce402d0936022000003000200000300783e2c5c9001000668fb83cb22c0fef8f800", 720, 576},
	{"high with its own scaling", "6764000dacb20283f60220000003002000000781e28549", "68ebc3cb3002c0",
		"0164000dffe100176764000dacb20283f60220000003002000000781e2854901000768ebc3cb3002c0fdf8f800", 320, 240},
}

func TestTheHeadOfAnH264FileIsWhatFFmpegWrites(t *testing.T) {
	for _, tc := range h264Real {
		p := h264Params{}.with(unhex(t, tc.pps)).with(unhex(t, tc.sps))
		if !p.complete() {
			t.Fatalf("%s: not complete", tc.name)
		}
		if got := p.size(); got != (pictureSize{tc.w, tc.h}) {
			t.Errorf("%s: size %v, want %dx%d", tc.name, got, tc.w, tc.h)
		}
		if got := hex.EncodeToString(p.avcC()); got != tc.avcC {
			t.Errorf("%s: avcC\n %s, want\n %s", tc.name, got, tc.avcC)
		}
	}
}

func TestParameterSetsReplaceTheOnesWithTheirID(t *testing.T) {
	small, large, pps := unhex(t, h264Real[0].sps), unhex(t, h264Real[1].sps), unhex(t, h264Real[0].pps)
	otherPPS := []byte{0x68, 0x40, 0x80} // id 1
	p := h264Params{}.with(small)
	if p.complete() {
		t.Error("complete without a picture parameter set")
	}
	p = p.with(pps)
	q := p.with(large)
	if !p.complete() || !q.complete() || p.equal(q) || p.size().w != 854 || q.size().w != 1280 || len(q.sps) != 1 {
		t.Errorf("a new set with the same id: %v then %v", p.size(), q.size())
	}
	if !p.equal(q.with(small)) {
		t.Error("the old set again is not the same as before")
	}
	if r := p.with(otherPPS); len(r.pps) != 2 || r.equal(p) {
		t.Errorf("a set with another id: %d sets", len(r.pps))
	}
	// What cannot be read, or would not fit, changes nothing.
	for _, bad := range [][]byte{nil, {0x67}, {0x67, 0x42, 0xc0}, small[:8], {0x68}, {0x68, 0, 0, 0}, {0x65, 0x88},
		append([]byte{0x68, 0x80}, make([]byte, 1<<16)...)} {
		if !p.with(bad).equal(p) {
			t.Errorf("%x... was taken for a parameter set", bad[:min(8, len(bad))])
		}
	}
}

func TestBFramesAreRecognised(t *testing.T) {
	const p, b, i = 0xC0, 0xA0, 0x88 // the first slice of a picture, by kind (7.3.3)
	for _, tc := range []struct {
		name    string
		payload []byte
		want    bool
	}{
		{"P", []byte{0x41, p, 1}, false},
		{"B", []byte{0x01, b, 1}, true},
		{"all slices of the picture are B", []byte{0x01, 0x9C, 1}, true}, // slice_type 6 is 00111, after a 1
		{"IDR", []byte{0x65, i, 1}, false},
		{"P in the middle of a picture", []byte{0x01, 0x50, 1}, false}, // first_mb 1 is 010
		{"B in the middle of a picture", []byte{0x01, 0x48, 1}, true},
		{"beginning of a fragmented B", []byte{0x1C, 0x81, b, 1}, true},
		{"middle of a fragmented picture", []byte{0x1C, 0x01, b, 1}, false},
		{"beginning of a fragmented P", []byte{0x5C, 0x81, p, 1}, false},
		{"B in an aggregate", []byte{0x18, 0, 2, 0x09, 0xF0, 0, 3, 0x01, b, 1}, true},
		{"no B in an aggregate", []byte{0x18, 0, 2, 0x09, 0xF0, 0, 3, 0x41, p, 1}, false},
		{"a broken aggregate", []byte{0x18, 0xFF, 0xFF, 0x01, b}, false},
		{"nothing", nil, false},
		{"a header alone", []byte{0x01}, false},
	} {
		if got := h264HasBSlice(tc.payload); got != tc.want {
			t.Errorf("%s: %t, want %t", tc.name, got, tc.want)
		}
	}
}

// Whatever a publisher sends, reading it ends and does not panic.
func FuzzH264Reading(f *testing.F) {
	for _, r := range h264Real {
		f.Add(unhex(f, r.sps))
		f.Add(unhex(f, r.pps))
	}
	f.Add([]byte{0x1C, 0x81, 0xA0})
	f.Add([]byte{0, 0, 0, 1, 0x67, 0, 0, 0, 2, 0x68, 0x80})
	f.Fuzz(func(t *testing.T, b []byte) {
		h264HasBSlice(b)
		p := h264Params{}.with(b)
		for _, nal := range h264NALs(b) {
			h264SliceHead(nal)
			p = p.with(nal)
		}
		if len(p.sps) > 0 {
			if s := p.size(); s.w <= 0 || s.h <= 0 {
				t.Errorf("size %v", s)
			}
			p.avcC()
		}
	})
}
