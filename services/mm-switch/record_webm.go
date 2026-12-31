// SPDX-License-Identifier: Apache-2.0
//
// WebMRecorder taps a WebRTCSource's RTP fan-out and writes
// VP8 or H.264 video + Opus audio frames to a single file across an
// entire stream session — including pause/resume.
//
// Why mm-switch (vs. mm-core/LiveKit egress): mm-switch is the only
// component that already touches every RTP packet from the host (it's
// relaying for viewers). Adding a recording subscriber is one tap on
// the existing fan-out, no second media pipeline.
//
// Why WebM: the wire codecs (VP8 + Opus) are exactly what WebM
// natively carries. No transcoding, no second encoder running for the
// recording. WebM also tolerates streaming-write — we don't have to
// rewrite the trailer at finalise like MP4 does. Browsers + ExoPlayer
// + AVFoundation all play VP8/Opus WebM natively.
//
// H.264, which OBS sends, goes into the same kind of file the same way.
// It is Matroska then: WebM allows no H.264, and hardly any player opens
// it. So nobody gets a link to it, only to the MP4 made from it, for which
// the pictures are copied (transcode.go). Its name ends in .webm all the
// same, because everything finds a recording's files by that name.
//
// A file holds one codec. When a re-publish brings another one, the
// recording ends there, complete, and mm-core begins the next part.
//
// Pause/resume: the file handle stays open the entire session. While
// paused, packets are dropped; the file goes on right after the last
// block written — no "30 second freeze frame" in the output.
//
// Time in the file: both tracks are placed on ONE timeline, by when
// their packets arrived (see trackClock). Each track counting from its
// own first block put the picture behind the sound by however long the
// first keyframe took, and the block sorter then threw it away.

package main

import (
	"errors"
	"fmt"
	"io"
	"log"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/at-wat/ebml-go/mkvcore"
	"github.com/at-wat/ebml-go/webm"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4/pkg/media"
	"github.com/pion/webrtc/v4/pkg/media/samplebuilder"
)

// RecordingState is the externally-visible state of a recorder.
type RecordingState string

const (
	RecordingActive   RecordingState = "recording"
	RecordingPaused   RecordingState = "paused"
	RecordingFinished RecordingState = "finished"
	// RecordingFailed: the recorder hit a panic or an error of the disk
	// and gave up. The partial .webm is kept on disk for salvage.
	// The string deliberately matches the 'failed' value mm-core's
	// mm_recordings_status_check constraint already permits (V016), so
	// the control plane can adopt it without a schema change.
	RecordingFailed RecordingState = "failed"
)

// MM_SWITCH_RECORDER_ISOLATION selects the recorder write path
// (ADR-04 Phase 1 rollback flag):
//   - "async" (default): packets are handed to a per-recorder writer
//     goroutine through a bounded queue; disk I/O never runs on the
//     fan-out goroutine.
//   - "inline": legacy pre-Phase-1 behavior — assembly + disk writes
//     happen synchronously on the fan-out goroutine.
//
// In both, an error of the disk fails the recording (see fileFailed).
const (
	recorderIsolationEnv = "MM_SWITCH_RECORDER_ISOLATION"
	recorderModeAsync    = "async"
	recorderModeInline   = "inline"
)

func recorderIsolationMode() string {
	if os.Getenv(recorderIsolationEnv) == recorderModeInline {
		return recorderModeInline
	}
	return recorderModeAsync
}

const (
	// recorderQueueSize bounds the async write queue: ~1024 RTP packets
	// is on the order of 1-2 s of typical VP8+Opus media — enough to
	// ride out a short disk stall, small enough to cap memory.
	recorderQueueSize = 1024
	// recorderWriteErrorThreshold: consecutive block-write failures
	// before the recording flips to failed (async mode only).
	recorderWriteErrorThreshold = 10
	// recorderDrainTimeout bounds how long Finalise waits for the
	// writer goroutine to flush the queue — a wedged volume must not
	// hang the finalise HTTP handler (and mm-core's stream-end path).
	recorderDrainTimeout = 5 * time.Second
	// recorderMaxTrackLag is how far one track may fall behind the other
	// before the file goes on without it. It must exceed
	// recorderVideoMaxDelay, for which the sample builder holds pictures back.
	recorderMaxTrackLag = time.Second
	// recorderSorterBlocks is how many blocks of one track may wait for the other. With more,
	// the oldest is written. recorderMaxTrackLag comes first in every normal stream: the
	// shortest Opus frames, 2.5 ms, make 400 blocks a second.
	recorderSorterBlocks = 512
	// recorderPictureWait: how long a new recording waits for its first
	// keyframe, so that the file begins with a picture. After that it
	// begins with the sound, and the picture joins in at its own time.
	recorderPictureWait = 3 * time.Second
	// recorderJoinGapMs separates what was written before a pause or a
	// re-publish from what follows: one Opus frame.
	recorderJoinGapMs = 20
	// recorderMuteMs: sound that stays away for longer, and by its timestamps does not know
	// it, is looked at (see soundWatch).
	recorderMuteMs = 200
	// recorderMuteLook is how long it is looked at, and recorderMuteLookMax how long when no
	// picture arrives meanwhile. Until then it is not written.
	recorderMuteLook    = 200 * time.Millisecond
	recorderMuteLookMax = 800 * time.Millisecond
	// recorderMuteAloneMs: without a picture to compare with, only a longer gap can be a mute.
	recorderMuteAloneMs = 1000
	// recorderAlikeMs: times on the way that differ by less are the same. When sound and pictures
	// are equally late, the line has stalled, and there is nothing more to look at.
	recorderAlikeMs = 50
	// latenessSpan is how far back lateness looks, at least.
	latenessSpan = 100 * time.Millisecond
)

// recorderItem is one queued unit of work for the async writer.
type recorderItem struct {
	kind string
	pkt  *rtp.Packet
	at   time.Time // when it arrived
	// section: which uninterrupted stretch of the recording it belongs to. Resume and
	// moveTo begin a new one.
	section uint32
}

// trackClock turns one track's RTP timestamps into places in the file (ms). RTP clocks
// start at a random value, so a track is anchored on its first packet of each section:
// that one goes where its arrival puts it, the rest follow by timestamp.
type trackClock struct {
	rate    int64  // RTP ticks per ms
	section uint32 // the section it is anchored in; 0 = not yet
	rtp     uint32 // the timestamp placed last
	ticks   int64  // and its place in the file
	lastMs  int64  // place of the last block written; -1 = none
}

func (c *trackClock) anchor(section, ts uint32, ms int64) {
	c.section, c.rtp, c.ticks = section, ts, ms*c.rate
}

// place counts from the timestamp before, so it survives the 32-bit wrap (after 13 hours
// of video).
func (c *trackClock) place(ts uint32) int64 {
	c.ticks += int64(int32(ts - c.rtp))
	c.rtp = ts
	return c.ticks / c.rate
}

