// SPDX-License-Identifier: Apache-2.0
//
// Recordings of H.264, which OBS sends: what is in the file, and when it begins and ends.

package main

import (
	"encoding/binary"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/at-wat/ebml-go"
	"github.com/at-wat/ebml-go/webm"
	"github.com/pion/rtp"
)

// The first byte of a slice says that it is the first of its picture, and its kind.
const (
	sliceP = 0xC0
	sliceB = 0xA0
	sliceI = 0x88
)

// h264 captures a picture every 40 ms in [from, to) as OBS sends it: a keyframe has its
// parameter sets in packets of their own in front of it, and every picture is in two fragments.
// keyAt are the captures that are keyframes; params is an entry of h264Real.
func (h *host) h264(t *testing.T, params, from, to int, keyAt ...int) []arrival {
	var out []arrival
	for ms := from; ms < to; ms += 40 {
		key := slices.Contains(keyAt, ms)
		send := func(last bool, payload []byte) {
			h.videoSeq++
			out = append(out, arrival{ms, "video", &rtp.Packet{
				Header: rtp.Header{Version: 2, PayloadType: 102, SSRC: 1, Marker: last,
					SequenceNumber: h.videoSeq, Timestamp: h.videoRTP + uint32(ms)*90},
				Payload: payload,
			}, ms, key})
		}
		kind, slice := byte(h264NALTypeSlice), byte(sliceP)
		if key {
			kind, slice = h264NALTypeIDR, sliceI
			send(false, unhex(t, h264Real[params].sps))
			send(false, unhex(t, h264Real[params].pps))
		}
		send(false, binary.BigEndian.AppendUint32([]byte{0x40 | h264NALFUA, 0x80 | kind, slice}, uint32(ms)))
		send(true, []byte{0x40 | h264NALFUA, 0x40 | kind, 0x80})
	}
	return out
}

// h264File is what is in a finished recording.
type h264File struct {
	docType  string
	video    *webm.TrackEntry // nil without one
	pictures map[int]int      // capture (ms) to place (ms)
	sounds   map[int]int
	inBand   []int // the captures that carry parameter sets
}

func readH264File(t *testing.T, path string) h264File {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	var file struct {
		Header  webm.EBMLHeader `ebml:"EBML"`
		Segment webm.Segment    `ebml:"Segment"`
	}
	if err := ebml.Unmarshal(f, &file); err != nil {
		t.Fatalf("reading the recording: %v", err)
	}
	out := h264File{docType: file.Header.DocType, pictures: map[int]int{}, sounds: map[int]int{}}
	for i, tr := range file.Segment.Tracks.TrackEntry {
		if tr.TrackType == 1 {
			out.video = &file.Segment.Tracks.TrackEntry[i]
		}
	}
	for _, c := range file.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			at := int(c.Timecode) + int(b.Timecode)
			if b.TrackNumber == 2 {
				out.sounds[int(binary.BigEndian.Uint32(b.Data[0][1:5]))] = at
				continue
			}
			captured, sets := -1, false
			for _, nal := range h264NALs(b.Data[0]) {
				switch nal[0] & 0x1F {
				case h264NALTypeSPS, h264NALTypePPS:
					sets = true
				default:
					if captured >= 0 || len(nal) != 7 {
						t.Fatalf("a picture is not what was sent: %x", b.Data[0])
					}
					captured = int(binary.BigEndian.Uint32(nal[2:6]))
					if key := nal[0]&0x1F == h264NALTypeIDR; key != b.Keyframe {
						t.Errorf("picture %d: keyframe %t, marked as %t", captured, key, b.Keyframe)
					}
				}
			}
			out.pictures[captured] = at
			if sets {
				out.inBand = append(out.inBand, captured)
			}
		}
	}
	return out
}

func (r *recordingRig) finishH264() h264File {
	r.t.Helper()
	r.rec.Finalise()
	return readH264File(r.t, r.rec.Path())
}

// expectNone fails when a capture of [from, to) is in the file.
func expectNone(t *testing.T, what string, got map[int]int, from, to int) {
	t.Helper()
	for ms, at := range got {
		if ms >= from && ms < to {
			t.Errorf("%s of %d ms is in the file, at %d ms", what, ms, at)
			return
		}
	}
}

