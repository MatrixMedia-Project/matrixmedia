package main

import (
	"encoding/json"
	"fmt"
	"log"
	"os"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

// Viewer represents a consumer's WebRTC connection.
// Uses TrackLocalStaticRTP — forwards ORIGINAL RTP packets from the source
// untouched. Per-viewer sequence number rewriting only. Pion handles SSRC and
// PayloadType automatically. The publisher's PictureID, marker bits, etc. are
// preserved exactly as the encoder produced them.
//
// Video is dual-track: one RTP stream per negotiated codec (VP8 and H264).
// Packets are routed to the track matching their source's codec, each with
// its own sequence/timestamp continuity, so an ad-to-live handoff across
// codecs never punches gaps into the other track — and the keyframe that
// starts decoding is detected per codec (a VP8 bit-test false-positives on
// H264 and used to "start video" on garbage).
type videoOut struct {
	track  *webrtc.TrackLocalStaticRTP
	sender *webrtc.RTPSender
	seq    uint16
	last   lastSent
}

type Viewer struct {
	id         string
	pc         *webrtc.PeerConnection
	videoVP8   videoOut
	videoH264  videoOut
	audioTrack *webrtc.TrackLocalStaticRTP

	mu            sync.RWMutex
	currentSource string
	unsubscribe   func() // takes the SOURCE's lock: call it only with mu released (see Close)
	// Video codec of the currently active source's track. The control
	// channel is told only when it CHANGES: a steady VP8 programme sends
	// nothing, exactly like before multicodec existed.
	activeVideoCodec string
	connected        bool
	closed           bool
	videoPkts        int64
	audioPkts        int64
	audioSeq         uint16

	// Continuous timeline across source switches (audio; video keeps one per codec above)
	audioLast lastSent

	// The programme this viewer waits for: it had no source when the viewer joined (see
	// MediaSwitch.SwitchViewerOrWait). Guarded by mu; cleared when the viewer moves on.
	wantedSource string

	pendingSourceID string
	pendingSource   Source

	// Bumped by everything that takes or clears `unsubscribe` (SwitchTo, DetachSource, an
	// activation claiming the pending source). activateSource subscribes with mu released,
	// and only a generation unchanged since its claim lets it store the result: otherwise
	// the viewer has moved on, and storing would overwrite the newer unsubscribe and leak
	// that subscription.
	sourceGen uint64

	// ── Egress metering (FR-302a/b) ──────────────────────────────────────────
	//
	// Counted per viewer with an atomic add, and aggregated by source only when
	// someone reads. A shared map keyed by source would need a lock or a hash on
	// the packet path, which is the one place in this file that must stay cheap.
	egressBytes atomic.Int64
	// The PROGRAMME this viewer's bytes are billed to, which is not always the
	// source currently being sent. During an ad break `currentSource` is `ad-…`,
	// whose id names the viewer and not the broadcast — so billing that source
	// would produce bytes attributable to nobody. This holds the last `stream-…`
	// source instead, so an ad break bills the broadcast it interrupted.
	billingSource string

	// Async delivery (MM_SWITCH_ASYNC_VIEWERS=true). See asyncViewersEnabled.
	async      bool
	queue      chan viewerItem
	stop       chan struct{}
	writerDone chan struct{}
	dropped    atomic.Int64

	// The switch this viewer belongs to, captured at construction.
	//
	// The auto-cleanup callback below used to read the package-level `mediaSwitch`
	// global from a PeerConnection callback goroutine — a goroutine pion spawns during
	// pc.Close(). That is a genuine data race (the race detector flags it), and it is
	// only latent in production because main() happens to assign the global once before
	// serving. Holding the reference removes the global read entirely.
	sw *MediaSwitch

	// The source this viewer is subscribed to, for forwarding the phone's keyframe
	// requests (PLI/FIR) to the publisher, and when the last one went (rate limit).
	// Guarded by mu.
	activeSource        Source
	lastKeyframeRequest time.Time

	// The app's "mm-control" data channel, nil for app builds that do not open one.
	// Guarded by mu.
	control *webrtc.DataChannel
}

// controlChannelLabel is the data channel a viewer app opens, before its offer, so the
// switch can tell it at once what WebRTC itself reports late or not at all. Today that is
// one message: {"type":"ended","source":"stream-…"} when the broadcast it is watching
// ends. A libwebrtc client keeps connectionState "connected" after the switch closes its
// PeerConnection (a remote DTLS close counts as connected, per spec) and only reaches
// "disconnected" ~7 s and "failed" ~17 s later (measured 2026-10-08), so hanging up alone
// is no faster than the apps' 15 s poll; the data channel message arrives at once.
const controlChannelLabel = "mm-control"

// viewerEndedGrace is how long the switch waits after sending "ended" before it hangs up,
// so SCTP can deliver the message first. A var so tests can shorten it.
var viewerEndedGrace = 250 * time.Millisecond

// Viewer delivery mode.
//
// The source fans a packet out to every subscriber INLINE, on the goroutine reading the
// publisher's track, while holding the source's read lock. Each viewer's handler ends in
// `track.WriteRTP`, which can block when that viewer's transport is congested. One
// viewer on a bad network therefore stalls the fan-out for EVERY viewer — and for the
// recorder, which subscribes through the same path. The recorder already escaped this
// with a bounded async queue (MM_SWITCH_RECORDER_ISOLATION); this gives viewers the same
// treatment.
//
// Default OFF: this changes the delivery path for live media, and the synchronous path is
// what production has been running. Flip the flag to opt in.
const asyncViewersEnv = "MM_SWITCH_ASYNC_VIEWERS"

func asyncViewersEnabled() bool {
	v := os.Getenv(asyncViewersEnv)
	return v == "true" || v == "1"
}

const (
	// viewerQueueSize bounds a viewer's pending-write queue. ~512 RTP packets is on the
	// order of half a second of VP8+Opus — enough to absorb a brief network hiccup,
	// small enough that a permanently-wedged viewer costs bounded memory rather than
	// unbounded.
	viewerQueueSize = 512
	// viewerDrainTimeout bounds how long Close waits for the writer goroutine. A viewer
	// whose transport is wedged must not hang the caller (which may be the switch's own
	// lock-holding removal path).
	viewerDrainTimeout = 2 * time.Second
)

// viewerItem is one already-rewritten packet awaiting a WriteRTP.
// codec is the video codec it was routed for (""/VP8/H264; audio ignores it).
type viewerItem struct {
	kind  string
	codec string
	pkt   *rtp.Packet
}

func NewViewer(id string, pc *webrtc.PeerConnection, sw *MediaSwitch) (*Viewer, error) {
	newVideoTrack := func(mime, msid string) (*webrtc.TrackLocalStaticRTP, error) {
		return webrtc.NewTrackLocalStaticRTP(
			webrtc.RTPCodecCapability{MimeType: mime},
			"video", msid,
		)
	}
	vp8Track, err := newVideoTrack(webrtc.MimeTypeVP8, "mm-video-vp8")
	if err != nil {
		return nil, err
	}
	h264Track, err := newVideoTrack(webrtc.MimeTypeH264, "mm-video-h264")
	if err != nil {
		return nil, err
	}

	audioTrack, err := webrtc.NewTrackLocalStaticRTP(
		webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus},
		"audio", "mm-switch",
	)
	if err != nil {
		return nil, err
	}

	vp8Sender, err := pc.AddTrack(vp8Track)
	if err != nil {
		return nil, err
	}
	h264Sender, err := pc.AddTrack(h264Track)
	if err != nil {
		return nil, err
	}
	audioSender, err := pc.AddTrack(audioTrack)
	if err != nil {
		return nil, err
	}

	v := &Viewer{
		id:         id,
		pc:         pc,
		videoVP8:   videoOut{track: vp8Track, sender: vp8Sender},
		videoH264:  videoOut{track: h264Track, sender: h264Sender},
		audioTrack: audioTrack,
		sw:         sw,
		async:      asyncViewersEnabled(),
	}
	if v.async {
		v.queue = make(chan viewerItem, viewerQueueSize)
		v.stop = make(chan struct{})
		v.writerDone = make(chan struct{})
		go v.writeLoop()
	}
	go v.readRTCP(v.videoVP8.sender)
	go v.readRTCP(v.videoH264.sender)
	go v.readRTCP(audioSender)
	pc.OnDataChannel(func(dc *webrtc.DataChannel) {
		if dc.Label() != controlChannelLabel {
			return
		}
		v.mu.Lock()
		v.control = dc
		v.mu.Unlock()
		// A viewer that joins a held programme hears about it as soon as it can listen.
		dc.OnOpen(v.tellHoldIfHeld)
	})

	pc.OnConnectionStateChange(func(state webrtc.PeerConnectionState) {
		v.mu.Lock()
		v.connected = state == webrtc.PeerConnectionStateConnected
		pendingID := v.pendingSourceID
		pendingSrc := v.pendingSource
		v.mu.Unlock()

		log.Printf("[viewer:%s] connection: %s", id, state)

		if state == webrtc.PeerConnectionStateConnected && pendingSrc != nil {
			log.Printf("[viewer:%s] connected — activating source %s", id, pendingID)
			v.activateSource(pendingID, pendingSrc)
		}

		// Auto-cleanup: remove from MediaSwitch so UDP ports release immediately.
		// Uses the captured `v.sw`, never the global — see the field comment.
		if state == webrtc.PeerConnectionStateFailed ||
			state == webrtc.PeerConnectionStateClosed ||
			state == webrtc.PeerConnectionStateDisconnected {
			if v.sw != nil {
				// RemoveViewerIf, not RemoveViewer: a stale viewer's PeerConnection can
				// report Closed long after a NEW viewer has taken over the same id, and
				// removing by id alone would close the live one.
				go v.sw.RemoveViewerIf(id, v)
			}
		}
	})

	return v, nil
}