// lateOf is how long after its place in the file (ms) a packet arrives.
func (c *trackClock) lateOf(ts uint32, ms int64) int64 {
	return ms - (c.ticks+int64(int32(ts-c.rtp)))/c.rate
}

// lateness is how late the latest packets of one track arrived: the least late of them, because a
// single one may have been held up on its way.
type lateness struct {
	since       time.Time // when the present span began; zero: nothing has arrived
	now, before int64     // the least late (ms) of this span and of the one before
}

func (l *lateness) saw(at time.Time, late int64) {
	switch age := at.Sub(l.since); {
	case age < latenessSpan:
		l.now = min(l.now, late)
		return
	case age < 2*latenessSpan:
		l.before = l.now
	default:
		l.before = late
	}
	l.since, l.now = at, late
}

func (l *lateness) least() int64 { return min(l.now, l.before) }

// soundWatch finds the ends of mutes. An app that sends nothing while its microphone is muted
// may stop its RTP clock with it (ours for Android does): the sound after the mute goes on where
// the last one stopped, and by its timestamps all of it would be too early by the length of the
// mute. A line that stalls or gets slower looks the same at first, but it holds back the pictures
// as well. So the sound after a gap is held until it is clear how late the pictures are.
type soundWatch struct {
	sound, pictures lateness
	last            time.Time // when the latest sound arrived
	apart           int64     // how much later than the pictures the sound arrived, when both last did

	since  time.Time // arrival of the first sound after the gap being looked at; zero: none is
	from   int       // that sound's index in held
	first  int64     // how late it was
	before int64     // how late the sound was before the gap
}

// moved is how much later the sound arrives than before the gap, compared with the pictures (ms).
func (w *soundWatch) moved() int64 { return w.sound.least() - w.pictures.least() - w.apart }

// soundFrame is an Opus frame and its place in the file.
type soundFrame struct {
	ms   int64
	data []byte
}

// WebMRecorder writes a single .webm to disk by subscribing to a
// WebRTCSource. One recorder per stream session.
type WebMRecorder struct {
	id      string
	path    string
	source  *WebRTCSource
	unsubFn func()

	// whenClosed runs once, when the recording has ended or failed and nothing writes its
	// file any more. done is closed right after it.
	whenClosed func()
	done       chan struct{}

	// now is time.Now; tests set their own clock.
	now func() time.Time

	mu     sync.Mutex
	state  RecordingState
	closed bool

	// The tracks are nil until the head of the file is written, which for H.264 waits for the
	// first keyframe (see openFile), and again when they are closed.
	file       *os.File
	videoTrack webm.BlockWriteCloser
	audioTrack webm.BlockWriteCloser
	opened     bool // the head of the file is written, or being written
	// soundOnly: no picture came in time, and the file began without a video track.
	soundOnly bool
	// over: the recording ends here, with a complete file (see end). What still arrives is not
	// part of it.
	over bool

	// Async writer (MM_SWITCH_RECORDER_ISOLATION=async, the default).
	// onPacket enqueues; a single writer goroutine drains and performs
	// assembly + disk writes, so the fan-out goroutine's cost is
	// one non-blocking channel send regardless of disk behavior.
	async      bool
	queue      chan recorderItem
	writerDone chan struct{}

	// inlineMu lets one packet through at a time in inline mode, where every track is written
	// on its own goroutine; the async writer is a single one anyway. The fan-out holds the
	// source's lock while it waits here, and mu is taken under it, so nothing done with
	// inlineMu held may wait for the source's lock: not unsubscribing, not RequestKeyframe.
	inlineMu sync.Mutex

	// fileErr is the first error of the disk, or of closing the file. Guarded by mu.
	fileErr error

	// Consecutive block-write failures (guarded by mu). Reset on any
	// successful write; reaching recorderWriteErrorThreshold in async
	// mode flips the recording to RecordingFailed.
	writeErrStreak int

	// Frame assembler. pion's sample builder puts packets back in
	// sequence order, lets a late repair (RTX) fill its gap, and drops a
	// frame that is still incomplete once it is too old to be repaired. The
	// hand-rolled assembler this replaces appended payloads in ARRIVAL order,
	// so every duplicate or late packet was glued into whatever frame was
	// being built (the 2026-10-08 corrupt recordings). nil once finalised.
	builder *samplebuilder.SampleBuilder
	// lastSeq and lastTS are of the latest packet the builder got (see finishPictures).
	lastSeq uint16
	lastTS  uint32
	// format is the codec of the file's video. It never changes.
	format   recordedVideo
	wroteKey bool // a keyframe has begun the track; until then we drop
	//               leading inter-frames so the VOD is decodable (a file
	//               that starts on a P-frame is a black-screen recording)
	// awaitKey: a frame went missing for good, so every inter-frame after
	// it references a picture the decoder never had. Skip to the next
	// keyframe rather than write garbage.
	awaitKey   bool
	lastKeyReq time.Time // last keyframe request sent on the recording's behalf

	// The file's timeline. Guarded by mu.
	section   uint32    // stamped on arriving packets; never 0
	atSection uint32    // the section the writer has reached
	zero      time.Time // the arrival time that is 0 ms in the file; a new section moves it
	started   bool      // something has been written, so what is 0 ms no longer changes
	video     trackClock
	audio     trackClock
	// held is the sound waiting for the first keyframe (see recorderPictureWait), or for the end
	// of a look at it (see soundWatch).
	held  []soundFrame
	watch soundWatch

	// How long it had been recording when the file began, for a file that waited for its first
	// picture: the captions count from the start of the recording. Guarded by mu.
	lead         time.Duration
	runningSince time.Time     // the start, or the last resume
	ranBefore    time.Duration // until the last pause

	// pausedByHold: this pause was made by a programme hold (pauseForHold), not by the
	// host, so lifting the hold may resume it. Guarded by mu.
	pausedByHold bool
}

// errRecordingExists: this recording has a file already, and it is never overwritten.
var errRecordingExists = errors.New("recording_exists")

// createRecordingFile creates path, which must not exist yet. An .mp4 next to it counts
// too: converting the new recording would replace it.
func createRecordingFile(path string) (*os.File, error) {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return nil, fmt.Errorf("mkdir recordings: %w", err)
	}
	if _, err := os.Lstat(strings.TrimSuffix(path, ".webm") + ".mp4"); err == nil {
		return nil, errRecordingExists
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o644)
	if errors.Is(err, os.ErrExist) {
		return nil, errRecordingExists
	}
	if err != nil {
		return nil, fmt.Errorf("create %s: %w", path, err)
	}
	return f, nil
}

// recordingOutput is what the muxer writes a recording to: its file. A variable so that tests
// can make the disk fail.
var recordingOutput = func(f *os.File) io.WriteCloser { return f }

