// SPDX-License-Identifier: Apache-2.0

package main

import (
	"fmt"
	"reflect"
	"slices"
	"sort"
	"strings"
	"testing"

	"github.com/pion/interceptor"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

func mediaEngine(t testing.TB) *webrtc.MediaEngine {
	t.Helper()
	m := &webrtc.MediaEngine{}
	if err := m.RegisterDefaultCodecs(); err != nil {
		t.Fatal(err)
	}
	return m
}

// interceptorTypes lists the parts of a chain in order.
func interceptorTypes(t *testing.T, r *interceptor.Registry) []string {
	t.Helper()
	chain, err := r.Build("types")
	if err != nil {
		t.Fatal(err)
	}
	defer chain.Close()
	var out []string
	parts := reflect.ValueOf(chain).Elem().FieldByName("interceptors")
	for i := 0; i < parts.Len(); i++ {
		out = append(out, parts.Index(i).Elem().Type().String())
	}
	return out
}

// negotiated lists the feedback and header extension lines of an offer.
func negotiated(t *testing.T, m *webrtc.MediaEngine, r *interceptor.Registry) []string {
	t.Helper()
	pc, err := webrtc.NewAPI(webrtc.WithMediaEngine(m), webrtc.WithInterceptorRegistry(r)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer pc.Close()
	for _, kind := range []webrtc.RTPCodecType{webrtc.RTPCodecTypeVideo, webrtc.RTPCodecTypeAudio} {
		if _, err := pc.AddTransceiverFromKind(kind); err != nil {
			t.Fatal(err)
		}
	}
	offer, err := pc.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	var out []string
	for _, line := range strings.Split(offer.SDP, "\r\n") {
		if strings.HasPrefix(line, "a=rtcp-fb:") || strings.HasPrefix(line, "a=extmap:") {
			out = append(out, line)
		}
	}
	sort.Strings(out)
	return out
}

// newInterceptorRegistry repeats the library's default list by hand. This compares the two,
// so that an update of the library that adds something does not go unnoticed. The one
// difference is the statistics part, which nothing here reads.
func TestInterceptorsAreTheDefaultsWithoutStatistics(t *testing.T) {
	ourMedia, defaultMedia := mediaEngine(t), mediaEngine(t)
	ours, err := newInterceptorRegistry(ourMedia)
	if err != nil {
		t.Fatal(err)
	}
	defaults := &interceptor.Registry{}
	if err := webrtc.RegisterDefaultInterceptors(defaultMedia, defaults); err != nil {
		t.Fatal(err)
	}

	got := interceptorTypes(t, ours)
	if len(got) < 2 || !strings.HasPrefix(got[0], "*intervalpli.") || !strings.Contains(got[1], "resendLimit") {
		t.Fatalf("chain = %v, want the keyframe interval and the resend limit first", got)
	}
	want := slices.DeleteFunc(interceptorTypes(t, defaults), func(s string) bool { return strings.HasPrefix(s, "*stats.") })
	if fmt.Sprint(got[2:]) != fmt.Sprint(want) {
		t.Errorf("after them: %v\nwant:       %v", got[2:], want)
	}
	if a, b := negotiated(t, ourMedia, ours), negotiated(t, defaultMedia, defaults); len(a) == 0 || fmt.Sprint(a) != fmt.Sprint(b) {
		t.Errorf("negotiated: %v\nwant:       %v", a, b)
	}
}

// What one packet to one viewer costs in the chain, without encryption and the network.
func BenchmarkSendThroughInterceptors(b *testing.B) {
	registry, err := newInterceptorRegistry(mediaEngine(b))
	if err != nil {
		b.Fatal(err)
	}
	chain, err := registry.Build("bench")
	if err != nil {
		b.Fatal(err)
	}
	defer chain.Close()
	w := chain.BindLocalStream(&interceptor.StreamInfo{
		SSRC: 1, ClockRate: 90000, MimeType: webrtc.MimeTypeVP8, PayloadType: 96,
		RTCPFeedback: []interceptor.RTCPFeedback{{Type: "nack"}},
	}, interceptor.RTPWriterFunc(func(_ *rtp.Header, p []byte, _ interceptor.Attributes) (int, error) { return len(p), nil }))
	payload := make([]byte, 1200)
	b.ReportAllocs()
	for i := 0; b.Loop(); i++ {
		hdr := &rtp.Header{Version: 2, PayloadType: 96, SSRC: 1, SequenceNumber: uint16(i), Timestamp: uint32(i) * 300}
		if _, err := w.Write(hdr, payload, nil); err != nil {
			b.Fatal(err)
		}
	}
}