func TestAnH264RecordingBeginsWithItsFirstFullPicture(t *testing.T) {
	r := newRecordingRig(t, "video/H264")
	h := &host{videoRTP: 4_294_900_000, audioRTP: 99}
	// Recording begins in the middle of the broadcast, and the encoder's keyframes are rare.
	r.deliver(h.audio(0, 12000), h.h264(t, 0, 0, 12000, 9000))
	f := r.finishH264()
	if f.docType != "matroska" || f.video == nil || f.video.CodecID != "V_MPEG4/ISO/AVC" {
		t.Fatalf("the file is %q with video %+v", f.docType, f.video)
	}
	if got := fmt.Sprintf("%x", f.video.CodecPrivate); got != h264Real[0].avcC {
		t.Errorf("the head of the file has %s", got)
	}
	if v := f.video.Video; v.PixelWidth != 854 || v.PixelHeight != 480 {
		t.Errorf("the head of the file says %dx%d", v.PixelWidth, v.PixelHeight)
	}
	again := &host{}
	expectAll(t, "picture", f.pictures, again.h264(t, 0, 9000, 12000))
	expectAll(t, "sound", f.sounds, again.audio(9000, 12000))
	expectNone(t, "a picture", f.pictures, 0, 9000)
	expectNone(t, "sound", f.sounds, 0, 9000)
	if f.pictures[9000] != 0 || f.sounds[9000] != 0 || f.pictures[11000] != 2000 || len(f.inBand) != 0 {
		t.Errorf("first picture at %d, its sound at %d, the one 2 s later at %d; parameter sets at %v",
			f.pictures[9000], f.sounds[9000], f.pictures[11000], f.inBand)
	}
}

func TestLostH264PacketsCostThePicturesThatNeedThem(t *testing.T) {
	h := &host{videoSeq: 65_520}
	sent := h.h264(t, 0, 0, 8000, 0, 2000, 4000, 6000)
	drop := func(captured, nth int) {
		for i, a := range sent {
			if a.captured == captured {
				sent = slices.Delete(sent, i+nth, i+nth+1)
				return
			}
		}
	}
	drop(1000, 1) // the end of a picture
	drop(3000, 0) // the beginning of one
	drop(4000, 2) // the beginning of a keyframe
	for i := range sent {
		if sent[i].captured == 7000 { // late, but repaired
			sent[i].atMs += 100
		}
	}
	r := newRecordingRig(t, "video/H264")
	r.deliver(h.audio(0, 8000), sent)
	f := r.finishH264()
	again := &host{}
	for _, whole := range [][2]int{{0, 1000}, {2000, 3000}, {6000, 8000}} {
		expectAll(t, "picture", f.pictures, again.h264(t, 0, whole[0], whole[1]))
	}
	for _, broken := range [][2]int{{1000, 2000}, {3000, 6000}} {
		expectNone(t, "a picture that cannot be decoded", f.pictures, broken[0], broken[1])
	}
	expectAll(t, "sound", f.sounds, again.audio(0, 8000))
}

func TestAPausedH264RecordingGoesOnWithAFullPicture(t *testing.T) {
	r := newRecordingRig(t, "video/H264")
	h := &host{}
	r.deliver(h.audio(0, 2000), h.h264(t, 0, 0, 2000, 0))
	r.rec.Pause()
	r.deliver(h.audio(2000, 7000), h.h264(t, 0, 2000, 7000, 4000))
	r.rec.Resume()
	r.deliver(h.audio(7000, 10000), h.h264(t, 0, 7000, 10000, 8000))
	f := r.finishH264()
	again := &host{}
	// Whether the last picture before the pause was complete, nobody can tell any more.
	expectAll(t, "picture", f.pictures, append(again.h264(t, 0, 0, 1960), again.h264(t, 0, 8000, 10000)...))
	expectNone(t, "a picture", f.pictures, 2000, 8000)
	expectNone(t, "sound", f.sounds, 2000, 7000)
	if d := f.pictures[8000] - f.sounds[8000]; d != 0 {
		t.Errorf("after the pause the picture is %d ms behind the sound", d)
	}
	if gap := f.sounds[7000] - f.sounds[1980]; gap > 100 {
		t.Errorf("the pause is in the file: %d ms", gap)
	}
	if len(f.inBand) != 0 {
		t.Errorf("parameter sets at %v, although they never changed", f.inBand)
	}
}

