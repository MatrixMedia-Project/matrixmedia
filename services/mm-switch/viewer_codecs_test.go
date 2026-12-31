// SPDX-License-Identifier: Apache-2.0
//
// A browser says in its offer which video it can play. One that cannot play H.264 was refused
// with 500 when it offered two video lines, as the web viewer and the Flutter SDK do: also for
// phone broadcasts, which are VP8. Firefox is in that state right after it is installed, until
// it has fetched its H.264 part.

package main

import (
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
)

// browser is a peer connection that knows Opus and only these video formats.
func browser(t *testing.T, mimes ...string) *webrtc.PeerConnection {
	t.Helper()
	m := &webrtc.MediaEngine{}
	add := func(kind webrtc.RTPCodecType, c webrtc.RTPCodecParameters) {
		if err := m.RegisterCodec(c, kind); err != nil {
			t.Fatal(err)
		}
	}
	add(webrtc.RTPCodecTypeAudio, webrtc.RTPCodecParameters{PayloadType: 109,
		RTPCodecCapability: webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2}})
	for i, mime := range mimes {
		c := webrtc.RTPCodecCapability{MimeType: mime, ClockRate: 90000}
		if mime == webrtc.MimeTypeH264 {
			c.SDPFmtpLine = "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
		}
		add(webrtc.RTPCodecTypeVideo, webrtc.RTPCodecParameters{PayloadType: webrtc.PayloadType(120 + i), RTPCodecCapability: c})
	}
	s := rigSettings(5 * time.Second)
	pc, err := webrtc.NewAPI(webrtc.WithMediaEngine(m), webrtc.WithSettingEngine(s)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = pc.Close() })
	return pc
}

func TestAViewerGetsTheVideoItsBrowserCanPlay(t *testing.T) {
	vp8, h264 := webrtc.MimeTypeVP8, webrtc.MimeTypeH264
	for _, c := range []struct {
		name   string
		plays  []string
		lines  int
		source string // what the programme is
		video  bool   // whether its picture arrives
	}{
		{"both formats, a phone", []string{vp8, h264}, 2, vp8, true},
		{"both formats, OBS", []string{vp8, h264}, 2, h264, true},
		{"no H.264, a phone", []string{vp8}, 2, vp8, true},
		{"no H.264, OBS: at least the sound", []string{vp8}, 2, h264, false},
		{"no VP8, OBS", []string{h264}, 2, h264, true},
		{"no H.264, one line, as older apps offer", []string{vp8}, 1, vp8, true},
	} {
		t.Run(c.name, func(t *testing.T) {
			setupWHIP(t, okResolver())
			src := newTestWebRTCSource("stream-1")
			setCodec(src, c.source)
			mediaSwitch.AddSource("stream-1", src)

			pc := browser(t, c.plays...)
			for range c.lines {
				if _, err := pc.AddTransceiverFromKind(webrtc.RTPCodecTypeVideo, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionRecvonly}); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := pc.AddTransceiverFromKind(webrtc.RTPCodecTypeAudio, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionRecvonly}); err != nil {
				t.Fatal(err)
			}
			got := make(chan string, 16)
			pc.OnTrack(func(track *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
				if _, _, err := track.ReadRTP(); err == nil {
					got <- track.Codec().MimeType
				}
			})
			offer, err := pc.CreateOffer(nil)
			if err != nil {
				t.Fatal(err)
			}
			gathered := webrtc.GatheringCompletePromise(pc)
			if err := pc.SetLocalDescription(offer); err != nil {
				t.Fatal(err)
			}
			<-gathered
			body, _ := json.Marshal(map[string]any{"id": "v", "source_id": "stream-1", "offer": pc.LocalDescription()})
			rec := httptest.NewRecorder()
			handleViewerOffer(rec, httptest.NewRequest("POST", "/", strings.NewReader(string(body))))
			if rec.Code != 200 {
				t.Fatalf("the viewer is refused: %d %s", rec.Code, rec.Body)
			}
			var reply struct{ Answer webrtc.SessionDescription }
			if err := json.Unmarshal(rec.Body.Bytes(), &reply); err != nil {
				t.Fatal(err)
			}
			if err := pc.SetRemoteDescription(reply.Answer); err != nil {
				t.Fatal(err)
			}

			want := map[string]bool{webrtc.MimeTypeOpus: true}
			if c.video {
				want[c.source] = true
			}
			deadline := time.After(8 * time.Second)
			for n := 0; len(want) > 0; n++ {
				picture := makeVP8Pkt(true, uint16(n), uint32(n)*3600)
				if c.source == h264 {
					// SPS, PPS and the beginning of a full picture in one packet (STAP-A).
					picture.Payload = []byte{0x78, 0, 4, 0x67, 0x42, 0xe0, 0x1f, 0, 3, 0x68, 0xce, 0x3c, 0, 3, 0x65, 0x88, 0x84}
				}
				src.fanout("video", picture)
				src.fanout("audio", makeOpusPkt(uint16(n), uint32(n)*960))
				select {
				case mime := <-got:
					if !want[mime] && mime != webrtc.MimeTypeOpus {
						t.Fatalf("%s arrived, want only %v", mime, want)
					}
					delete(want, mime)
				case <-time.After(20 * time.Millisecond):
				case <-deadline:
					t.Fatalf("these did not arrive: %v", want)
				}
			}
		})
	}
}
