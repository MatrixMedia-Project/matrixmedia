// SPDX-License-Identifier: Apache-2.0
//
// Reading H.264 as far as a recording needs it: the size of the picture, what a decoder has to
// know before the first one (the parameter sets), and which kind of slice a packet carries.
// Section numbers are those of ITU-T H.264.

package main

import (
	"encoding/binary"
	"errors"
)

const (
	h264NALTypeSlice     = 1 // coded slice of a picture that is not an IDR picture
	h264NALTypeAUD       = 9
	h264NALTypeEndOfSeq  = 10
	h264NALTypeEndOfStrm = 11
	h264NALTypeFiller    = 12
)

var errH264Short = errors.New("h264: cut off")

// bitReader reads the fields of a NAL unit. After the end it returns zeros and sets err.
type bitReader struct {
	data []byte
	pos  int // in bits
	err  error
}

func (b *bitReader) bit() uint32 {
	if b.pos >= 8*len(b.data) {
		b.err = errH264Short
		return 0
	}
	v := b.data[b.pos/8] >> (7 - b.pos%8) & 1
	b.pos++
	return uint32(v)
}

func (b *bitReader) bits(n int) (v uint32) {
	for range n {
		v = v<<1 | b.bit()
	}
	return v
}

// ue is an unsigned Exp-Golomb number (9.1).
func (b *bitReader) ue() uint32 {
	zeros := 0
	for b.bit() == 0 {
		if zeros++; zeros > 31 || b.err != nil {
			b.err = errH264Short
			return 0
		}
	}
	return 1<<zeros - 1 + b.bits(zeros)
}

// se is a signed Exp-Golomb number (9.1.1).
func (b *bitReader) se() int32 {
	v := b.ue()
	if v&1 == 1 {
		return int32(v/2 + 1)
	}
	return -int32(v / 2)
}

// h264RBSP is what a NAL unit says, without its header byte and without the bytes that keep
// start codes out of it (7.4.1).
func h264RBSP(nal []byte) []byte {
	out := make([]byte, 0, len(nal))
	zeros := 0
	for _, c := range nal[min(1, len(nal)):] {
		if zeros >= 2 && c == 3 {
			zeros = 0
			continue
		}
		if c == 0 {
			zeros++
		} else {
			zeros = 0
		}
		out = append(out, c)
	}
	return out
}

// h264Sequence is what a recording needs of a sequence parameter set.
type h264Sequence struct {
	id                         uint32
	profile, compat, level     byte
	chroma, depthLuma, depthCh uint32 // the two depths are bits minus 8
	width, height              int
}

// h264HighProfile reports whether a profile has the fields about colour in its SPS (7.3.2.1.1).
func h264HighProfile(profile byte) bool {
	switch profile {
	case 100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135:
		return true
	}
	return false
}