// opusTrack describes the sound track.
func opusTrack() webm.TrackEntry {
	return webm.TrackEntry{
		Name:        "Audio",
		TrackNumber: 2,
		TrackUID:    2,
		TrackType:   2, // audio — must precede CodecPrivate so ExoPlayer
		// knows the track is audio before parsing
		// Opus-specific data
		CodecID: "A_OPUS",
		// Required by the WebM/Matroska spec for Opus tracks.
		// Without CodecPrivate, spec-compliant decoders
		// (ExoPlayer, AVFoundation, ffmpeg) refuse the file with
		// "Missing CodecPrivate for codec A_OPUS". Browsers are
		// lenient and play it anyway.
		//
		// Format: 19-byte OpusHead packet (RFC 7845 §5.1):
		//   "OpusHead" magic               (8 bytes)
		//   version = 1                    (1)
		//   channel count = 2 (stereo)     (1)
		//   pre-skip = 312 samples         (2 little-endian)
		//   input sample rate = 48000      (4 little-endian)
		//   output gain = 0                (2 little-endian)
		//   channel mapping family = 0     (1) — mono/stereo
		CodecPrivate: []byte{
			0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64,
			0x01,
			0x02,
			0x38, 0x01,
			0x80, 0xbb, 0x00, 0x00,
			0x00, 0x00,
			0x00,
		},
		// Opus codec delay = pre-skip × (1e9 / 48000) ns ≈ 6.5ms
		// (312 samples / 48 kHz). WebM specifies CodecDelay in ns.
		CodecDelay:  6500000,
		SeekPreRoll: 80000000, // 80 ms — the Opus reference value
		Audio: &webm.Audio{
			SamplingFrequency: 48000,
			Channels:          2,
		},
	}
}

// matroskaHeader begins a file that WebM does not allow.
var matroskaHeader = func() *webm.EBMLHeader {
	h := *webm.DefaultEBMLHeader
	h.DocType = "matroska"
	return &h
}()

// newMuxer writes the head of a recording to f and returns its tracks: video, unless it is nil,
// and sound. On an error f stays open. onFatal gets the errors of the disk that come later.
//
// IMPORTANT: ebml-go emits TrackEntry fields in Go struct-literal
// order. ExoPlayer's MatroskaExtractor is order-sensitive — TrackType
// must appear before codec-data fields (CodecPrivate, CodecDelay,
// SeekPreRoll, Audio sub-element) so the parser knows how to
// interpret them. ffmpeg/Chrome-produced WebMs place TrackType near
// the top of TrackEntry; we mirror that here.
func newMuxer(f *os.File, video *webm.TrackEntry, onFatal func(error)) (videoTrack, audioTrack webm.BlockWriteCloser, err error) {
	tracks := []webm.TrackEntry{opusTrack()}
	header := webm.DefaultEBMLHeader
	if video != nil {
		tracks = []webm.TrackEntry{*video, opusTrack()}
		if video.CodecID != "V_VP8" {
			header = matroskaHeader
		}
	}
	ws, err := webm.NewSimpleBlockWriter(recordingOutput(f), tracks, mkvcore.WithEBMLHeader(header),
		// Without a handler the muxer panics, and every live stream goes down with the process.
		mkvcore.WithOnFatalHandler(onFatal), mkvcore.WithBlockInterceptor(
			// A block that is late all the same is written where it belongs. Dropping one
			// inter-frame would spoil the picture up to the next keyframe.
			mkvcore.MustBlockInterceptor(mkvcore.NewMultiTrackBlockSorter(
				mkvcore.WithMaxTimescaleDelay(recorderMaxTrackLag.Milliseconds()),
				mkvcore.WithMaxDelayedPackets(recorderSorterBlocks),
				mkvcore.WithSortRule(mkvcore.BlockSorterWriteOutdated),
			))))
	if err != nil {
		return nil, nil, fmt.Errorf("webm writer: %w", err)
	}
	if len(ws) != len(tracks) {
		for _, w := range ws {
			w.Close()
		}
		return nil, nil, fmt.Errorf("webm: expected %d tracks, got %d", len(tracks), len(ws))
	}
	if video == nil {
		return nil, ws[0], nil
	}
	return ws[0], ws[1], nil
}

// NewWebMRecorder creates the output file (errRecordingExists if there is one),
// starts subscribed in active state, and returns the
// recorder. The file is held open across pause/resume; only Finalise
// and a failure close it, and then whenClosed runs (not after an error here).
//
// The file is for the codec that the source has now. VP8 begins with its header at once, H.264
// with the first keyframe.
func NewWebMRecorder(id, path string, src *WebRTCSource, whenClosed func()) (*WebMRecorder, error) {
	f, err := createRecordingFile(path)
	if err != nil {
		return nil, err
	}
	format := recordedVideoFor(src.VideoCodec())
	var r *WebMRecorder // set before the first block; it stays nil when the recording does not begin
	var videoTrack, audioTrack webm.BlockWriteCloser
	opened := format.codec() == VideoCodecVP8
	if opened {
		track := format.track()
		videoTrack, audioTrack, err = newMuxer(f, &track, func(err error) {
			if r != nil {
				r.fileFailed(err)
			}
		})
		if err != nil {
			f.Close()
			os.Remove(path) // ours, and it would block the next attempt
			return nil, err
		}
	}
	mode := recorderIsolationMode()
	r = &WebMRecorder{
		id:         id,
		path:       path,
		source:     src,
		state:      RecordingActive,
		file:       f,
		videoTrack: videoTrack,
		audioTrack: audioTrack,
		opened:     opened,
		async:      mode == recorderModeAsync,
		format:     format,
		builder:    format.newBuilder(),
		now:        time.Now,
		section:    1,

		runningSince: time.Now(),

		video: trackClock{rate: 90, lastMs: -1},
		audio: trackClock{rate: 48, lastMs: -1},

		whenClosed: whenClosed,
		done:       make(chan struct{}),
	}
	if r.async {
		r.queue = make(chan recorderItem, recorderQueueSize)
		r.writerDone = make(chan struct{})
		// The channel is passed by value: markFailed/Finalise nil out
		// r.queue (under r.mu) to stop intake, and that field write must
		// not race with the writer's loop.
		go r.writeLoop(r.queue)
	}
	r.subscribeTo(src)
	// Ask the publisher for an immediate keyframe (PLI). The keyframe-start
	// gate in admitLocked drops video until the first keyframe arrives; without
	// this nudge the recording would begin only at the publisher's next
	// periodic keyframe (potentially seconds of dropped lead). Safe with no
	// video track (returns early).
	src.RequestKeyframe()
	log.Printf("[recorder:%s] started → %s (video=%s, isolation=%s)", id, path, format.codec(), mode)
	return r, nil
}