// SwitchTo changes the source.
func (v *Viewer) SwitchTo(sourceID string, src Source) {
	v.switchTo(sourceID, src, nil)
}

// waitFor makes the viewer wait for a programme that has no source yet.
func (v *Viewer) waitFor(sourceID string) {
	v.mu.Lock()
	defer v.mu.Unlock()
	if !v.closed {
		v.wantedSource = sourceID
	}
}

// switchToIfWaiting is SwitchTo for a viewer that waits for sourceID; it reports whether
// it did.
func (v *Viewer) switchToIfWaiting(sourceID string, src Source) bool {
	return v.switchTo(sourceID, src, func() bool { return v.wantedSource == sourceID })
}

// switchToIfOn is SwitchTo for a source replaced under the same id: it moves the viewer
// only if its current source is still sourceID. A viewer that went on to an ad since the
// caller looked stays on its ad.
func (v *Viewer) switchToIfOn(sourceID string, src Source) {
	v.switchTo(sourceID, src, func() bool { return v.currentSource == sourceID })
}

// switchTo switches unless onlyIf, called under v.mu, says no; it reports whether it did.
func (v *Viewer) switchTo(sourceID string, src Source, onlyIf func() bool) bool {
	v.mu.Lock()
	if v.closed || (onlyIf != nil && !onlyIf()) {
		v.mu.Unlock()
		return false
	}
	v.wantedSource = ""
	unsub := v.unsubscribe
	v.unsubscribe = nil
	v.sourceGen++
	v.currentSource = sourceID
	// Ad sources are `ad-{user}-{ts}` — the id names the viewer, not the broadcast —
	// so bytes sent during a break must still be billed to the programme the break
	// interrupted. Only a programme source moves the billing attribution.
	if isProgrammeSourceID(sourceID) {
		v.billingSource = sourceID
	}
	v.pendingSourceID = sourceID
	v.pendingSource = src
	v.mu.Unlock()

	// Before the activation below, so no packet from the old source can reach this viewer
	// after the new one starts.
	if unsub != nil {
		unsub()
	}

	go func() {
		for i := 0; i < 50; i++ {
			v.mu.RLock()
			connected := v.connected
			v.mu.RUnlock()
			if connected {
				v.activateSource(sourceID, src)
				return
			}
			time.Sleep(100 * time.Millisecond)
		}
		log.Printf("[viewer:%s] timeout waiting for connection", v.id)
		v.activateSource(sourceID, src)
	}()
	return true
}

