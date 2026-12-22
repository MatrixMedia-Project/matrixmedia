// SPDX-License-Identifier: Apache-2.0

package main

// A viewer can join before its programme's source exists: a stream from OBS is announced
// when its key is checked, a moment before the video is there.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
)

// joinByOffer joins as a viewer through the real route and returns the status and a
// channel with the mime type of every video track that packets arrive on.
func joinByOffer(t *testing.T, viewerID, sourceID string) (int, chan string) {
	t.Helper()
	pc := mustPC(t, rigSettings(5*time.Second))
	t.Cleanup(func() { _ = pc.Close() })
	video := make(chan string, 8)
	pc.OnTrack(func(track *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		if track.Kind() == webrtc.RTPCodecTypeVideo {
			video <- track.Codec().MimeType
		}
	})
	// Two video lines, one for each codec the switch may send, and audio.
	for _, kind := range []webrtc.RTPCodecType{webrtc.RTPCodecTypeVideo, webrtc.RTPCodecTypeVideo, webrtc.RTPCodecTypeAudio} {
		if _, err := pc.AddTransceiverFromKind(kind,
			webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionRecvonly}); err != nil {
			t.Fatal(err)
		}
	}
	offer, err := pc.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	gathered := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(offer); err != nil {
		t.Fatal(err)
	}
	<-gathered
	body, _ := json.Marshal(map[string]any{"id": viewerID, "source_id": sourceID, "offer": pc.LocalDescription()})
	rec := httptest.NewRecorder()
	handleViewerOffer(rec, httptest.NewRequest("POST", "/api/viewers/offer", bytes.NewReader(body)))
	if rec.Code != http.StatusOK {
		return rec.Code, video
	}
	var reply struct {
		Answer webrtc.SessionDescription `json:"answer"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &reply); err != nil {
		t.Fatal(err)
	}
	if err := pc.SetRemoteDescription(reply.Answer); err != nil {
		t.Fatal(err)
	}
	return rec.Code, video
}

func viewerByID(ms *MediaSwitch, id string) *Viewer {
	ms.mu.RLock()
	defer ms.mu.RUnlock()
	return ms.viewers[id]
}

func TestAViewerWhoJoinsBeforeTheStreamGetsItsPicture(t *testing.T) {
	for _, codec := range []string{webrtc.MimeTypeVP8, webrtc.MimeTypeH264} {
		t.Run(codec, func(t *testing.T) {
			setupWHIP(t, okResolver())
			code, video := joinByOffer(t, "viewer-early--ann", goodResolve)
			if code != http.StatusOK {
				t.Fatalf("offer status = %d, want 200", code)
			}
			waitUntil(t, 5*time.Second, "the viewer connects", func() bool {
				return viewerByID(mediaSwitch, "viewer-early--ann").IsConnected()
			})
			if n := len(mediaSwitch.ListSources()); n != 0 {
				t.Fatalf("a waiting viewer made %d source(s) appear", n)
			}
			if got := viewerByID(mediaSwitch, "viewer-early--ann").ProgrammeSourceID(); got != "" {
				t.Fatalf("a waiting viewer is billed to %q", got)
			}

			if rec := whipPost(t, whipMux(), "/whip", "secret-key", validOfferSDP(t)); rec.Code != http.StatusCreated {
				t.Fatalf("publish: %d", rec.Code)
			}
			src := mediaSwitch.GetSource(goodResolve).(*WebRTCSource)
			waitUntil(t, 5*time.Second, "the viewer is subscribed", func() bool {
				src.mu.RLock()
				defer src.mu.RUnlock()
				return len(src.subscribers) == 1
			})

			// The track, and with it the codec, comes after the viewer.
			setCodec(src, codec)
			stop := time.After(10 * time.Second)
			var win seqWindow
			for seq := uint16(1); ; seq++ {
				if codec == webrtc.MimeTypeH264 {
					src.ingest(&win, "video", makeH264Pkt(seq, uint32(seq)*3000, stap(h264SPS, h264PPS, h264IDR)...))
				} else {
					src.ingest(&win, "video", makeVP8Pkt(true, seq, uint32(seq)*3000))
				}
				select {
				case got := <-video:
					if got != codec {
						t.Fatalf("video arrived on the %s track, want %s", got, codec)
					}
					return
				case <-stop:
					t.Fatal("no picture")
				case <-time.After(20 * time.Millisecond):
				}
			}
		})
	}
}

// waitingViewer registers a viewer that waits for id.
func waitingViewer(t *testing.T, ms *MediaSwitch, viewerID, id string) *Viewer {
	t.Helper()
	v, err := NewViewer(viewerID, mustPC(t, rigSettings(5*time.Second)), ms)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(v.Close)
	ms.AddViewer(viewerID, v)
	if err := ms.SwitchViewerOrWait(viewerID, id); err != nil {
		t.Fatalf("SwitchViewerOrWait: %v", err)
	}
	return v
}

func TestEveryWayASourceAppearsAttachesItsWaitingViewers(t *testing.T) {
	for name, add := range map[string]func(*MediaSwitch, *WebRTCSource){
		"AddSource":         func(ms *MediaSwitch, s *WebRTCSource) { ms.AddSource("stream-w", s) },
		"AddSourceIfAbsent": func(ms *MediaSwitch, s *WebRTCSource) { ms.AddSourceIfAbsent("stream-w", s) },
		"ReplaceProgramme":  func(ms *MediaSwitch, s *WebRTCSource) { ms.ReplaceProgramme("stream-w", s) },
	} {
		t.Run(name, func(t *testing.T) {
			ms := NewMediaSwitch()
			v := waitingViewer(t, ms, "v1", "stream-w")
			other := waitingViewer(t, ms, "v2", "stream-other")
			add(ms, newTestWebRTCSource("stream-w"))
			if got := v.CurrentSourceID(); got != "stream-w" {
				t.Errorf("waiting viewer is on %q", got)
			}
			if got := other.CurrentSourceID(); got != "" {
				t.Errorf("a viewer that waits for another stream is on %q", got)
			}
		})
	}
}

func TestAViewerStopsWaitingWhenItMovesOn(t *testing.T) {
	for name, leave := range map[string]func(*MediaSwitch, *Viewer){
		"switched to an ad": func(ms *MediaSwitch, v *Viewer) {
			if err := ms.SwitchViewer(v.id, "ad--ann-1"); err != nil {
				t.Fatal(err)
			}
		},
		"detached": func(_ *MediaSwitch, v *Viewer) { v.DetachSource() },
		"closed":   func(_ *MediaSwitch, v *Viewer) { v.Close() },
	} {
		t.Run(name, func(t *testing.T) {
			ms := NewMediaSwitch()
			ms.AddSource("ad--ann-1", &fakeSource{typ: "file"})
			v := waitingViewer(t, ms, "v1", "stream-w")
			leave(ms, v)
			before := v.CurrentSourceID()
			ms.AddSource("stream-w", newTestWebRTCSource("stream-w"))
			if got := v.CurrentSourceID(); got != before {
				t.Fatalf("viewer was pulled from %q to %q", before, got)
			}
		})
	}
}

// Only a programme is waited for, and the switch route still reports a missing source.
func TestOnlyProgrammesAreWaitedFor(t *testing.T) {
	ms := NewMediaSwitch()
	v := waitingViewer(t, ms, "v1", "stream-w")
	if err := ms.SwitchViewerOrWait("v1", "ad--ann-1"); err == nil {
		t.Error("waiting for an ad was accepted")
	}
	if err := ms.SwitchViewer("v1", "stream-x"); err == nil {
		t.Error("SwitchViewer to a missing source reported success")
	}
	ms.AddSource("ad--ann-1", &fakeSource{typ: "file"})
	ms.AddSource("stream-x", newTestWebRTCSource("stream-x"))
	if got := v.CurrentSourceID(); got != "" {
		t.Fatalf("viewer was attached to %q", got)
	}
	if err := ms.SwitchViewerOrWait("nobody", "stream-w"); err == nil {
		t.Error("an unknown viewer was accepted")
	}
}

// The viewer and the source arrive at the same moment, in any order.
func TestAViewerNeverMissesASourceThatArrivesWithIt(t *testing.T) {
	ms := NewMediaSwitch()
	v, err := NewViewer("v1", mustPC(t, rigSettings(5*time.Second)), ms)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(v.Close)
	ms.AddViewer("v1", v)
	for i := 0; i < 500; i++ {
		id := fmt.Sprintf("stream-%d", i)
		var wg sync.WaitGroup
		wg.Add(2)
		go func() { defer wg.Done(); _ = ms.SwitchViewerOrWait("v1", id) }()
		go func() { defer wg.Done(); ms.AddSource(id, &fakeSource{typ: "webrtc"}) }()
		wg.Wait()
		if got := v.CurrentSourceID(); got != id {
			t.Fatalf("round %d: viewer is on %q", i, got)
		}
	}
}

// ── codec known only with the first packet ──────────────────────────────────────────────

func TestTheTrackIsChosenWhenVideoArrives(t *testing.T) {
	v := capturingViewer(t, "late-codec", 0)
	src := newTestWebRTCSource("stream-late")
	attach(v, "stream-late", src)
	setCodec(src, webrtc.MimeTypeH264)
	var win seqWindow
	src.ingest(&win, "video", makeH264Pkt(1, 3000, stap(h264SPS, h264PPS, h264IDR)...))
	got := drainVideo(v)
	if len(got) != 2 { // parameter sets and the picture
		t.Fatalf("forwarded %d packets, want 2", len(got))
	}
	for _, p := range got {
		if p.codec != VideoCodecH264 {
			t.Fatalf("packet went to the %q track", p.codec)
		}
	}
}

func TestTheAppHearsTheCodecOnceItIsKnown(t *testing.T) {
	ms := NewMediaSwitch()
	ms.AddSource("ad", &fakeSource{typ: "webrtc"}) // VP8
	h264, vp8 := newTestWebRTCSource("stream-h"), newTestWebRTCSource("stream-v")
	ms.AddSource("stream-h", h264)
	ms.AddSource("stream-v", vp8)
	app := connectViewerApp(t, ms, "viewer-late--ann", true)
	silent := func(when string) {
		t.Helper()
		select {
		case raw := <-app.messages:
			t.Fatalf("%s the switch sent %q, want silence", when, raw)
		case <-time.After(200 * time.Millisecond):
		}
	}
	var win1, win2 seqWindow

	watch(t, ms, app, "ad")
	watch(t, ms, app, "stream-h")
	silent("before the codec is known")
	setCodec(h264, webrtc.MimeTypeH264)
	h264.ingest(&win1, "video", makeH264Pkt(1, 3000, stap(h264SPS, h264PPS, h264IDR)...))
	expectCodec(t, app, VideoCodecH264)
	h264.ingest(&win1, "video", makeH264Pkt(2, 6000, stap(h264SPS, h264PPS, h264IDR)...))
	silent("for the second packet")

	watch(t, ms, app, "ad")
	expectCodec(t, app, VideoCodecVP8)
	watch(t, ms, app, "stream-v")
	setCodec(vp8, webrtc.MimeTypeVP8)
	vp8.ingest(&win2, "video", makeVP8Pkt(true, 1, 3000))
	silent("for the same codec")
}

// The handler asks for the codec while the source's lock is held for reading, so the
// question must not take that lock: with a writer waiting, that would block for ever.
func TestAskingForTheCodecTakesNoLock(t *testing.T) {
	for _, src := range []interface {
		VideoCoded
		sync.Locker
	}{
		lockedWebRTC{newTestWebRTCSource("s")},
		lockedCascade{newTestCascadeSource("s")},
		lockedLiveKit{&LiveKitSource{}},
	} {
		src.Lock()
		done := make(chan struct{})
		go func() { src.VideoCodec(); close(done) }()
		select {
		case <-done:
		case <-time.After(time.Second):
			t.Errorf("%s: VideoCodec waits for the source's lock", strings.TrimPrefix(fmt.Sprintf("%T", src), "main."))
		}
		src.Unlock()
	}
}

type lockedWebRTC struct{ *WebRTCSource }
type lockedCascade struct{ *CascadeSource }
type lockedLiveKit struct{ *LiveKitSource }

func (l lockedWebRTC) Lock()    { l.mu.Lock() }
func (l lockedWebRTC) Unlock()  { l.mu.Unlock() }
func (l lockedCascade) Lock()   { l.mu.Lock() }
func (l lockedCascade) Unlock() { l.mu.Unlock() }
func (l lockedLiveKit) Lock()   { l.mu.Lock() }
func (l lockedLiveKit) Unlock() { l.mu.Unlock() }