// writeLoop is the single consumer of the async write queue. It owns
// all assembly + disk I/O for the recorder, preserving packet
// order (single channel, single consumer). A panic anywhere in the
// muxer path is contained here instead of killing the process.
func (r *WebMRecorder) writeLoop(queue <-chan recorderItem) {
	// Registered first so it runs last: the queue-depth series is
	// removed only after the final drain, never resurrected negative.
	defer recorderQueueDepth.DeleteLabelValues(r.id)
	defer close(r.writerDone)
	defer func() {
		if p := recover(); p != nil {
			recorderPanicsTotal.Inc()
			log.Printf("[recorder:%s] writer goroutine panicked: %v", r.id, p)
			r.markFailed(fmt.Sprintf("writer panic: %v", p), true)
		}
	}()
	for item := range queue {
		recorderQueueDepth.WithLabelValues(r.id).Dec()
		r.process(item)
	}
}

// process performs the actual assembly + write for one packet. Runs on
// the writer goroutine in async mode, on the fan-out goroutine inline.
func (r *WebMRecorder) process(item recorderItem) {
	r.mu.Lock()
	over := r.over
	r.mu.Unlock()
	if over {
		return
	}
	switch item.kind {
	case "video":
		if r.holdsCodecOf(item) {
			r.handleVideo(item)
		}
	case "audio":
		r.handleOpus(item)
	}
}

// holdsCodecOf reports whether the file can hold the video of item. If not, the recording ends:
// complete, when it is another codec that can be recorded, because mm-core goes on with the next
// part then; failed, when there is nothing in the file yet, or for a codec that no recording can
// hold. Record start checks the codec too, but it may not be known there, and a re-publish can
// bring another one (see moveTo).
func (r *WebMRecorder) holdsCodecOf(item recorderItem) bool {
	r.mu.Lock()
	src, want, begun := r.source, r.format.codec(), r.started || len(r.held) > 0
	fromBefore := item.section != r.section // of the source before, most likely
	r.mu.Unlock()
	if src == nil || fromBefore || src.sends(want) {
		return true
	}
	switch {
	case !src.recordable():
		r.giveUp("unsupported_codec: the video is neither VP8 nor H.264")
	case !begun:
		r.giveUp(fmt.Sprintf("the video is not %s, and nothing was recorded yet", want))
	default:
		r.end(fmt.Sprintf("the video is not %s any more", want))
	}
	return false
}

// checkCodecOf ends the recording if it cannot go on with what src sends now: a press on record
// is for the next part then.
func (r *WebMRecorder) checkCodecOf(src *WebRTCSource) {
	r.mu.Lock()
	want := r.format.codec()
	r.mu.Unlock()
	if !src.sends(want) {
		r.end(fmt.Sprintf("the video is not %s any more", want))
	}
}

// giveUp is markFailed for whoever is writing the file at this moment.
func (r *WebMRecorder) giveUp(reason string) {
	if r.async {
		r.markFailed(reason, true)
	} else {
		// Inline mode runs under the source's lock, which markFailed needs to unsubscribe.
		go r.markFailed(reason, false)
	}
}

// end closes the recording from within, with a complete file: what follows does not fit into it.
// It reads finished at once. Closing waits for the writer, and end may be called on it, so that
// happens in the background.
func (r *WebMRecorder) end(why string) {
	r.mu.Lock()
	first := !r.closed && !r.over
	if first {
		r.over = true
		r.state = RecordingFinished
	}
	r.mu.Unlock()
	if first {
		log.Printf("[recorder:%s] ends here: %s", r.id, why)
		go r.Finalise()
	}
}

// openFile writes the head of a file that was waiting for its first keyframe: with a track for
// video, or, without one (nil), for sound alone. It returns false when that is somebody else's
// already, or failed. Like all writing it is for the writer goroutine, or for whoever closes the
// file once that is gone; and not under r.mu, which the fan-out needs while the disk may hang.
func (r *WebMRecorder) openFile(video *webm.TrackEntry) bool {
	r.mu.Lock()
	f := r.file
	if r.opened || f == nil {
		r.mu.Unlock()
		return false
	}
	r.opened = true
	r.mu.Unlock()

	vt, at, err := newMuxer(f, video, r.fileFailed)
	if err != nil {
		r.mu.Lock()
		r.opened = false // so that whoever closes the recording closes the file as well
		r.mu.Unlock()
		r.fileFailed(err)
		return false
	}
	r.mu.Lock()
	failed := r.file == nil // meanwhile
	if !failed {
		r.videoTrack, r.audioTrack = vt, at
		r.soundOnly = video == nil
	}
	r.mu.Unlock()
	if failed {
		closeTracks(vt, at)
	}
	return !failed
}

// closeTracks closes the file with its tracks.
func closeTracks(tracks ...webm.BlockWriteCloser) {
	for _, w := range tracks {
		if w != nil {
			w.Close()
		}
	}
}

// moveTo carries the recording over to src, the source that replaced its own under the
// same id (see MediaSwitch.ReplaceProgramme): same file, same state, a new section. A
// no-op once the recording is closed.
func (r *WebMRecorder) moveTo(src *WebRTCSource) {
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return
	}
	unsub := r.unsubFn
	r.unsubFn = nil
	r.mu.Unlock()

	// Unsubscribe and subscribe outside r.mu: the fan-out holds the source's lock while
	// it calls onPacket, which takes r.mu.
	if unsub != nil {
		unsub()
	}
	// Only now: a packet the old source was fanning out until unsub returned is not part
	// of the new section.
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return
	}
	r.source = src
	r.section++
	r.lastKeyReq = time.Time{}
	r.mu.Unlock()
	if !r.subscribeTo(src) {
		return
	}
	src.RequestKeyframe()
	log.Printf("[recorder:%s] moved to a re-published source", r.id)
}

// subscribeTo makes src the recorder's source of packets. It returns false when the recorder
// was finalised or failed while subscribing: it no longer owns a subscription then.
func (r *WebMRecorder) subscribeTo(src *WebRTCSource) bool {
	unsub := src.Subscribe("recorder-"+r.id, r.onPacket)
	r.mu.Lock()
	closed := r.closed
	if !closed {
		r.unsubFn = unsub
	}
	r.mu.Unlock()
	if closed {
		unsub()
	}
	return !closed
}