// parseH264SPS reads a sequence parameter set (7.3.2.1.1) as far as the size of the picture.
func parseH264SPS(nal []byte) (h264Sequence, error) {
	b := &bitReader{data: h264RBSP(nal)}
	s := h264Sequence{chroma: 1}
	s.profile, s.compat, s.level = byte(b.bits(8)), byte(b.bits(8)), byte(b.bits(8))
	s.id = b.ue()
	separatePlanes := uint32(0)
	if h264HighProfile(s.profile) {
		if s.chroma = b.ue(); s.chroma == 3 {
			separatePlanes = b.bit()
		}
		s.depthLuma, s.depthCh = b.ue(), b.ue()
		b.bit() // qpprime_y_zero_transform_bypass_flag
		if b.bit() == 1 {
			lists := 8
			if s.chroma == 3 {
				lists = 12
			}
			for i := range lists {
				if b.bit() == 1 {
					skipH264ScalingList(b, i < 6)
				}
			}
		}
	}
	b.ue() // log2_max_frame_num_minus4
	switch b.ue() {
	case 0:
		b.ue() // log2_max_pic_order_cnt_lsb_minus4
	case 1:
		b.bit()
		b.se()
		b.se()
		for n := b.ue(); n > 0 && b.err == nil; n-- {
			b.se()
		}
	}
	b.ue()  // max_num_ref_frames
	b.bit() // gaps_in_frame_num_value_allowed_flag
	widthMBs, heightUnits := b.ue()+1, b.ue()+1
	frameMBsOnly := b.bit()
	if frameMBsOnly == 0 {
		b.bit() // mb_adaptive_frame_field_flag
	}
	b.bit() // direct_8x8_inference_flag
	var left, right, top, bottom uint32
	if b.bit() == 1 {
		left, right, top, bottom = b.ue(), b.ue(), b.ue(), b.ue()
	}
	if b.err != nil {
		return s, b.err
	}
	// 16384 is more than any level allows, and keeps the numbers below small.
	const tooLarge = 16384
	if s.id > 31 || s.chroma > 3 || s.depthLuma > 6 || s.depthCh > 6 ||
		widthMBs > tooLarge/16 || heightUnits > tooLarge/16 ||
		max(left, right, top, bottom) > tooLarge {
		return s, errors.New("h264: a sequence parameter set with impossible values")
	}
	// One step of cropping, in pixels (7.4.2.1.1).
	stepX, stepY := uint32(1), 2-frameMBsOnly
	if separatePlanes == 0 {
		if s.chroma == 1 || s.chroma == 2 {
			stepX = 2
		}
		if s.chroma == 1 {
			stepY *= 2
		}
	}
	s.width = int(widthMBs*16) - int((left+right)*stepX)
	s.height = int(heightUnits*16*(2-frameMBsOnly)) - int((top+bottom)*stepY)
	if s.width <= 0 || s.height <= 0 {
		return s, errors.New("h264: a sequence parameter set without a picture")
	}
	return s, nil
}

func skipH264ScalingList(b *bitReader, small bool) {
	size := 64
	if small {
		size = 16
	}
	last, next := int32(8), int32(8)
	for range size {
		if next != 0 {
			next = (last + b.se() + 256) % 256
		}
		if next != 0 {
			last = next
		}
	}
}

// h264SliceHead reads the first two fields of a slice (7.3.3): whether it is the first of its
// picture, and whether it is a B slice, which may refer to pictures that are shown later.
func h264SliceHead(nal []byte) (first, isB bool) {
	// Both fit into 12 bytes, whatever they are.
	b := &bitReader{data: h264RBSP(nal[:min(len(nal), 12)])}
	first = b.ue() == 0
	kind := b.ue() % 5
	return first && b.err == nil, kind == 1 && b.err == nil
}

// h264HasBSlice reports whether an RTP payload has the beginning of a B slice. Safe to call from
// a packet handler: it reads a few bytes.
func h264HasBSlice(payload []byte) bool {
	if len(payload) < 2 {
		return false
	}
	isB := func(nal []byte) bool {
		if len(nal) == 0 || nal[0]&0x1F != h264NALTypeSlice {
			return false
		}
		_, b := h264SliceHead(nal)
		return b
	}
	switch payload[0] & 0x1F {
	case h264NALFUA:
		// The byte before the fragment has the NAL type where the NAL's own header has it.
		return payload[1]&0x80 != 0 && isB(payload[1:])
	case h264NALSTAPA:
		for body := payload[1:]; len(body) >= 2; {
			size := int(binary.BigEndian.Uint16(body))
			if body = body[2:]; size > len(body) {
				return false
			}
			if isB(body[:size]) {
				return true
			}
			body = body[size:]
		}
		return false
	default:
		return isB(payload)
	}
}

// h264NALs splits a picture into its NAL units, each of which has its length in front of it in
// four bytes. What does not add up is left out.
func h264NALs(picture []byte) [][]byte {
	var nals [][]byte
	for len(picture) >= 4 {
		size := int(binary.BigEndian.Uint32(picture))
		picture = picture[4:]
		if size > len(picture) {
			break
		}
		if size > 0 {
			nals = append(nals, picture[:size])
		}
		picture = picture[size:]
	}
	return nals
}

