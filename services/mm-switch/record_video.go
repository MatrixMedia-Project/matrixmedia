// SPDX-License-Identifier: Apache-2.0
//
// What differs between the video codecs a recording can hold: how packets make a picture, what
// a finished picture is, and how the file describes the track. Time in the file, keyframes to
// begin with, pauses and re-publishes are the recorder's business and the same for all
// (record_webm.go).

package main

import (
	"time"

	"github.com/at-wat/ebml-go/webm"
	"github.com/pion/rtp"
	"github.com/pion/rtp/codecs"
)

// recordedVideo is one codec for one recording. The recorder calls it with its lock held.
type recordedVideo interface {
	codec() string
	newBuilder() *pictureBuilder
	// newSection: the pictures that follow come after a pause or from another source.
	newSection()
	// inspect looks at what the builder has put together.
	inspect(in received) picture
	// lost reports whether a picture before this one went missing. Called once for every
	// picture that is in time.
	lost(in received) bool
	// block is p as it goes into the file, and track describes the track. Called when p is
	// written, and track only for the first one.
	block(p picture) []byte
	track() webm.TrackEntry
	// wait is how long a new recording waits for its first keyframe.
	wait() time.Duration
}

// picture is a completed picture.
type picture struct {
	data     []byte // nil: there is nothing to write
	keyframe bool
	refused  string // why the recording cannot go on with it; "" if it can
}

// recordedVideoFor is how a new recording holds video of this codec. "" is a source whose video
// has not arrived, or that has none: VP8, which is what everything but WHIP sends.
func recordedVideoFor(codec string) recordedVideo {
	if codec == VideoCodecH264 {
		return &h264Recording{}
	}
	return &vp8Recording{}
}

// ── VP8 ──────────────────────────────────────────────────────────────

type vp8Recording struct {
	lastPID uint16 // PictureID of the last frame built, for spotting a missing one
	havePID bool
}

func (v *vp8Recording) codec() string       { return VideoCodecVP8 }
func (v *vp8Recording) wait() time.Duration { return recorderPictureWait }
func (v *vp8Recording) newSection()         { v.havePID = false }

func (v *vp8Recording) newBuilder() *pictureBuilder {
	return newPictureBuilder(func() rtp.Depacketizer { return &codecs.VP8Packet{} }, func(payload []byte) bool {
		return payload[0]&0x17 == 0x10 // the start of partition 0 (RFC 7741 §4.2)
	})
}

func (v *vp8Recording) inspect(in received) picture {
	// VP8 keyframe iff the frame tag's P-bit (byte 0, bit 0) is clear.
	return picture{data: in.data, keyframe: in.data[0]&0x01 == 0}
}

// lost: PictureIDs say exactly; a stream without them falls back to the builder's
// dropped-packet count (which also counts padding, hence only as the fallback).
func (v *vp8Recording) lost(in received) bool {
	var head codecs.VP8Packet
	if _, err := head.Unmarshal(in.head.Payload); err != nil || head.I == 0 {
		v.havePID = false
		return in.gap
	}
	lost := v.havePID && !pictureIDFollows(v.lastPID, head.PictureID)
	v.lastPID, v.havePID = head.PictureID, true
	return lost
}

// pictureIDFollows reports whether next is the PictureID right after prev, in
// either the 7-bit or the 15-bit form (RFC 7741 §4.2).
func pictureIDFollows(prev, next uint16) bool {
	return next == (prev+1)&0x7FFF || next == (prev+1)&0x7F
}

func (v *vp8Recording) block(p picture) []byte { return p.data }

func (v *vp8Recording) track() webm.TrackEntry {
	return webm.TrackEntry{
		Name:        "Video",
		TrackNumber: 1,
		TrackUID:    1,
		TrackType:   1, // video — must come before CodecID per ExoPlayer
		CodecID:     "V_VP8",
		Video: &webm.Video{
			// Provisional — most VP8 streams are 720x480 from our
			// host pipeline. Real VP8 keyframes carry resolution in
			// the bitstream so players don't strictly rely on this.
			PixelWidth:  720,
			PixelHeight: 480,
		},
	}
}