// markFailed transitions the recorder to RecordingFailed: stops intake,
// unsubscribes from the source, stops the writer goroutine and closes
// the track writers so the partial .webm gets its trailer and the file
// descriptor is released. The partial file is kept on disk for salvage.
// fromWriter must be true when called from the writer goroutine itself
// (write-error threshold, writer panic) so we don't wait on our own
// exit. Idempotent; a no-op after Finalise.
func (r *WebMRecorder) markFailed(reason string, fromWriter bool) {
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return
	}
	r.closed = true
	r.state = RecordingFailed
	r.builder = nil
	unsub := r.unsubFn
	r.unsubFn = nil
	q := r.queue
	r.queue = nil
	vt, at := r.videoTrack, r.audioTrack
	r.videoTrack, r.audioTrack = nil, nil
	file := r.file
	r.file = nil
	r.mu.Unlock()

	// All lock-taking side effects happen outside r.mu: unsub takes the
	// source mutex (fan-out holds source.RLock → r.mu, so nesting the
	// other way would be an ABBA deadlock).
	if unsub != nil {
		unsub()
	}
	if q != nil {
		// Senders are gone (closed=true is set under r.mu before any
		// enqueue attempt), so closing is safe. The writer drains the
		// remainder and exits; queued items see nil tracks and no-op.
		close(q)
		if !fromWriter {
			select {
			case <-r.writerDone:
			case <-time.After(recorderDrainTimeout):
				log.Printf("[recorder:%s] markFailed: writer did not exit within %s",
					r.id, recorderDrainTimeout)
			}
		}
	}
	r.waitInline()
	closeTracks(vt, at)
	r.mu.Lock()
	empty := !r.opened && file != nil
	r.mu.Unlock()
	if empty {
		// Not even its head was written, so there is nothing to keep.
		file.Close()
		os.Remove(r.path)
	}
	r.fileClosed()
	if empty {
		log.Printf("[recorder:%s] FAILED (%s) — nothing was recorded", r.id, reason)
		return
	}
	log.Printf("[recorder:%s] FAILED (%s) — partial file kept at %s", r.id, reason, r.path)
}

// waitInline waits, in inline mode, until no packet is on its way to the tracks any more. The
// recording is marked closed by then, so none follows. Unsubscribing waits for them too, but
// there is no subscription to end while the recorder is just subscribing.
func (r *WebMRecorder) waitInline() {
	if !r.async {
		r.inlineMu.Lock()
		defer r.inlineMu.Unlock()
	}
}

// fileFailed ends the recording because its file cannot be written: the disk is full, broken
// or gone. One error is enough, since it can leave half a block behind. The muxer calls it, for
// every error, on the goroutine that closing the tracks waits for, so markFailed needs one of
// its own.
func (r *WebMRecorder) fileFailed(err error) {
	r.mu.Lock()
	first := r.fileErr == nil
	if first {
		r.fileErr = err
	}
	r.mu.Unlock()
	if !first {
		return
	}
	recorderWriteErrorsTotal.Inc()
	go r.markFailed(fmt.Sprintf("the file cannot be written: %v", err), false)
}

// fileClosed ends the recording for everybody else, once the tracks are closed: whenClosed
// runs as soon as the writer goroutine is gone too. That is in the background, because
// markFailed may be running on that goroutine, or have stopped waiting for it.
func (r *WebMRecorder) fileClosed() {
	go func() {
		if r.async {
			<-r.writerDone
		}
		r.whenClosed()
		close(r.done)
	}()
}

// waitClosed waits for what fileClosed does, but not for ever on a disk that hangs.
func (r *WebMRecorder) waitClosed() {
	select {
	case <-r.done:
	case <-time.After(recorderDrainTimeout):
		log.Printf("[recorder:%s] still not closed after %s", r.id, recorderDrainTimeout)
	}
}

// discard drops a recording that never got going. Nobody knows about it, so nobody would
// ever delete its files: its own, and the one of its captions, which may have begun already.
func (r *WebMRecorder) discard(reason string) {
	release, _ := recordingsInUse.hold(r.id) // until the files are gone
	defer release()
	r.markFailed(reason, false)
	r.waitClosed()
	for _, path := range []string{r.path, liveFinalsPath(r.id)} {
		if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
			log.Printf("[recorder:%s] could not remove a file: %v", r.id, err)
		}
	}
}

// Pause stops accepting packets without closing the file. Idempotent. A pause the host
// asks for is the host's: it clears pausedByHold, so lifting the hold will not resume it.
func (r *WebMRecorder) Pause() {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.pausedByHold = false
	r.pauseLocked()
}

// pauseForHold pauses the recording because its programme is held (see HoldProgramme).
// Only an active recording is paused and marked pausedByHold; one the host already
// paused stays the host's.
func (r *WebMRecorder) pauseForHold() {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.state != RecordingActive {
		return
	}
	r.pausedByHold = true
	r.pauseLocked()
}

// pauseLocked moves an active recording to paused. r.mu must be held.
func (r *WebMRecorder) pauseLocked() {
	if r.state != RecordingActive {
		return
	}
	r.state = RecordingPaused
	r.ranBefore += r.now().Sub(r.runningSince)
	log.Printf("[recorder:%s] paused", r.id)
}

// Resume continues writing to the same file, in a new section: the time
// paused is not in the file. Idempotent. It returns false, and does nothing, when the
// recording has ended or failed: then nothing is recorded any more.
func (r *WebMRecorder) Resume() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.resumeLocked()
	return !r.closed && !r.over
}

// resumeAfterHold resumes the recording only if a programme hold paused it: a recording
// the host paused stays paused when the hold is lifted. Check and resume are one step
// under r.mu, so a host pause in between cannot be undone.
func (r *WebMRecorder) resumeAfterHold() {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.pausedByHold {
		r.resumeLocked()
	}
}

// resumeLocked is Resume with r.mu held.
func (r *WebMRecorder) resumeLocked() {
	if r.state != RecordingPaused {
		return
	}
	r.pausedByHold = false
	r.section++
	r.runningSince = r.now()
	// The first pictures after the pause reference ones the file does not have.
	// Ask for a keyframe now rather than wait for the publisher's next periodic one.
	if r.wroteKey {
		if src := r.source; src != nil {
			r.lastKeyReq = time.Now()
			go src.RequestKeyframe()
		}
	}
	r.state = RecordingActive
	log.Printf("[recorder:%s] resumed", r.id)
}

// Finalise closes the recording (see closeFile) and then makes its picture and its MP4 in
// the background. Idempotent.
func (r *WebMRecorder) Finalise() { r.finaliseOn(nil) }

// finaliseOn is Finalise, but only as long as src is what the recording records (nil: whatever
// it is). One that has moved to another source goes on.
func (r *WebMRecorder) finaliseOn(src *WebRTCSource) {
	// From before the state changes until the picture and the MP4 are written.
	release, _ := recordingsInUse.hold(r.id)
	if !r.closeFile(src) {
		release()
		return
	}
	// Seeded before the goroutine, so an immediate status poll reads "pending".
	setTranscodeState(r.id, "pending")
	go func() {
		defer release()
		completeRecording(r.id, r.path)
	}()
}