// activateSource subscribes to source and forwards original RTP packets.
// Per-source timestamp rewriting maintains continuous viewer-side timeline,
// so the browser jitter buffer doesn't freeze on source switch.
// Skips video deltas until first live keyframe → decoder gets correct reference.
// Sends repeated PLI to handle UDP loss.
func (v *Viewer) activateSource(sourceID string, src Source) {
	v.mu.Lock()
	if v.pendingSource != src {
		v.mu.Unlock()
		return
	}
	v.pendingSource = nil
	v.pendingSourceID = ""
	prevUnsub := v.unsubscribe
	v.unsubscribe = nil
	v.sourceGen++
	gen := v.sourceGen
	v.mu.Unlock()

	if prevUnsub != nil {
		prevUnsub()
	}

	// Closure-local: per-source state, recreated on every switch.
	// The codec is the source's, fixed for the life of this subscription:
	// it picks the outgoing track, so a VP8 ad handing off to an H264 live
	// stream (or the reverse) never feeds one codec's bytes to the other
	// track's decoder. A source whose video track has not arrived does not
	// know it yet ("" here); then the first video packet decides.
	var codec string
	var out *videoOut
	if videoCodecKnown(src) {
		codec = SourceVideoCodec(src)
		out = v.videoOutFor(codec)
	}
	codecAtStart := codec // the handler below owns codec from here on
	waitingForKeyframe := true
	var videoTSOffset, audioTSOffset uint32
	var videoOffsetReady, audioOffsetReady bool
	preserveSeq := preservesPublisherSequence(src)
	var videoSeqMap, audioSeqMap seqMap
	// H264 late-joiner params: cached SPS/PPS, written ahead of the first
	// IDR — a fresh decoder has nothing to decode with otherwise.
	var cachedSPS, cachedPPS []byte
	paramsPending, paramsSent := false, false
	var lastKeyframeReq time.Time

	// Do NOT hold v.mu during Subscribe. FileSource.Subscribe delivers
	// cached keyframe packets inline through the handler, and the handler
	// needs v.mu → holding both = deadlock.
	unsub := src.Subscribe(v.id, func(kind string, pkt *rtp.Packet) {
		switch kind {
		case "video":
			if codec == "" {
				codec = SourceVideoCodec(src)
				out = v.videoOutFor(codec)
				v.mu.Lock()
				changedOn := v.setVideoCodec(gen, codec)
				v.mu.Unlock()
				if changedOn != nil {
					go v.sendCodec(changedOn, codec) // not on the packet path
				}
			}
			if waitingForKeyframe {
				if codec == VideoCodecH264 {
					if sps, pps := ExtractH264ParamSet(pkt.Payload); sps != nil || pps != nil {
						if sps != nil {
							cachedSPS = sps
						}
						if pps != nil {
							cachedPPS = pps
						}
					}
					if !IsH264Keyframe(pkt.Payload) {
						return // skip — decoder needs keyframe first
					}
					if !paramsSent {
						if len(cachedSPS) == 0 || len(cachedPPS) == 0 {
							// An IDR with no params yet (publisher restarted
							// mid-GOP?): starting now means undecodable
							// output — ask for a fresh keyframe instead.
							if time.Since(lastKeyframeReq) > 2*time.Second {
								lastKeyframeReq = time.Now()
								src.RequestKeyframe()
							}
							return
						}
						paramsPending = true
					}
					waitingForKeyframe = false
					log.Printf("[viewer:%s] live H264 keyframe (seq=%d, ts=%d), starting video",
						v.id, pkt.SequenceNumber, pkt.Timestamp)
				} else {
					if !IsVP8Keyframe(pkt.Payload) {
						return // skip — decoder needs keyframe first
					}
					waitingForKeyframe = false
					log.Printf("[viewer:%s] live keyframe (seq=%d, ts=%d), starting video",
						v.id, pkt.SequenceNumber, pkt.Timestamp)
				}
			}

			// Calculate per-source timestamp offset on first packet from this source.
			// This bridges the timestamp gap between sources so the viewer sees a
			// continuous timeline (no jitter buffer freeze on switch).
			// Offsets and sequence state live on the codec's own track: the two
			// tracks are independent RTP streams and must not punch gaps into
			// each other when the source switches codecs.
			v.mu.Lock()
			if !videoOffsetReady {
				if out.last.isSet() {
					videoTSOffset = out.last.next(90000, vp8FrameTicks) - pkt.Header.Timestamp
				}
				videoOffsetReady = true
			}
			if paramsPending {
				// Reserve the next number for the param-sets packet first, so
				// the mapping below continues right after it: param, IDR, …
				paramsPending = false
				paramsSent = true
				out.seq++
				paramPkt := &rtp.Packet{
					Header: rtp.Header{
						Version:        2,
						PayloadType:    pkt.Header.PayloadType,
						SequenceNumber: out.seq,
						Timestamp:      pkt.Header.Timestamp + videoTSOffset,
						SSRC:           pkt.Header.SSRC,
					},
					Payload: BuildH264ParamSetsPacket(cachedSPS, cachedPPS),
				}
				v.mu.Unlock()
				v.deliver("video", codec, paramPkt)
				v.mu.Lock()
			}
			seq, ok := videoSeqMap.next(&out.seq, pkt.SequenceNumber, preserveSeq)
			if !ok {
				v.mu.Unlock()
				return
			}
			v.videoPkts++
			v.mu.Unlock()

			clone := pkt.Clone()
			clone.Header.SequenceNumber = seq
			clone.Header.Timestamp = pkt.Header.Timestamp + videoTSOffset

			v.mu.Lock()
			out.last.advance(clone.Header.Timestamp, preserveSeq)
			v.mu.Unlock()

			v.deliver("video", codec, clone)

			if v.videoPkts%1000 == 0 {
				log.Printf("[viewer:%s] %d video pkts", v.id, v.videoPkts)
			}
		case "audio":
			v.mu.Lock()
			if !audioOffsetReady {
				if v.audioLast.isSet() {
					audioTSOffset = v.audioLast.next(48000, opusFrameTicks) - pkt.Header.Timestamp
				}
				audioOffsetReady = true
			}
			seq, ok := audioSeqMap.next(&v.audioSeq, pkt.SequenceNumber, preserveSeq)
			if !ok {
				v.mu.Unlock()
				return
			}
			v.audioPkts++
			v.mu.Unlock()

			clone := pkt.Clone()
			clone.Header.SequenceNumber = seq
			clone.Header.Timestamp = pkt.Header.Timestamp + audioTSOffset

			v.mu.Lock()
			v.audioLast.advance(clone.Header.Timestamp, preserveSeq)
			v.mu.Unlock()

			v.deliver("audio", "", clone)
		}
	})
	v.mu.Lock()
	if v.closed || v.sourceGen != gen {
		// The viewer switched, detached or closed while Subscribe ran, and whoever did that
		// has already settled `unsubscribe`. Undo this subscription instead of storing it,
		// with mu released like every other unsubscribe (see Close).
		v.mu.Unlock()
		unsub()
		log.Printf("[viewer:%s] dropped stale subscription to %s", v.id, sourceID)
		return
	}
	v.unsubscribe = unsub
	v.activeSource = src
	var changedOn *webrtc.DataChannel
	if codecAtStart != "" {
		changedOn = v.setVideoCodec(gen, codecAtStart)
	}
	v.mu.Unlock()
	if changedOn != nil {
		v.sendCodec(changedOn, codecAtStart)
	}

	log.Printf("[viewer:%s] subscribed to %s (waiting for keyframe)", v.id, sourceID)
}

