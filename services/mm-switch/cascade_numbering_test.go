// SPDX-License-Identifier: Apache-2.0

package main

// A relay's source reconnects to the origin while its viewers stay. The origin starts every
// connection with new RTP numbers, and the viewers must not notice.

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

func newTestCascadeSource(id string) *CascadeSource {
	return &CascadeSource{
		id:          id,
		subscribers: make(map[string]PacketHandler),
		stopCh:      make(chan struct{}),
		reconnectCh: make(chan struct{}, 1),
	}
}

func drainVideoPackets(v *Viewer) []*rtp.Packet {
	var out []*rtp.Packet
	for {
		select {
		case it := <-v.queue:
			if it.kind == "video" {
				out = append(out, it.pkt)
			}
		default:
			return out
		}
	}
}

func TestRelayViewersSeeOneStreamOverAReconnect(t *testing.T) {
	const second = 90000
	for _, tc := range []struct {
		name            string
		restart         uint16 // first number of the second connection
		ts              uint32 // first timestamp of the second connection
		wantGapInFrames uint32
	}{
		// 3 s without a connection: the pause is real and stays visible in the timestamps.
		{"far back", 1, 9000 + 3*second, 90},
		// Close behind the last number, where new packets look like late repairs.
		{"just behind", 40000 - 500, 9000 + 3*second, 90},
		{"ahead", 60000, 9000 + 3*second, 90},
		// The host published again meanwhile, on another timeline.
		{"new timeline", 1, 3_000_000_000, 1},
		{"older timeline", 1, 10, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			src := newTestCascadeSource("stream-r")
			v := capturingViewer(t, "relay-viewer", 700)
			attach(v, "stream-r", src)

			var first, second seqWindow
			src.ingest(&first, 1, "video", makeVP8Pkt(true, 39998, 3000))
			src.ingest(&first, 1, "video", makeVP8Pkt(false, 40000, 9000)) // 39999 is lost

			src.ingest(&second, 2, "video", makeVP8Pkt(true, tc.restart, tc.ts))
			src.ingest(&second, 2, "video", makeVP8Pkt(false, tc.restart+2, tc.ts+6000)) // loses one too
			src.ingest(&second, 2, "video", makeVP8Pkt(false, tc.restart+1, tc.ts+3000)) // and gets the repair
			// The old connection's reader may still have a packet in hand.
			src.ingest(&first, 1, "video", makeVP8Pkt(false, 40001, 12000))

			var seqs []uint16
			var ts []uint32
			for _, p := range drainVideoPackets(v) {
				seqs = append(seqs, p.SequenceNumber)
				ts = append(ts, p.Timestamp)
			}
			if want := []uint16{701, 703, 704, 706, 705}; fmt.Sprint(seqs) != fmt.Sprint(want) {
				t.Fatalf("viewer sent seqs %v, want %v", seqs, want)
			}
			if got, want := ts[2]-ts[1], tc.wantGapInFrames*3000; got != want {
				t.Errorf("timestamp step over the reconnect is %d, want %d", got, want)
			}
			if ts[3]-ts[2] != 6000 || ts[4]-ts[2] != 3000 {
				t.Errorf("timestamps %v do not keep the publisher's spacing", ts)
			}
		})
	}
}

// Before any reconnect a relay passes the origin's packets on unchanged.
func TestRelayKeepsTheNumbersOfItsFirstConnection(t *testing.T) {
	src := newTestCascadeSource("stream-r")
	var got []uint16
	src.Subscribe("s", func(_ string, p *rtp.Packet) { got = append(got, p.SequenceNumber) })
	defer src.Stop()
	var win seqWindow
	for _, seq := range []uint16{65534, 65535, 1, 0, 2} {
		src.ingest(&win, 1, "audio", makeOpusPkt(seq, uint32(seq)*960))
	}
	if want := []uint16{65534, 65535, 1, 0, 2}; fmt.Sprint(got) != fmt.Sprint(want) {
		t.Fatalf("relayed seqs %v, want %v", got, want)
	}
}

// The same with a real origin, a real relay connection and a real reconnect.
func TestRelayStreamGoesOnAfterARealReconnect(t *testing.T) {
	setSwitch(NewMediaSwitch())
	const secret, sourceID = "origin-secret", "stream-reconnect"
	prog := newTestProgrammeSource()
	mediaSwitch.AddSource(sourceID, prog)
	defer prog.Stop()
	mux := http.NewServeMux()
	mux.Handle("POST /api/viewers/offer", wrapViewerOfferAuth(secret, []string{roleServer, roleViewer}, handleViewerOffer))
	srv := httptest.NewServer(mux)
	defer srv.Close()

	token := mintCascadeTokenForTest(secret, sourceID, "relay-1", time.Now().Add(time.Hour).Unix())
	relay, err := NewCascadeSource(sourceID, srv.URL, token, "relay-1")
	if err != nil {
		t.Fatal(err)
	}
	defer relay.Stop()
	seqs := make(chan uint16, 4096)
	defer relay.Subscribe("viewer", func(kind string, p *rtp.Packet) {
		if kind == "video" {
			select {
			case seqs <- p.SequenceNumber:
			default:
			}
		}
	})()
	next := func() uint16 {
		select {
		case s := <-seqs:
			return s
		case <-time.After(10 * time.Second):
			t.Fatal("no packets from the relay")
			return 0
		}
	}
	last := next()
	for i := 0; i < 20; i++ {
		last = next()
	}
	relay.mu.RLock()
	before := relay.conns
	relay.mu.RUnlock()
	if err := relay.connect(); err != nil {
		t.Fatalf("reconnect: %v", err)
	}
	relay.mu.RLock()
	after := relay.conns
	relay.mu.RUnlock()
	if after != before+1 {
		t.Fatalf("connection number went from %d to %d", before, after)
	}
	fromSecond := func() bool {
		relay.numMu.Lock()
		defer relay.numMu.Unlock()
		return relay.numbers["video"].conn == after
	}
	for i, more := 0, 0; more < 20; i++ {
		if i == 2000 {
			t.Fatal("the second connection never carried the stream")
		}
		s := next()
		if step := int16(s - last); step < 1 || step > 50 {
			t.Fatalf("packet %d: number went from %d to %d", i, last, s)
		}
		last = s
		if fromSecond() {
			more++
		}
	}
}

// The origin closes a relay's old connection when it accepts the new one. Whenever that close
// arrives, it must not start another reconnect: each one would cause the next.
func TestTheCloseOfAReplacedConnectionStartsNoReconnect(t *testing.T) {
	oldPC, newPC := &webrtc.PeerConnection{}, &webrtc.PeerConnection{}
	offers := make(chan struct{}, 16)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		offers <- struct{}{}
		http.Error(w, "no", http.StatusServiceUnavailable)
	}))
	defer srv.Close()
	s := &CascadeSource{id: "s", originBaseURL: srv.URL, stopCh: make(chan struct{}), reconnectCh: make(chan struct{}, 1), reconnectBase: 10 * time.Millisecond}
	go s.reconnectLoop()
	defer close(s.stopCh)

	s.mu.Lock()
	s.lost, s.pc = oldPC, newPC // the old one ended a moment before it was replaced
	s.mu.Unlock()
	s.triggerReconnect()
	select {
	case <-offers:
		t.Fatal("reconnected although the current connection is fine")
	case <-time.After(500 * time.Millisecond):
	}

	s.mu.Lock()
	s.lost = newPC
	s.mu.Unlock()
	s.triggerReconnect()
	select {
	case <-offers:
	case <-time.After(10 * time.Second):
		t.Fatal("no reconnect although the current connection is gone")
	}
}