// closeFile closes the WebM trailer + file and unsubscribes from the
// source. If the recorder is closed or failed already, it only waits for that to be
// complete, and returns false. In async mode the bounded queue is flushed first,
// with a drain timeout so a wedged disk can't hang the HTTP handler.
// With src it does nothing, and returns false, when the recording has moved to another source.
//
// NOTE: unsubscription deliberately happens *outside* r.mu. The
// fan-out path locks source.RLock → r.mu (onPacket), while unsubFn
// locks the source mutex — running it under r.mu was a latent ABBA
// deadlock in the pre-Phase-1 code.
func (r *WebMRecorder) closeFile(src *WebRTCSource) bool {
	r.mu.Lock()
	if src != nil && r.source != src {
		r.mu.Unlock()
		return false
	}
	if r.closed {
		r.mu.Unlock()
		r.waitClosed()
		return false
	}
	r.closed = true
	r.state = RecordingFinished
	unsub := r.unsubFn
	r.unsubFn = nil
	q := r.queue
	r.queue = nil
	r.mu.Unlock()

	if unsub != nil {
		unsub()
	}
	if q != nil {
		// Intake is stopped (closed=true under r.mu precedes any
		// enqueue), so close + bounded drain flushes buffered frames.
		close(q)
		select {
		case <-r.writerDone:
		case <-time.After(recorderDrainTimeout):
			log.Printf("[recorder:%s] finalise: writer did not drain within %s",
				r.id, recorderDrainTimeout)
		}
	}
	r.waitInline()

	// Write out the frames still waiting in the sample builder (it holds
	// each frame until the next packet confirms it complete).
	r.mu.Lock()
	var tail []*media.Sample
	if b := r.builder; b != nil {
		tail = finishPictures(b, r.lastSeq, r.lastTS)
		r.builder = nil
	}
	r.mu.Unlock()
	r.writePictures(tail)

	// The end came before the first keyframe: the sound that waited for it is all there is.
	r.mu.Lock()
	r.endLookLocked(false)
	if !r.started && len(r.held) > 0 {
		r.startLocked(r.held[0].ms)
	}
	sound := r.takeSoundLocked()
	r.mu.Unlock()
	r.openFile(nil) // if it is not open yet: then there is no picture at all
	r.writeSound(sound)

	r.mu.Lock()
	vt, at := r.videoTrack, r.audioTrack
	r.videoTrack, r.audioTrack = nil, nil
	// SimpleBlockWriter closes the underlying writer per its docs —
	// don't close r.file again.
	file, unopened := r.file, !r.opened
	r.file = nil
	r.mu.Unlock()
	closeTracks(vt, at)
	if unopened && file != nil {
		file.Close() // its head could not be written
	}
	r.mu.Lock()
	fileErr := r.fileErr
	if fileErr != nil {
		// The last blocks are written only now, and markFailed comes too late for them.
		r.state = RecordingFailed
	}
	r.mu.Unlock()
	if fileErr != nil {
		r.fileClosed()
		r.waitClosed()
		log.Printf("[recorder:%s] FAILED (the file could not be completed: %v) — partial file kept at %s",
			r.id, fileErr, r.path)
		return false
	}
	// Record the finalised file size + playback duration so the status
	// endpoint can hand them to mm-core (size_bytes / duration_ms).
	var sizeBytes int64
	if info, err := os.Stat(r.path); err == nil {
		sizeBytes = info.Size()
	}
	r.mu.Lock()
	durationMs := max(r.video.lastMs, r.audio.lastMs, 0)
	r.mu.Unlock()
	setRecordingMeta(r.id, sizeBytes, durationMs)
	r.fileClosed()
	r.waitClosed()
	log.Printf("[recorder:%s] finalised → %s", r.id, r.path)
	return true
}

// Open reports whether the recording is running or paused, and has neither ended nor failed.
func (r *WebMRecorder) Open() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return !r.closed && !r.over
}

// State reports the current state. Lock-protected.
func (r *WebMRecorder) State() RecordingState {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.state
}

// endedWell reports whether a recording that is not Open has a complete file. While that is
// still being closed its state says so already, but the last blocks can fail, so it waits.
func (r *WebMRecorder) endedWell() bool {
	if r.State() == RecordingFinished {
		r.waitClosed()
	}
	return r.State() == RecordingFinished
}

// Path is the output file path on disk.
func (r *WebMRecorder) Path() string { return r.path }

// VideoCodec is the codec of the video in its file.
func (r *WebMRecorder) VideoCodec() string {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.format == nil { // only in tests
		return ""
	}
	return r.format.codec()
}

// ID is the recording id passed at record-start (file name stem).
func (r *WebMRecorder) ID() string { return r.id }

// Source is what it records. A re-publish changes it (see moveTo).
func (r *WebMRecorder) Source() *WebRTCSource {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.source
}

// onPacket is the PacketHandler the source's fan-out calls.
// Packets are taken only while state == RecordingActive.
//
// Async mode: the fan-out goroutine's cost is one packet clone + one
// non-blocking channel send; a full queue drops the packet (counted)
// instead of stalling live delivery. The clone is mandatory: pion's
// rtp.Packet.Unmarshal aliases the track-read buffer, which the source
// reuses for the next packet — handing the pointer across goroutines
// without copying would corrupt frames.
//
// Inline mode: packets are taken and written one at a time, whichever track they are of.
func (r *WebMRecorder) onPacket(kind string, pkt *rtp.Packet) {
	if !r.async {
		r.inlineMu.Lock()
		defer r.inlineMu.Unlock() // also when writing panics (see safeDispatch)
	}
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return
	}
	if r.state != RecordingActive {
		r.mu.Unlock()
		return
	}
	// The section travels with the packet, so packets still queued ahead of a pause or a
	// move are written as what they are.
	item := recorderItem{kind: kind, pkt: pkt.Clone(), at: r.now(), section: r.section}
	if r.async {
		// Send under r.mu: markFailed/Finalise set closed=true under
		// the same mutex before closing the queue, so a send on a
		// closed channel is impossible by construction.
		select {
		case r.queue <- item:
			recorderQueueDepth.WithLabelValues(r.id).Inc()
		default:
			recorderDroppedPacketsTotal.Inc()
		}
		r.mu.Unlock()
		return
	}
	r.mu.Unlock()

	// Inline (legacy) path: assemble + write on the fan-out goroutine.
	// Cloned like the async path: the sample builder keeps packets past
	// this call, and the source reuses the buffer they alias.
	r.process(item)
}

// recorderKeyframeRequestInterval rate-limits the keyframe requests the
// recorder sends while it waits out a broken reference chain.
const recorderKeyframeRequestInterval = time.Second

func popSamples(b *samplebuilder.SampleBuilder) []*media.Sample {
	var out []*media.Sample
	for s := b.Pop(); s != nil; s = b.Pop() {
		out = append(out, s)
	}
	return out
}