// videoOutFor is the outgoing video track for a codec.
func (v *Viewer) videoOutFor(codec string) *videoOut {
	if codec == VideoCodecH264 {
		return &v.videoH264
	}
	return &v.videoVP8
}

// setVideoCodec records the codec of the subscription made as generation gen. If the app
// must hear of a change, it returns the channel to tell it on (see sendCodec), otherwise
// nil. The caller holds v.mu.
//
// The first codec never signals: a viewer that only ever watches VP8 must see exactly what
// it saw before multicodec existed.
func (v *Viewer) setVideoCodec(gen uint64, codec string) *webrtc.DataChannel {
	if v.closed || v.sourceGen != gen {
		return nil // the viewer has moved on
	}
	changed := v.activeVideoCodec != "" && codec != v.activeVideoCodec
	v.activeVideoCodec = codec
	if !changed {
		return nil
	}
	return v.control
}

// sendCodec tells the app that the live video track changes, so a client that renders one
// track at a time can follow an ad-to-stream handoff across codecs without guessing. Silent
// on a steady codec — and a VP8-only programme sends nothing at all, byte-for-byte the old
// behavior, so older builds never see a message they do not understand. Like "ended", this
// is best-effort on an open channel.
func (v *Viewer) sendCodec(control *webrtc.DataChannel, codec string) {
	if control.ReadyState() != webrtc.DataChannelStateOpen {
		return
	}
	msg, _ := json.Marshal(map[string]string{"type": "codec", "video": codec})
	if err := control.SendText(string(msg)); err != nil {
		log.Printf("[viewer:%s] could not send codec: %v", v.id, err)
	}
}

