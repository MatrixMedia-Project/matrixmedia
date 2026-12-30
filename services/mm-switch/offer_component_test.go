// SPDX-License-Identifier: Apache-2.0

package main

import (
	"fmt"
	"net"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
)

// Firefox offers two ICE components for each media section: 1 for media and 2 for RTCP.
// With rtcp-mux, which the switch always answers, nothing is ever read from component 2,
// but Firefox still answers connectivity checks on it. pion does not look at the component.
// When a network gave the switch a direct way to component 2 (a VPN, 2026-12-30), it chose
// that way and sent its DTLS hello there for ever: a page without picture and sound.

// clientSocket is one address of a client. seen is closed when the switch sends to it.
func clientSocket(t *testing.T) (port int, seen <-chan struct{}) {
	t.Helper()
	conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	got := make(chan struct{})
	go func() {
		buf := make([]byte, 1500)
		if _, _, err := conn.ReadFromUDP(buf); err == nil {
			close(got)
		}
	}()
	return conn.LocalAddr().(*net.UDPAddr).Port, got
}

// offerWithTwoComponents is an offer of a client whose only addresses are the two ports,
// written as Firefox writes them.
func offerWithTwoComponents(t *testing.T, media, rtcp int) webrtc.SessionDescription {
	t.Helper()
	pc, err := createPeerConnection()
	if err != nil {
		t.Fatalf("createPeerConnection: %v", err)
	}
	t.Cleanup(func() { _ = pc.Close() })
	for _, kind := range []webrtc.RTPCodecType{webrtc.RTPCodecTypeAudio, webrtc.RTPCodecTypeVideo} {
		if _, err := pc.AddTransceiverFromKind(kind); err != nil {
			t.Fatalf("transceiver: %v", err)
		}
	}
	offer, err := pc.CreateOffer(nil)
	if err != nil {
		t.Fatalf("offer: %v", err)
	}
	// Needed for the ICE credentials; its own candidates are not in this copy of the offer.
	if err := pc.SetLocalDescription(offer); err != nil {
		t.Fatalf("local description: %v", err)
	}
	lines := fmt.Sprintf("a=candidate:0 1 UDP 2122252543 127.0.0.1 %d typ host\r\n"+
		"a=candidate:0 2 UDP 2122252542 127.0.0.1 %d typ host\r\n", media, rtcp)
	at := strings.Index(offer.SDP, "m=video")
	if at < 0 {
		t.Fatalf("no video section in the offer:\n%s", offer.SDP)
	}
	offer.SDP = offer.SDP[:at] + lines + offer.SDP[at:] + lines
	return offer
}

func TestTheSwitchNeverSendsToTheRTCPComponentOfAClient(t *testing.T) {
	entries := map[string]func(t *testing.T, offer webrtc.SessionDescription) int{
		"viewer": func(t *testing.T, offer webrtc.SessionDescription) int {
			return postOffer(t, handleViewerOffer, "/api/viewers/offer",
				map[string]any{"id": "two-components", "offer": offer})
		},
		"app that broadcasts": func(t *testing.T, offer webrtc.SessionDescription) int {
			return postOffer(t, handlePublishOffer, "/api/sources/publish/offer",
				map[string]any{"id": "two-components", "offer": offer})
		},
		"encoder over WHIP": func(t *testing.T, offer webrtc.SessionDescription) int {
			setupWHIP(t, okResolver())
			if code := whipPost(t, whipMux(), "/whip", "mm_live_test", offer.SDP).Code; code != http.StatusCreated {
				return code
			}
			return http.StatusOK
		},
	}
	for name, post := range entries {
		t.Run(name, func(t *testing.T) {
			setSwitch(NewMediaSwitch())
			media, mediaSeen := clientSocket(t)
			rtcp, rtcpSeen := clientSocket(t)

			if code := post(t, offerWithTwoComponents(t, media, rtcp)); code != http.StatusOK {
				t.Fatalf("offer answered with %d", code)
			}

			select {
			case <-mediaSeen:
			case <-time.After(5 * time.Second):
				t.Fatal("the switch never checked component 1, so this test sees nothing")
			}
			select {
			case <-rtcpSeen:
				t.Fatal("the switch sent to component 2, which the client does not use")
			case <-time.After(500 * time.Millisecond):
			}
		})
	}
}