// finishPictures returns the frames b still has: the last one, which waits for the packet after
// it, and those behind a packet that has not come. An empty packet from later than any repair
// makes b give them out in its ordinary way. Its number leaves room for one more packet: were it
// the very next, a last frame whose end is missing would seem to be complete.
//
// pion's Flush is meant for this. But when the last frame has two packets it (v4.2.14) counts past
// the end, and then looks through all 65,536 places again and again: a second of a whole
// processor for every recording that ends, with the recorder's lock held.
func finishPictures(b *samplebuilder.SampleBuilder, lastSeq uint16, lastTS uint32) []*media.Sample {
	const later = uint32(recorderVideoMaxDelay/time.Millisecond+1) * 90
	b.Push(&rtp.Packet{Header: rtp.Header{Version: 2, SequenceNumber: lastSeq + 2, Timestamp: lastTS + later}})
	return popSamples(b)
}

// anchorLocked puts track c on the file's timeline if item is its first packet of a
// section, and reports whether it was. Caller holds r.mu.
func (r *WebMRecorder) anchorLocked(c *trackClock, item recorderItem) bool {
	if c.section == item.section {
		return false
	}
	if r.atSection != item.section {
		// The first packet of the section, on either track, says where the section begins.
		// The other track then goes by its own arrival, however much later that is.
		r.endLookLocked(false)
		r.watch = soundWatch{}
		r.atSection = item.section
		r.zero = item.at
		if r.started {
			end := max(r.video.lastMs, r.audio.lastMs)
			if n := len(r.held); n > 0 {
				end = max(end, r.held[n-1].ms)
			}
			r.zero = item.at.Add(-time.Duration(end+recorderJoinGapMs) * time.Millisecond)
		} else {
			r.held = nil // from before a pause; the file begins after it
		}
	}
	c.anchor(item.section, item.pkt.Timestamp, item.at.Sub(r.zero).Milliseconds())
	return true
}

// startLocked makes ms the beginning of the file. Caller holds r.mu.
func (r *WebMRecorder) startLocked(ms int64) {
	r.started = true
	r.zero = r.zero.Add(time.Duration(ms) * time.Millisecond)
	r.video.ticks -= ms * r.video.rate
	r.audio.ticks -= ms * r.audio.rate
	for i := range r.held {
		r.held[i].ms -= ms
	}
	if !r.opened {
		r.lead = max(0, r.ranBefore+r.zero.Sub(r.runningSince))
	}
}

// Lead is how long the recording had been running before its file began.
func (r *WebMRecorder) Lead() time.Duration {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.lead
}

// takeSoundLocked returns the sound that can be written now: none until the file has
// started, and never what came before its beginning. Caller holds r.mu.
func (r *WebMRecorder) takeSoundLocked() []soundFrame {
	if !r.started {
		return nil
	}
	sound := r.held
	r.held = nil
	if !r.watch.since.IsZero() {
		sound, r.held = sound[:r.watch.from:r.watch.from], sound[r.watch.from:]
		r.watch.from = 0
	}
	for len(sound) > 0 && sound[0].ms < 0 {
		sound = sound[1:]
	}
	if n := len(sound); n > 0 {
		r.audio.lastMs = sound[n-1].ms
	}
	return sound
}

func (r *WebMRecorder) writeSound(sound []soundFrame) {
	r.mu.Lock()
	w := r.audioTrack
	r.mu.Unlock()
	if w == nil {
		return
	}
	for _, s := range sound {
		_, err := w.Write(true, s.ms, s.data)
		r.noteWriteResult("opus", err)
	}
}

// handleVideo feeds one RTP packet to the sample builder and writes every frame
// it completes. The packet must not be shared: the builder keeps it.
func (r *WebMRecorder) handleVideo(item recorderItem) {
	r.mu.Lock()
	if r.builder == nil {
		r.mu.Unlock()
		return
	}
	seq, ts := item.pkt.SequenceNumber, item.pkt.Timestamp
	first := r.anchorLocked(&r.video, item)
	if first {
		r.lastSeq, r.lastTS = seq, ts
		// The frames buffered before a pause or from another source can never complete,
		// and what follows needs a keyframe.
		r.builder = r.format.newBuilder()
		r.format.newSection()
		r.awaitKey = r.wroteKey
	}
	if len(item.pkt.Payload) > 0 && (first || int32(ts-r.lastTS) > 0) {
		// Only the first packet of a new picture tells how late the pictures are: the others,
		// repairs and filler carry the time of one that was sent before.
		r.watch.pictures.saw(item.at, r.video.lateOf(ts, item.at.Sub(r.zero).Milliseconds()))
	}
	r.lookLocked(item.at)
	if int16(seq-r.lastSeq) > 0 {
		r.lastSeq, r.lastTS = seq, ts
	}
	if len(item.pkt.Payload) == 0 {
		// Filler: padding with which the sender measures the line. The builder goes through the
		// packets up to the next marker before it looks at their times, so it would take filler
		// and the picture after it for one, and throw both away. Marked, it goes alone. It is
		// not left out, because its sequence numbers would then be missing.
		item.pkt.Marker = true
	}
	b := r.builder
	b.Push(item.pkt)
	samples := popSamples(b)
	r.mu.Unlock()
	r.writePictures(samples)
}

// writePictures writes completed frames in order, each through the gates in
// admitLocked.
func (r *WebMRecorder) writePictures(samples []*media.Sample) {
	for _, smp := range samples {
		r.mu.Lock()
		p, tsMs, write, askKey := r.admitLocked(smp)
		if write && r.soundOnly {
			r.mu.Unlock()
			r.end("the file began without a picture, and now there is one")
			return
		}
		var head *webm.TrackEntry
		var block []byte
		if write {
			if !r.opened {
				track := r.format.track()
				head = &track
			}
			block = r.format.block(p)
		}
		sound := r.takeSoundLocked() // what waited for this frame, if it begins the file
		src := r.source
		r.mu.Unlock()
		if p.refused != "" {
			r.giveUp(p.refused)
			return
		}
		if askKey && src != nil {
			// Never synchronously: inline mode runs on the fan-out
			// goroutine, which holds the source's read lock, and
			// RequestKeyframe takes it again.
			go src.RequestKeyframe()
		}
		if head != nil && !r.openFile(head) {
			return
		}
		r.mu.Lock()
		w := r.videoTrack
		r.mu.Unlock()
		if write && w != nil {
			_, err := w.Write(p.keyframe, tsMs, block)
			r.noteWriteResult("video", err)
		}
		r.writeSound(sound)
	}
}