func TestAnH264RecordingGoesOnAfterARepublish(t *testing.T) {
	for _, tc := range []struct {
		name   string
		params int
		inBand []int
	}{
		{"with the same settings", 0, nil},
		// Every keyframe from then on: a player may begin at any of them.
		{"with another size", 1, []int{6000, 8000}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := newRecordingRig(t, "video/H264")
			a, b := &host{videoRTP: 1}, &host{videoRTP: 3_000_000_000, videoSeq: 500}
			r.deliver(a.audio(0, 4000), a.h264(t, 0, 0, 4000, 0, 2000))
			next := newTestWebRTCSource("sync")
			setCodec(next, "video/H264")
			r.rec.moveTo(next)
			r.src = next
			r.deliver(b.audio(6000, 10000), b.h264(t, tc.params, 6000, 10000, 6000, 8000))
			if st := r.rec.State(); st != RecordingActive {
				t.Fatalf("state %s, want recording", st)
			}
			f := r.finishH264()
			again := &host{}
			expectAll(t, "picture", f.pictures, append(again.h264(t, 0, 0, 3960), again.h264(t, 0, 6000, 10000)...))
			if !slices.Equal(f.inBand, tc.inBand) {
				t.Errorf("parameter sets at %v, want %v", f.inBand, tc.inBand)
			}
		})
	}
}

// Somebody goes on with the phone after OBS, or the other way round.
func TestARecordingEndsWellWhenTheCodecChanges(t *testing.T) {
	for _, mode := range []string{recorderModeInline, recorderModeAsync} {
		for _, codecs := range [][2]string{{"video/H264", "video/VP8"}, {"video/VP8", "video/H264"}} {
			t.Run(mode+" "+codecs[0], func(t *testing.T) {
				t.Setenv("PATH", "") // nothing is converted
				r := newRecordingRig(t, codecs[0])
				if mode == recorderModeAsync {
					r.rec.Finalise()
					t.Setenv(recorderIsolationEnv, mode)
					r.rec = newTestRecorder(t, r.src, "sync-async")
				}
				pictures := func(h *host, codec string, from, to int) []arrival {
					if codec == "video/H264" {
						return h.h264(t, 0, from, to, from)
					}
					return h.video(from, to, from)
				}
				r.deliver(pictures(&host{}, codecs[0], 0, 2000))
				next := newTestWebRTCSource("sync")
				setCodec(next, codecs[1])
				r.rec.moveTo(next)
				r.src = next
				r.deliver(pictures(&host{}, codecs[1], 5000, 6000))
				waitForState(t, r.rec, RecordingFinished)
				if r.rec.Open() || r.rec.Resume() {
					t.Error("it can still be gone on with")
				}
				r.rec.waitClosed()
				got := 0
				if codecs[0] == "video/H264" {
					f := readH264File(t, r.rec.Path())
					expectNone(t, "a picture", f.pictures, 2000, 10000)
					got = len(f.pictures)
				} else {
					p, _ := r.finish()
					expectNone(t, "a picture", p, 2000, 10000)
					got = len(p)
				}
				if got != 50 {
					t.Errorf("%d pictures of 50 from before the change", got)
				}
			})
		}
	}
}

func h264OnStream1(t *testing.T) *WebRTCSource {
	t.Helper()
	setSwitch(NewMediaSwitch())
	src := newTestWebRTCSource("stream-1")
	setCodec(src, "video/H264")
	mediaSwitch.AddSource("stream-1", src)
	return src
}