// preservesPublisherSequence reports whether a source's packets carry the publisher's own
// RTP sequence numbers. Those must reach the viewer with their gaps and order intact: a
// gap is a lost packet the phone's jitter buffer should wait for, and a repair (RTX)
// arrives late and must slot back into its place. Renumbering them contiguously, as this
// file used to, told the phone a stale re-send was the next fresh packet, and frame
// assembly fell apart.
//
// A relay's source ("cascade") passes the origin's numbering on, which is the publisher's
// again, and keeps it continuous over its own reconnects (see trackNumbers).
//
// File sources (ads) are packetized here, never lose or re-send anything, and replay
// their cached keyframe as seqs 1..n before restarting at 1, so they keep the plain
// counter that has always worked for them.
func preservesPublisherSequence(src Source) bool {
	return src.Type() == "webrtc" || src.Type() == "cascade"
}

// seqMap maps one source's RTP sequence numbers into a viewer's outgoing sequence space,
// so a source switch continues from where the previous source stopped.
type seqMap struct {
	ready  bool
	first  uint16 // outgoing seq of the first packet sent from this source
	offset uint16
	// settled: the viewer is more than a seqWindow past `first`, so the source can no
	// longer deliver anything older than `first` and the guard below is switched off for
	// good. It must not stay on: `out - first` keeps growing, and past 32768 packets
	// (~100 s of video) int16 reads it as negative and every packet would be refused.
	settled bool
}