func appendH264NAL(picture, nal []byte) []byte {
	return append(binary.BigEndian.AppendUint32(picture, uint32(len(nal))), nal...)
}

// h264Params are the parameter sets a decoder needs for the pictures that follow, by id. A
// value is never changed, so a copy is as good as the original.
type h264Params struct {
	sps, pps []h264ParamSet
}

type h264ParamSet struct {
	id  uint32
	nal string
}

// maxH264ParamSet is the longest parameter set the head of a file can hold.
const maxH264ParamSet = 1<<16 - 1

// with is p after nal, a parameter set, has arrived. One that cannot be read changes nothing.
func (p h264Params) with(nal []byte) h264Params {
	if len(nal) < 2 || len(nal) > maxH264ParamSet {
		return p
	}
	switch nal[0] & 0x1F {
	case h264NALTypeSPS:
		if s, err := parseH264SPS(nal); err == nil {
			p.sps = withH264ParamSet(p.sps, h264ParamSet{s.id, string(nal)})
		}
	case h264NALTypePPS:
		b := &bitReader{data: h264RBSP(nal[:min(len(nal), 12)])}
		if id := b.ue(); b.err == nil && id <= 255 {
			p.pps = withH264ParamSet(p.pps, h264ParamSet{id, string(nal)})
		}
	}
	return p
}

func withH264ParamSet(sets []h264ParamSet, set h264ParamSet) []h264ParamSet {
	out := make([]h264ParamSet, 0, len(sets)+1)
	replaced := false
	for _, s := range sets {
		if s.id == set.id {
			s, replaced = set, true
		}
		out = append(out, s)
	}
	if !replaced {
		out = append(out, set)
	}
	return out
}

func (p h264Params) equal(q h264Params) bool {
	same := func(a, b []h264ParamSet) bool {
		if len(a) != len(b) {
			return false
		}
		for i := range a {
			if a[i] != b[i] {
				return false
			}
		}
		return true
	}
	return same(p.sps, q.sps) && same(p.pps, q.pps)
}

// complete reports whether pictures can be decoded with them, and whether they fit into the
// head of a file.
func (p h264Params) complete() bool {
	return len(p.sps) > 0 && len(p.pps) > 0 && len(p.sps) < 32 && len(p.pps) < 256
}

// size is that of the pictures; zero without a complete set.
func (p h264Params) size() pictureSize {
	if len(p.sps) == 0 {
		return pictureSize{}
	}
	s, _ := parseH264SPS([]byte(p.sps[0].nal))
	return pictureSize{s.width, s.height}
}

// inBand are the parameter sets as NAL units in front of a picture.
func (p h264Params) inBand() []byte {
	var out []byte
	for _, sets := range [][]h264ParamSet{p.sps, p.pps} {
		for _, s := range sets {
			out = appendH264NAL(out, []byte(s.nal))
		}
	}
	return out
}

// avcC is the AVCDecoderConfigurationRecord of ISO/IEC 14496-15, 5.3.3.1: how a Matroska and an
// MP4 file hold the parameter sets. Lengths in the pictures have four bytes.
func (p h264Params) avcC() []byte {
	first, _ := parseH264SPS([]byte(p.sps[0].nal))
	out := []byte{1, first.profile, first.compat, first.level, 0xFC | 3, 0xE0 | byte(len(p.sps))}
	add := func(sets []h264ParamSet) {
		for _, s := range sets {
			out = binary.BigEndian.AppendUint16(out, uint16(len(s.nal)))
			out = append(out, s.nal...)
		}
	}
	add(p.sps)
	out = append(out, byte(len(p.pps)))
	add(p.pps)
	switch first.profile {
	case 66, 77, 88:
	default:
		out = append(out, 0xFC|byte(first.chroma), 0xF8|byte(first.depthLuma), 0xF8|byte(first.depthCh), 0)
	}
	return out
}