func TestAPressAfterTheCodecChangedStartsTheNextPart(t *testing.T) {
	t.Setenv("PATH", "")
	dir := useRecordingsDir(t)
	src := h264OnStream1(t)
	code, body := startRecording(t, "S_rec1")
	if code != http.StatusOK || body["video_codec"] != "H264" {
		t.Fatalf("an H.264 stream: %d %v", code, body)
	}
	for _, a := range (&host{}).h264(t, 0, 0, 400, 0) {
		src.ingest(&seqWindow{}, "video", a.pkt)
	}
	if code, _ := call(t, roleServer, "DELETE", "/api/sources/stream-1/record", ""); code != http.StatusOK {
		t.Fatalf("pause: %d", code)
	}
	phone := newTestWebRTCSource("stream-1")
	setCodec(phone, "video/VP8")
	mediaSwitch.ReplaceProgramme("stream-1", phone)
	// Not 200 for a recording that would end with the first packet.
	if code, body := startRecording(t, "S_rec1"); code != http.StatusConflict || body["error"] != "recording_exists" {
		t.Fatalf("a press for the part before: %d %v, want 409 recording_exists", code, body)
	}
	if code, body := startRecording(t, "S_rec2"); code != http.StatusOK || body["video_codec"] != "VP8" {
		t.Fatalf("a press for the next part: %d %v", code, body)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
	waitDeleted(t, dir, "S_rec2")
}

func TestPicturesOutOfOrderAreRefused(t *testing.T) {
	bFrame := func(ms int, seq uint16) *rtp.Packet {
		return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: 1, Marker: true, SequenceNumber: seq,
			Timestamp: uint32(ms) * 90}, Payload: []byte{0x01, sliceB, 0, 0, 0, 0, 0x80}}
	}
	t.Run("known before the press", func(t *testing.T) {
		dir := useRecordingsDir(t)
		src := h264OnStream1(t)
		src.ingest(&seqWindow{}, "video", bFrame(0, 1))
		code, body := startRecording(t, "S_rec1")
		if code != http.StatusUnprocessableEntity || body["error"] != "b_frames" {
			t.Fatalf("answered %d %v, want 422 b_frames", code, body)
		}
		if st, left := recorderState(t, "stream-1"), filesIn(t, dir); st != "none" || len(left) != 0 {
			t.Fatalf("recorder %s, files %v", st, left)
		}
		waitDeleted(t, dir, "S_rec1")
	})
	for _, begun := range []bool{false, true} {
		t.Run(fmt.Sprintf("after the press, file begun: %t", begun), func(t *testing.T) {
			dir := useRecordingsDir(t)
			src := h264OnStream1(t)
			if code, body := startRecording(t, "S_rec1"); code != http.StatusOK {
				t.Fatalf("answered %d %v", code, body)
			}
			rec := mediaSwitch.GetRecorder("stream-1")
			h, win := &host{}, &seqWindow{}
			var sent []arrival
			if begun {
				sent = h.h264(t, 0, 0, 400, 0)
			}
			for _, a := range sent {
				src.ingest(win, "video", a.pkt)
			}
			src.ingest(win, "video", bFrame(480, h.videoSeq+1))
			src.ingest(win, "video", bFrame(440, h.videoSeq+2))
			waitForState(t, rec, RecordingFailed)
			rec.waitClosed()
			if left := filesIn(t, dir); (len(left) != 0) != begun {
				t.Errorf("files %v", left)
			}
			if begun {
				f := readH264File(t, rec.Path())
				expectAll(t, "picture", f.pictures, sent)
			}
			// mm-core asks for the next part, and is told that there will be none.
			if code, body := startRecording(t, "S_rec2"); code != 422 || body["error"] != "b_frames" {
				t.Errorf("the next part: %d %v, want 422 b_frames", code, body)
			}
			waitDeleted(t, dir, "S_rec1")
		})
	}
}

// Without a picture that can be decoded the sound is kept. A picture that comes after all does
// not fit into a file that has no place for it, so it begins the next part.
func TestAnH264RecordingWithoutAFullPictureKeepsTheSound(t *testing.T) {
	for _, late := range []bool{false, true} {
		t.Run(fmt.Sprintf("a picture comes late: %t", late), func(t *testing.T) {
			t.Setenv("PATH", "")
			r := newRecordingRig(t, "video/H264")
			h := &host{}
			var keys []int
			if late {
				keys = []int{40000}
			}
			r.deliver(h.audio(0, 41000), h.h264(t, 0, 0, 41000, keys...))
			if st := r.rec.State(); (st == RecordingFinished) != late {
				t.Fatalf("state %s", st)
			}
			f := r.finishH264()
			if f.video != nil || len(f.pictures) != 0 {
				t.Errorf("video %+v with %d pictures", f.video, len(f.pictures))
			}
			expectAll(t, "sound", f.sounds, (&host{}).audio(0, 39900))
		})
	}
	t.Run("the end comes before", func(t *testing.T) {
		t.Setenv("PATH", "")
		r := newRecordingRig(t, "video/H264")
		h := &host{}
		r.deliver(h.audio(0, 3000), h.h264(t, 0, 0, 3000))
		f := r.finishH264()
		expectAll(t, "sound", f.sounds, (&host{}).audio(0, 3000))
	})
	t.Run("nothing comes at all", func(t *testing.T) {
		t.Setenv("PATH", "")
		r := newRecordingRig(t, "video/H264")
		f := r.finishH264()
		if f.video != nil || len(f.sounds) != 0 {
			t.Errorf("a file with %+v", f)
		}
	})
}