// ── H.264 ────────────────────────────────────────────────────────────

// recorderH264PictureWait is recorderPictureWait for H.264. The file cannot say how its pictures
// are to be decoded before the first keyframe, and an encoder such as OBS sends the next one when
// its interval is over, whoever asks for it: OBS after two seconds as our guide wants it, after
// up to ten as it is installed. Then the file begins with the sound, and has no picture (see
// WebMRecorder.soundOnly).
const recorderH264PictureWait = 30 * time.Second

// refusedBFrames: the encoder sends pictures out of order. Viewers of the live stream do not get
// them in order either, and the time of each one in the file would be wrong.
const refusedBFrames = "b_frames"

// h264Recording holds H.264 pictures as they came, each with the lengths of its NAL units in
// front of them, as Matroska wants it. The parameter sets are in the head of the file; as soon as
// others arrive (a re-publish, another picture size), every keyframe carries its own as well.
type h264Recording struct {
	now     h264Params // for the pictures that arrive
	inFile  h264Params // what a decoder of the file knows by now
	changed bool       // the head of the file is not enough any more
	gap     bool       // packets are missing since the last picture that was whole
}

func (h *h264Recording) codec() string       { return VideoCodecH264 }
func (h *h264Recording) wait() time.Duration { return recorderH264PictureWait }
func (h *h264Recording) newSection()         { h.gap = false }

func (h *h264Recording) newBuilder() *pictureBuilder {
	return newPictureBuilder(func() rtp.Depacketizer { return &codecs.H264Packet{IsAVC: true} }, (&codecs.H264Packet{}).IsPartitionHead)
}

func (h *h264Recording) inspect(in received) picture {
	h.gap = h.gap || in.gap
	var p picture
	body := make([]byte, 0, len(in.data))
	slices := 0
	for _, nal := range h264NALs(in.data) {
		switch kind := nal[0] & 0x1F; kind {
		case h264NALTypeSPS, h264NALTypePPS:
			h.now = h.now.with(nal)
			continue
		case h264NALTypeAUD, h264NALTypeEndOfSeq, h264NALTypeEndOfStrm, h264NALTypeFiller:
			continue // for a stream of bytes, not for a file
		case h264NALTypeSlice, h264NALTypeIDR:
			first, isB := h264SliceHead(nal)
			if isB {
				return picture{refused: refusedBFrames}
			}
			if slices == 0 && !first && h.gap {
				return picture{} // its beginning is what is missing
			}
			slices++
			p.keyframe = p.keyframe || kind == h264NALTypeIDR
		}
		body = appendH264NAL(body, nal)
	}
	if slices == 0 {
		return picture{}
	}
	if !h.now.complete() {
		h.gap = true // nobody can decode it, nor what refers to it
		return picture{}
	}
	p.data = body
	return p
}

// lost goes by the packet numbers: H.264 pictures have none of their own.
func (h *h264Recording) lost(received) bool {
	lost := h.gap
	h.gap = false
	return lost
}

func (h *h264Recording) block(p picture) []byte {
	news := !h.now.equal(h.inFile)
	h.changed = h.changed || news
	h.inFile = h.now
	if news || (h.changed && p.keyframe) {
		return append(h.now.inBand(), p.data...)
	}
	return p.data
}

func (h *h264Recording) track() webm.TrackEntry {
	h.inFile = h.now
	size := h.now.size()
	return webm.TrackEntry{
		Name:         "Video",
		TrackNumber:  1,
		TrackUID:     1,
		TrackType:    1, // before CodecID and CodecPrivate, as for VP8
		CodecID:      "V_MPEG4/ISO/AVC",
		CodecPrivate: h.now.avcC(),
		Video:        &webm.Video{PixelWidth: uint64(size.w), PixelHeight: uint64(size.h)},
	}
}
