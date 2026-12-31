// SPDX-License-Identifier: Apache-2.0
//
// Puts the packets of a recording's video together to pictures again.

package main

import (
	"time"

	"github.com/pion/rtp"
)

// How long the pictures behind a missing packet wait for its repair: 500 ms of them. That is several
// round trips, and a picture given up on costs everything until the next keyframe, so a recording
// waits rather than drops. The number of packets only caps the memory on a very fast stream.
const (
	recorderVideoMaxDelay = 500 * time.Millisecond
	recorderVideoMaxLate  = 1024
)

// received is a picture as it arrived.
type received struct {
	data []byte
	ts   uint32
	gap  bool       // packets before it are missing for good
	head rtp.Packet // its first packet
}

// pictureBuilder gives out every picture as soon as it is whole, in the order of the packet
// numbers. It does not wait for the packet after it: on a shared screen where nothing moves that
// one can take minutes. Filler, packets of nothing but padding with which a sender measures the
// line, is no picture and no gap either.
type pictureBuilder struct {
	unpacker func() rtp.Depacketizer   // a new one for each picture
	begins   func(payload []byte) bool // whether a picture can begin with this packet
	waiting  map[uint16]*rtp.Packet
	next     uint16 // the number after the last packet given out or given up
	newest   uint16
	newestTS uint32
	begun    bool // a packet has come
	given    bool // and one has been given out or given up
	gap      bool // since the last picture given out
}

func newPictureBuilder(unpacker func() rtp.Depacketizer, begins func([]byte) bool) *pictureBuilder {
	return &pictureBuilder{unpacker: unpacker, begins: begins, waiting: map[uint16]*rtp.Packet{}}
}

// push takes a packet and returns the pictures that are whole now. It keeps the packet.
func (b *pictureBuilder) push(p *rtp.Packet) []received {
	seq := p.SequenceNumber
	early := int16(seq-b.next) < 0
	switch {
	case !b.begun, early && b.next-seq > recorderVideoMaxLate:
		// The first one. Or the sender begins its numbers anew: seqWindow lets no other packet
		// through that is so late.
		clear(b.waiting)
		b.gap = b.begun
		b.begun, b.next, b.newest, b.newestTS = true, seq, seq, p.Timestamp
	case early && b.given:
		return nil // too late
	case early:
		b.next = seq
	case int16(seq-b.newest) > 0:
		b.newest, b.newestTS = seq, p.Timestamp
	}
	b.waiting[seq] = p
	return b.take(b.newestTS, false)
}

// take returns the pictures that are whole, and gives up on what is missing for too long at the
// time now of the pictures' clock, or at the end on everything that is missing.
func (b *pictureBuilder) take(now uint32, end bool) (out []received) {
	for len(b.waiting) > 0 {
		if until, whole := b.wholeUntil(); whole {
			if pic, ok := b.unpack(until); ok {
				out = append(out, pic)
			}
			continue
		}
		if !end && !b.waitedTooLong(now) {
			break
		}
		b.giveUp()
	}
	return out
}

func (b *pictureBuilder) isHead(p *rtp.Packet) bool { return len(p.Payload) > 0 && b.begins(p.Payload) }

// wholeUntil reports whether everything of the next picture is there, and the number after it. A
// picture ends with the marker, or where the time changes.
func (b *pictureBuilder) wholeUntil() (end uint16, whole bool) {
	first, ok := b.waiting[b.next]
	if ok && len(first.Payload) == 0 {
		return b.next + 1, true
	}
	for end = b.next; ok; {
		p, there := b.waiting[end]
		if !there {
			return 0, false
		}
		if p.Timestamp != first.Timestamp {
			return end, true
		}
		end++
		if p.Marker {
			return end, true
		}
	}
	return 0, false
}

// unpack takes the packets up to end out, and returns the picture in them, if it is one.
func (b *pictureBuilder) unpack(end uint16) (pic received, ok bool) {
	first := b.waiting[b.next]
	unpacker := b.unpacker()
	ok = b.isHead(first)
	b.gap = b.gap || !ok && len(first.Payload) > 0 // its beginning is missing
	for ; b.next != end; b.next++ {
		p := b.waiting[b.next]
		delete(b.waiting, b.next)
		if !ok || len(p.Payload) == 0 {
			continue
		}
		data, err := unpacker.Unmarshal(p.Payload)
		if err != nil {
			ok, b.gap = false, true
			continue
		}
		pic.data = append(pic.data, data...)
	}
	b.given = true
	if ok {
		pic.ts, pic.gap, pic.head = first.Timestamp, b.gap, *first
		b.gap = false
	}
	return pic, ok
}

// waitedTooLong: a later picture waits behind the gap, and the pictures are recorderVideoMaxDelay
// past the first packet there is, or the sound in the file is recorderMaxTrackLag past it. While
// nothing but the rest of the broken picture waits, there is nothing to win by giving up.
func (b *pictureBuilder) waitedTooLong(now uint32) bool {
	if b.newest-b.next >= recorderVideoMaxLate {
		return true
	}
	_, inside := b.waiting[b.next]
	oldest := b.next
	for b.waiting[oldest] == nil {
		oldest++
	}
	p := b.waiting[oldest]
	if p.Timestamp == b.newestTS && (inside || !b.isHead(p)) {
		return false
	}
	return int32(b.newestTS-p.Timestamp) > int32(recorderVideoMaxDelay/time.Millisecond)*90 ||
		int32(now-p.Timestamp) > int32(recorderMaxTrackLag/time.Millisecond)*90
}

// giveUp drops what there is in front of the gap, and goes on behind it. The rest of a broken
// picture has no beginning there. In H.264 it can have one, if only parameter sets are missing, and
// those may be known already (see h264Recording.inspect).
func (b *pictureBuilder) giveUp() {
	b.given, b.gap = true, true
	for ; b.waiting[b.next] != nil; b.next++ {
		delete(b.waiting, b.next)
	}
	for ; len(b.waiting) > 0 && b.waiting[b.next] == nil; b.next++ {
	}
}