// admitLocked decides whether a completed frame is written, and at which
// file time. Caller holds r.mu.
func (r *WebMRecorder) admitLocked(smp *media.Sample) (p picture, tsMs int64, write, askKey bool) {
	if len(smp.Data) == 0 {
		return p, 0, false, false
	}
	// Before anything else, so that pictures out of order are refused and not taken for late.
	p = r.format.inspect(smp)
	tsMs = r.video.place(smp.PacketTimestamp)
	if len(p.data) == 0 {
		return p, 0, false, false
	}

	// A frame at or before the last one written is a re-send that got this
	// far (the source drops most); writing it would put a block back in time.
	if r.wroteKey && tsMs <= r.video.lastMs {
		return p, 0, false, false
	}

	// Did a frame go missing before this one?
	broken := r.format.lost(smp)
	if p.keyframe {
		r.awaitKey = false
	} else if broken && r.wroteKey {
		r.awaitKey = true
	}
	if r.awaitKey && time.Since(r.lastKeyReq) >= recorderKeyframeRequestInterval {
		r.lastKeyReq = time.Now()
		askKey = true
	}

	// Keyframe-start gate: a file MUST begin on a keyframe. If the
	// first block written is an inter-frame (recording started — or was
	// paused/resumed — mid-GOP, before any keyframe), the decoder has no
	// reference and the whole VOD is undecodable from frame 1 (the reported
	// black screen). Drop every leading P-frame until the first keyframe,
	// which begins the file unless the sound already has.
	if !r.wroteKey {
		if !p.keyframe {
			return p, 0, false, askKey
		}
		r.wroteKey = true
		if !r.started {
			r.startLocked(tsMs)
			tsMs = 0
		}
	}
	if r.awaitKey {
		return p, 0, false, askKey
	}

	r.video.lastMs = tsMs
	return p, tsMs, true, askKey
}

// noteWriteResult tracks what the tracks say about a block. The muxer's own never say
// anything: they take a block and write it later, so the disk's errors come out in fileFailed.
//
// Any error increments the write-error counter; in async mode a streak of
// recorderWriteErrorThreshold consecutive failures flips the recording
// to RecordingFailed instead of logging forever (the pre-Phase-1
// behavior let a disk-full recording die silently and still be marked
// 'ready' by the control plane on stream end). Inline mode keeps the
// legacy log-only behavior.
func (r *WebMRecorder) noteWriteResult(track string, err error) {
	if err == nil {
		r.mu.Lock()
		r.writeErrStreak = 0
		r.mu.Unlock()
		return
	}
	recorderWriteErrorsTotal.Inc()
	log.Printf("[recorder:%s] %s write failed: %v", r.id, track, err)
	r.mu.Lock()
	r.writeErrStreak++
	streak := r.writeErrStreak
	async := r.async
	r.mu.Unlock()
	if async && streak >= recorderWriteErrorThreshold {
		// Async writes run exclusively on the writer goroutine.
		r.markFailed(fmt.Sprintf("%d consecutive write errors (last: %v)", streak, err), true)
	}
}

// handleOpus is much simpler — each RTP packet carries one complete
// Opus frame, no assembly needed.
func (r *WebMRecorder) handleOpus(item recorderItem) {
	r.mu.Lock()
	ts := item.pkt.Timestamp
	if !r.anchorLocked(&r.audio, item) && int32(ts-r.audio.rtp) <= 0 {
		// A duplicate or a late packet: its slot in the file has passed.
		r.mu.Unlock()
		return
	}
	late := r.audio.lateOf(ts, item.at.Sub(r.zero).Milliseconds())
	r.held = append(r.held, soundFrame{r.audio.place(ts), item.pkt.Payload})
	r.watchLocked(item.at, late)
	if !r.started && !r.awaitsPictureLocked(item.at) {
		r.startLocked(r.held[0].ms)
	}
	sound := r.takeSoundLocked()
	begin := len(sound) > 0 && !r.opened
	r.mu.Unlock()
	if begin && !r.openFile(nil) {
		return
	}
	r.writeSound(sound)
}

// watchLocked takes note of the sound that has just been put at the end of held, and of how late
// it is. Caller holds r.mu.
func (r *WebMRecorder) watchLocked(at time.Time, late int64) {
	w := &r.watch
	away := at.Sub(w.last)
	w.last = at
	if away.Milliseconds() > recorderMuteMs && !w.sound.since.IsZero() {
		// A look at an earlier gap that has seen no picture yet decides nothing. Then this one is
		// about both gaps.
		both := !w.since.IsZero() && w.pictures.since.IsZero()
		late -= r.endLookLocked(false)
		if before := w.sound.least(); late-before > recorderMuteMs {
			if both {
				before = w.before
			}
			w.since, w.from, w.first, w.before = at, len(r.held)-1, late, before
			w.sound, w.pictures = lateness{}, lateness{}
		}
	}
	w.sound.saw(at, late)
	if w.since.IsZero() {
		if at.Sub(w.pictures.since) < 2*latenessSpan {
			w.apart = w.sound.least() - w.pictures.least()
		}
		return
	}
	r.lookLocked(at)
}

// lookLocked ends the look at the sound after a gap when enough has arrived. Caller holds r.mu.
func (r *WebMRecorder) lookLocked(at time.Time) {
	w := &r.watch
	if w.since.IsZero() {
		return
	}
	looked := at.Sub(w.since)
	pictures := !w.pictures.since.IsZero()
	caughtUp := w.sound.least()-w.before <= recorderMuteMs
	alike := pictures && max(w.moved(), -w.moved()) <= recorderAlikeMs
	long := looked >= recorderMuteLookMax
	if caughtUp || alike || long || pictures && looked >= recorderMuteLook {
		r.endLookLocked(long)
	}
}

// endLookLocked decides about the sound being looked at, and returns by how much it moved it (ms).
// If the pictures are not as late as the sound, the sound's clock stood still, and it belongs that
// much later. If no picture has arrived since the gap, not even in a long look, there are few or
// none: then it was a mute if the gap was long and the sound is not catching up. A look that is cut
// short without a picture decides nothing. Caller holds r.mu.
func (r *WebMRecorder) endLookLocked(long bool) (muted int64) {
	w := &r.watch
	if w.since.IsZero() {
		return 0
	}
	w.since = time.Time{}
	if !w.pictures.since.IsZero() {
		if muted = w.moved(); muted <= recorderMuteMs {
			return 0
		}
	} else {
		muted = w.sound.least() - w.before
		if !long || muted <= recorderMuteAloneMs || w.first-w.sound.least() > recorderAlikeMs {
			return 0
		}
	}
	for i := w.from; i < len(r.held); i++ {
		r.held[i].ms += muted
	}
	r.audio.ticks += muted * r.audio.rate
	w.sound.now -= muted
	w.sound.before -= muted
	return muted
}

// awaitsPictureLocked reports whether a file that has not begun should still wait for a
// keyframe: only if there is video, and not for long. Caller holds r.mu.
func (r *WebMRecorder) awaitsPictureLocked(now time.Time) bool {
	hasVideo := r.video.section != 0 || (r.source != nil && r.source.VideoCodec() != "")
	return hasVideo && now.Sub(r.zero) < r.format.wait()
}