// next returns the outgoing sequence number for `in` and advances *last (the highest
// number this viewer has sent). With preserve, the publisher's spacing is kept: gaps stay
// gaps and a late packet keeps its place. A packet older than the first one sent from this
// source is refused: its number would land in the previous source's range.
func (m *seqMap) next(last *uint16, in uint16, preserve bool) (uint16, bool) {
	if !preserve {
		*last++
		return *last, true
	}
	if !m.ready {
		m.ready = true
		m.first = *last + 1
		m.offset = m.first - in
	}
	out := in + m.offset
	// The source's seqWindow never lets through a packet a full window behind its newest,
	// so one this far behind what we sent means the publisher restarted its numbering:
	// continue right after the last number sent rather than send ancient history.
	if int(int16(out-*last)) <= -seqWindowSize {
		m.offset = *last + 1 - in
		out = *last + 1
	}
	if !m.settled && int16(out-m.first) < 0 {
		return 0, false
	}
	if int16(out-*last) > 0 {
		*last = out
	}
	if !m.settled && int(int16(*last-m.first)) >= seqWindowSize {
		m.settled = true
	}
	return out, true
}

// lastSent is the newest timestamp of a track and when it was sent: where the next source
// goes on from.
type lastSent struct {
	ts uint32
	at time.Time // zero: nothing was sent yet
}

// lastSentForgotten: after so long a gap the browser starts anew in any case, and the numbers
// must not come near the half of their range, which would read as a step back.
const lastSentForgotten = time.Hour

func (l *lastSent) isSet() bool { return !l.at.IsZero() }

// advance records a packet that is sent. A late one carries an older timestamp than one already
// sent, so with publisher sequencing only a newer timestamp counts.
func (l *lastSent) advance(ts uint32, preserve bool) {
	if preserve && l.isSet() && int32(ts-l.ts) <= 0 {
		return
	}
	l.ts, l.at = ts, time.Now()
}

// next is the timestamp for the first packet of another source. The time that has passed
// counts: a host who comes back after five seconds and goes on "one frame later" looks five
// seconds late from then on, and browsers hold the pictures back to make up for it, unevenly and
// for many seconds.
func (l *lastSent) next(rate, frame uint32) uint32 {
	passed := time.Since(l.at)
	if passed > lastSentForgotten {
		return l.ts + frame
	}
	return l.ts + max(frame, uint32(passed.Seconds()*float64(rate)))
}

