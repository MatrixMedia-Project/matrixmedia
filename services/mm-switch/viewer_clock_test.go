// SPDX-License-Identifier: Apache-2.0

package main

// A host who comes back has a new timeline. It is laid after the old one for the viewers who
// stayed, and the time in between counts: without it every picture looks late by that much, and
// browsers then hold the pictures back, unevenly and for many seconds.

import (
	"testing"
	"time"
)

// around says whether step is `seconds` at `rate`, give or take what the test itself needs.
func around(step uint32, seconds float64, rate uint32) bool {
	least := uint32(seconds * float64(rate))
	return step >= least && step < least+rate/2
}

func drainTimestamps(v *Viewer) map[string][]uint32 {
	out := make(map[string][]uint32)
	for {
		select {
		case it := <-v.queue:
			out[it.kind] = append(out[it.kind], it.pkt.Timestamp)
		default:
			return out
		}
	}
}

func TestTheTimeAHostWasAwayCountsForTheViewers(t *testing.T) {
	const away = 5 * time.Second
	v := capturingViewer(t, "stays", 0)
	before := &fakeSource{typ: "webrtc"}
	attach(v, "stream-a", before)
	before.emit("video", makeVP8Pkt(true, 1, 3000))
	before.emit("audio", makeOpusPkt(1, 960))
	v.videoVP8.last.at = v.videoVP8.last.at.Add(-away)
	v.audioLast.at = v.audioLast.at.Add(-away)

	after := &fakeSource{typ: "webrtc"}
	attach(v, "stream-a", after)
	after.emit("video", makeVP8Pkt(true, 700, 0xF0000000))
	after.emit("audio", makeOpusPkt(700, 0xE0000000))
	after.emit("video", makeVP8Pkt(false, 701, 0xF0000000+3000))
	after.emit("audio", makeOpusPkt(701, 0xE0000000+960))

	got := drainTimestamps(v)
	if len(got["video"]) != 3 || len(got["audio"]) != 3 {
		t.Fatalf("sent %v, want three packets of each", got)
	}
	if step := got["video"][1] - got["video"][0]; !around(step, away.Seconds(), 90000) {
		t.Errorf("the picture goes on %d ticks later, want about %d", step, 5*90000)
	}
	if step := got["audio"][1] - got["audio"][0]; !around(step, away.Seconds(), 48000) {
		t.Errorf("the sound goes on %d ticks later, want about %d", step, 5*48000)
	}
	// From there on the host's own steps.
	if a, b := got["video"][2]-got["video"][1], got["audio"][2]-got["audio"][1]; a != 3000 || b != 960 {
		t.Errorf("steps of %d and %d after that, want 3000 and 960", a, b)
	}
}

func TestTheTimeAHostWasAwayCountsOnARelay(t *testing.T) {
	n := &trackNumbers{clockRate: 90000, frame: vp8FrameTicks}
	first := makeVP8Pkt(true, 5, 9000)
	n.apply(1, first)
	n.last.at = n.last.at.Add(-7 * time.Second)
	again := makeVP8Pkt(true, 1, 3_000_000_000)
	n.apply(2, again)
	if step := again.Timestamp - first.Timestamp; !around(step, 7, 90000) {
		t.Errorf("the picture goes on %d ticks later, want about %d", step, 7*90000)
	}
}

func TestWhereAnotherSourceGoesOn(t *testing.T) {
	if (&lastSent{}).isSet() {
		t.Error("nothing was sent yet")
	}
	for name, tc := range map[string]struct {
		ago  time.Duration
		want float64 // seconds
	}{
		"at once: one picture later": {0, 1.0 / 30},
		"after a pause":              {20 * time.Minute, 1200},
		"after a night":              {9 * time.Hour, 1.0 / 30},
	} {
		// Near the end of the range: it runs over, as RTP does.
		l := lastSent{ts: 0xFFFFFF00, at: time.Now().Add(-tc.ago)}
		if step := l.next(90000, vp8FrameTicks) - l.ts; !around(step, tc.want, 90000) {
			t.Errorf("%s: %d ticks", name, step)
		}
	}

	// A late packet of the same source is no news.
	l := lastSent{}
	l.advance(9000, true)
	at := l.at
	l.advance(6000, true)
	if l.ts != 9000 || l.at != at {
		t.Errorf("a late packet moved it to %d", l.ts)
	}
}