// OBS is connected, but its video is not here yet.
func TestAPressWaitsForTheVideoOfAnEncoder(t *testing.T) {
	dir := useRecordingsDir(t)
	setSwitch(NewMediaSwitch())
	src := newTestWebRTCSource("stream-1")
	src.whip = true
	mediaSwitch.AddSource("stream-1", src)
	go func() { time.Sleep(200 * time.Millisecond); setCodec(src, "video/H264") }()
	if code, body := startRecording(t, "S_rec1"); code != http.StatusOK || body["video_codec"] != "H264" {
		t.Fatalf("answered %d %v, want H264", code, body)
	}
	if s := mediaSwitch.ListSources()[0]; s.VideoCodec != "H264" || !s.WHIP {
		t.Errorf("the source list says %q, WHIP %t", s.VideoCodec, s.WHIP)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
}

// Captions count from the press on record, and the file begins later, with its first picture.
func TestCaptionsAreWhereTheSoundIsAlthoughTheFileBeginsLate(t *testing.T) {
	dir := useRecordingsDir(t)
	r := newRecordingRig(t, "video/H264")
	h := &host{}
	r.deliver(h.audio(0, 2000), h.h264(t, 0, 0, 2000))
	r.nowMs = 2000
	r.rec.Pause() // two seconds until here, and no picture
	r.nowMs = 9000
	r.rec.Resume()
	r.deliver(h.audio(9000, 12000), h.h264(t, 0, 9000, 12000, 10000))
	f := r.finishH264()
	if f.sounds[10000] != 0 {
		t.Fatalf("the file begins with %v", f.sounds)
	}
	lead := r.rec.Lead()
	if d := (lead - 3*time.Second).Abs(); d > 50*time.Millisecond {
		t.Errorf("the recording ran for %s before the file began, want 3s", lead)
	}

	// Said before the file, across its beginning, and after it.
	lines := `{"window":{"start":0,"end":60,"epoch":0}}
{"t0":0,"t1":2.5,"text":"before"}
{"t0":2.5,"t1":4,"text":"across"}
{"t0":5,"t1":6,"text":"after"}
`
	if err := os.WriteFile(filepath.Join(dir, "C_rec1.live.json"), []byte(lines), 0o644); err != nil {
		t.Fatal(err)
	}
	key, err := renderLiveVTT("C_rec1", 3*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	vtt, err := os.ReadFile(key)
	if err != nil {
		t.Fatal(err)
	}
	want := "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nacross\n\n00:00:02.000 --> 00:00:03.000\nafter\n\n"
	if string(vtt) != want {
		t.Errorf("captions:\n%s\nwant:\n%s", vtt, want)
	}

	// VP8 begins its file at once, so nothing is moved.
	v := newRecordingRig(t, "video/VP8")
	hv := &host{}
	v.deliver(hv.audio(0, 2000), hv.video(0, 2000, 400))
	v.rec.Finalise()
	if lead := v.rec.Lead(); lead != 0 {
		t.Errorf("a VP8 recording has a lead of %s", lead)
	}
}

// The library's own way to end took a second of a whole processor for these (see finishPictures).
func TestARecordingEndsQuickly(t *testing.T) {
	t.Setenv("PATH", "")
	best := time.Hour
	for range 5 { // the computer may be busy with something else
		r := newRecordingRig(t, "video/H264")
		h := &host{}
		r.deliver(h.audio(0, 1000), h.h264(t, 0, 0, 1000, 0)) // two packets a picture
		begun := time.Now()
		r.rec.Finalise()
		best = min(best, time.Since(begun))
	}
	if best > 300*time.Millisecond {
		t.Errorf("closing a recording of a second took %s", best)
	}
}

// The end came before the last packet: half a picture is none.
func TestAnIncompleteLastPictureIsNotInTheFile(t *testing.T) {
	for _, whole := range []bool{true, false} {
		t.Setenv("PATH", "")
		r := newRecordingRig(t, "video/H264")
		h := &host{}
		r.deliver(h.audio(0, 1000), h.h264(t, 0, 0, 1000, 0))
		// A picture of two slices, each in a packet of its own.
		slice := func(first byte, last bool) *rtp.Packet {
			h.videoSeq++
			return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: 1, SequenceNumber: h.videoSeq, Timestamp: 1000 * 90,
				Marker: last}, Payload: append(binary.BigEndian.AppendUint32([]byte{0x41, first}, 1000), 0x80)}
		}
		r.nowMs = 1000
		r.src.fanout("video", slice(sliceP, whole))
		f := r.finishH264()
		if _, there := f.pictures[1000]; there != whole || len(f.pictures) < 25 {
			t.Errorf("last picture complete: %t, in the file: %t, of %d", whole, there, len(f.pictures))
		}
	}
}