// leaveOutUnplayable takes back the video tracks whose format the viewer's offer does not have.
// Call it between the offer and the answer. pion refuses the whole connection otherwise, also
// for a programme in the other format: an offer with a video line for each track gets each of
// them bound to a line, whether or not that line can carry it.
func (v *Viewer) leaveOutUnplayable() error {
	for _, out := range []*videoOut{&v.videoVP8, &v.videoH264} {
		mime := out.track.Codec().MimeType
		if slices.ContainsFunc(out.sender.GetParameters().Codecs, func(c webrtc.RTPCodecParameters) bool {
			return strings.EqualFold(c.MimeType, mime)
		}) {
			continue
		}
		if err := v.pc.RemoveTrack(out.sender); err != nil {
			return fmt.Errorf("leaving out %s: %w", mime, err)
		}
		log.Printf("[viewer:%s] cannot play %s, which is left out", v.id, mime)
	}
	return nil
}

// readRTCP drains the RTCP the phone sends for one of this viewer's tracks until the
// PeerConnection closes. Reading is what makes pion's interceptors see it: without this
// loop the phone's NACKs were never answered from the retransmission buffer, and its
// keyframe requests went nowhere.
func (v *Viewer) readRTCP(sender *webrtc.RTPSender) {
	for {
		pkts, _, err := sender.ReadRTCP()
		if err != nil {
			return
		}
		v.handleRTCP(pkts)
	}
}

// viewerKeyframeRequestInterval rate-limits the keyframe requests one viewer can pass on
// to the publisher. A phone whose decoder is stuck repeats PLI every few hundred ms, and
// every request costs the publisher a large keyframe.
const viewerKeyframeRequestInterval = time.Second

// handleRTCP passes a phone's keyframe request (PLI or FIR) on to the current source.
func (v *Viewer) handleRTCP(pkts []rtcp.Packet) {
	for _, p := range pkts {
		switch p.(type) {
		case *rtcp.PictureLossIndication, *rtcp.FullIntraRequest:
			v.mu.Lock()
			src := v.activeSource
			now := time.Now()
			if src == nil || now.Sub(v.lastKeyframeRequest) < viewerKeyframeRequestInterval {
				v.mu.Unlock()
				return
			}
			v.lastKeyframeRequest = now
			v.mu.Unlock()
			src.RequestKeyframe()
			return
		}
	}
}

func (v *Viewer) DetachSource() {
	v.mu.Lock()
	unsub := v.unsubscribe
	v.unsubscribe = nil
	v.sourceGen++
	v.currentSource = ""
	v.wantedSource = ""
	v.activeSource = nil
	v.mu.Unlock()

	if unsub != nil {
		unsub()
	}
}

// ProgrammeSourceID is the broadcast this viewer is watching: its current source, or the
// one an ad break interrupted (see billingSource).
func (v *Viewer) ProgrammeSourceID() string {
	v.mu.RLock()
	defer v.mu.RUnlock()
	return v.billingSource
}

// EndProgramme tells the viewer's app that the broadcast it was watching is over, then
// hangs up. Apps with the control channel get the message at once and re-check the
// stream; older builds see the PeerConnection go away. The caller has already removed the
// viewer from the switch. Blocks for viewerEndedGrace when there is a channel to send on.
func (v *Viewer) EndProgramme(sourceID string) {
	v.mu.RLock()
	dc := v.control
	v.mu.RUnlock()

	signalled := "no"
	if dc != nil && dc.ReadyState() == webrtc.DataChannelStateOpen {
		msg, _ := json.Marshal(map[string]string{"type": "ended", "source": sourceID})
		if err := dc.SendText(string(msg)); err != nil {
			log.Printf("[viewer:%s] could not send ended: %v", v.id, err)
		} else {
			signalled = "yes"
			time.Sleep(viewerEndedGrace)
		}
	}
	viewerProgrammeEndedTotal.WithLabelValues(signalled).Inc()
	log.Printf("[viewer:%s] programme %s ended (told over control channel: %s), hanging up", v.id, sourceID, signalled)
	v.Close()
}

func (v *Viewer) CurrentSourceID() string {
	v.mu.RLock()
	defer v.mu.RUnlock()
	return v.currentSource
}

func (v *Viewer) IsConnected() bool {
	v.mu.RLock()
	defer v.mu.RUnlock()
	return v.connected
}

// deliver hands a rewritten packet to this viewer's transport.
//
// Sync mode: WriteRTP inline, exactly as before — so a congested viewer still blocks the
// source's fan-out goroutine.
//
// Async mode: a non-blocking send onto the bounded queue. A full queue DROPS the packet
// (counted) rather than stalling the fan-out. Dropping is the right call for live media:
// a viewer too slow to keep up cannot be helped by making everyone else wait for them,
// and RTP is lossy by design.
//
// Packet ordering is preserved: sequence numbers and timestamps are still rewritten on
// the fan-out goroutine (cheap, non-blocking), the queue is FIFO, and exactly one writer
// goroutine drains it.
func (v *Viewer) deliver(kind, codec string, pkt *rtp.Packet) {
	if !v.async {
		v.writeTrack(kind, codec, pkt)
		return
	}
	select {
	case v.queue <- viewerItem{kind: kind, codec: codec, pkt: pkt}:
	default:
		// The queue is never closed (only `stop` is), so this send can never panic on a
		// closed channel — it just finds a full buffer and gives up.
		viewerDroppedPacketsTotal.Inc()
		n := v.dropped.Add(1)
		if n%100 == 1 {
			log.Printf("[viewer:%s] write queue full — dropped %d packet(s)", v.id, n)
		}
	}
}

func (v *Viewer) writeTrack(kind, codec string, pkt *rtp.Packet) {
	// Metered here because this is the ONE place both delivery modes converge:
	// sync calls it from the fan-out goroutine and async from the writer goroutine.
	// Counting in `deliver` instead would double-count nothing but would also miss
	// nothing — except that a dropped packet never reaches a wire, and billing for
	// bytes we did not send is the error that is hardest to defend.
	//
	// MarshalSize is the RTP header plus payload; the transport overhead the
	// provider also bills is added per packet (see egressOverheadBytes).
	n := int64(pkt.MarshalSize()) + egressOverheadBytes
	v.egressBytes.Add(n)
	egressBytesTotal.Add(float64(n))

	if kind == "video" {
		v.videoOutFor(codec).track.WriteRTP(pkt)
	} else {
		v.audioTrack.WriteRTP(pkt)
	}
}

// EgressSnapshot returns the billing source and cumulative bytes for this viewer.
//
// Cumulative, never reset: the reader computes deltas, and a counter this side could
// reset would lose whatever was delivered between a reset and the next poll.
func (v *Viewer) EgressSnapshot() (string, int64) {
	v.mu.RLock()
	src := v.billingSource
	v.mu.RUnlock()
	return src, v.egressBytes.Load()
}

// writeLoop drains the queue. One goroutine per viewer, so the WriteRTP that used to
// block the shared fan-out goroutine now blocks only this viewer's own.
func (v *Viewer) writeLoop() {
	defer close(v.writerDone)
	for {
		select {
		case <-v.stop:
			return
		case it := <-v.queue:
			v.writeTrack(it.kind, it.codec, it.pkt)
		}
	}
}

// Dropped reports how many packets this viewer's queue has shed. Async mode only.
func (v *Viewer) Dropped() int64 { return v.dropped.Load() }

// Close tears the viewer down exactly once.
//
// Everything that can block runs with v.mu RELEASED, deliberately:
//
//   - `unsubscribe` takes the SOURCE's lock. The fan-out goroutine holds that same source
//     lock while calling into this viewer's handler, which takes v.mu. Holding v.mu here
//     while reaching for the source lock is a textbook lock-order inversion and deadlocks
//     the source — and with it every other viewer on it.
//   - the async drain waits up to viewerDrainTimeout, and a wedged viewer is exactly the
//     case this exists for.
//
// The `closed` flag is set under the lock before any of it, so a second Close returns
// immediately and `stop` is closed exactly once.
func (v *Viewer) Close() {
	v.mu.Lock()
	if v.closed {
		v.mu.Unlock()
		return
	}
	v.closed = true
	v.wantedSource = ""
	unsub := v.unsubscribe
	v.activeSource = nil
	v.mu.Unlock()

	if unsub != nil {
		unsub()
	}
	if v.async {
		close(v.stop)
		select {
		case <-v.writerDone:
		case <-time.After(viewerDrainTimeout):
			log.Printf("[viewer:%s] writer goroutine did not stop within %s", v.id, viewerDrainTimeout)
		}
	}
	v.pc.Close()
}
