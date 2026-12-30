// SPDX-License-Identifier: Apache-2.0
//
// The MP4 of an H.264 recording: the very pictures that the encoder sent, or, where an MP4 cannot
// hold them as they are, encoded ones.

package main

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/at-wat/ebml-go"
	"github.com/pion/rtp"
	"github.com/pion/rtp/codecs"
)

// h264Clip is a real broadcast: pictures with their times, made by x264 with the settings that
// our guide wants in OBS.
type h264Clip struct {
	params  h264Params
	frames  []h264Frame
	seconds int
}

type h264Frame struct {
	ms   int
	key  bool
	nals [][]byte
}

func makeH264Clip(t *testing.T, size string, seconds int, extra ...string) h264Clip {
	t.Helper()
	needFFmpeg(t)
	path := filepath.Join(t.TempDir(), "clip.mkv")
	args := []string{"-f", "lavfi", "-i", fmt.Sprintf("testsrc2=size=%s:rate=30:duration=%d", size, seconds),
		"-c:v", "libx264", "-preset", "veryfast", "-g", "60"}
	if len(extra) == 0 {
		extra = []string{"-profile:v", "baseline", "-tune", "zerolatency", "-bf", "0", "-pix_fmt", "yuv420p"}
	}
	runFFmpeg(t, append(append(args, extra...), path)...)
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var doc webmDoc
	if err := ebml.Unmarshal(bytes.NewReader(raw), &doc, ebml.WithIgnoreUnknown(true)); err != nil {
		t.Fatal(err)
	}
	clip := h264Clip{seconds: seconds}
	head := doc.Segment.Tracks.TrackEntry[0].CodecPrivate[6:]
	next := func() []byte {
		n := int(binary.BigEndian.Uint16(head))
		nal := head[2 : 2+n]
		head = head[2+n:]
		return nal
	}
	sps := next()
	head = head[1:]
	clip.params = clip.params.with(sps).with(next())
	for _, c := range doc.Segment.Cluster {
		for _, b := range c.SimpleBlock {
			clip.frames = append(clip.frames, h264Frame{int(c.Timecode) + int(b.Timecode), b.Keyframe, h264NALs(b.Data[0])})
		}
	}
	if len(clip.frames) != 30*seconds {
		t.Fatalf("the clip has %d pictures", len(clip.frames))
	}
	return clip
}

// sendClips broadcasts the clips one after the other, each from a publisher of its own, with
// sound, into a recording with this id, and finalises it. It returns the path of the recording.
func sendClips(t *testing.T, id string, clips ...h264Clip) string {
	t.Helper()
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	src := h264OnStream1(t)
	if code, body := startRecording(t, id); code != http.StatusOK {
		t.Fatalf("record start: %d %v", code, body)
	}
	rec := mediaSwitch.GetRecorder("stream-1")
	begin, nowMs := time.Now(), 0
	rec.mu.Lock()
	rec.now = func() time.Time { return begin.Add(time.Duration(nowMs) * time.Millisecond) }
	rec.mu.Unlock()
	const annexB = "\x00\x00\x00\x01"
	for i, clip := range clips {
		if i > 0 {
			src = newTestWebRTCSource("stream-1")
			setCodec(src, "video/H264")
			mediaSwitch.ReplaceProgramme("stream-1", src)
		}
		from := nowMs + 50
		sound := (&host{}).silence(clip.seconds * 1000)
		payloader := &codecs.H264Payloader{}
		seq := uint16(0)
		for _, f := range clip.frames {
			for len(sound) > 0 && sound[0].atMs <= f.ms {
				nowMs = from + sound[0].atMs
				src.fanout("audio", sound[0].pkt)
				sound = sound[1:]
			}
			nowMs = from + f.ms
			var stream []byte
			if f.key {
				for _, set := range [][]h264ParamSet{clip.params.sps, clip.params.pps} {
					stream = append(append(stream, annexB...), set[0].nal...)
				}
			}
			for _, nal := range f.nals {
				stream = append(append(stream, annexB...), nal...)
			}
			parts := payloader.Payload(1200, stream)
			for i, p := range parts {
				seq++
				src.fanout("video", &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: 1, Marker: i == len(parts)-1,
					SequenceNumber: seq, Timestamp: uint32(f.ms * 90)}, Payload: p})
			}
		}
	}
	rec.Finalise()
	mediaSwitch.UnregisterRecorder("stream-1", rec)
	return rec.Path()
}

// silence is Opus that a decoder understands, in 20 ms frames.
func (h *host) silence(ms int) []arrival {
	out := h.audio(0, ms)
	for i := range out {
		out[i].pkt.Payload = []byte{0xF8, 0xFF, 0xFE}
	}
	return out
}

// pictureHashes is a hash of every picture as a player shows it.
func pictureHashes(t *testing.T, path string) []string {
	t.Helper()
	var hashes []string
	for line := range strings.Lines(string(runFFmpeg(t, "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
		"-f", "framemd5", "-"))) {
		if !strings.HasPrefix(line, "#") {
			hashes = append(hashes, strings.TrimSpace(line[strings.LastIndex(line, ",")+1:]))
		}
	}
	return hashes
}

func waitForMP4(t *testing.T, id, want string) string {
	t.Helper()
	deadline := time.Now().Add(60 * time.Second)
	for {
		if st := transcodeState(id); st != "pending" {
			if st != want {
				t.Fatalf("the MP4 is %s, want %s", st, want)
			}
			return filepath.Join(recordingsDir, id+".mp4")
		}
		if time.Now().After(deadline) {
			t.Fatal("no MP4 after a minute")
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func TestTheMP4HasTheVeryPicturesOfTheEncoder(t *testing.T) {
	for name, settings := range map[string][]string{
		"as our guide says":          nil,
		"as many encoders are set":   {"-profile:v", "high", "-bf", "0", "-refs", "3", "-pix_fmt", "yuv420p"},
		"several slices per picture": {"-profile:v", "main", "-bf", "0", "-x264-params", "slices=4", "-pix_fmt", "yuv420p"},
	} {
		t.Run(name, func(t *testing.T) { testTheMP4HasTheVeryPictures(t, makeH264Clip(t, "854x480", 4, settings...)) })
	}
}

func testTheMP4HasTheVeryPictures(t *testing.T, clip h264Clip) {
	dir := useRecordingsDir(t)
	raw := sendClips(t, "S_rec1", clip)
	mp4 := waitForMP4(t, "S_rec1", "ready")

	sent, inRaw, inMP4 := pictureHashes(t, writeAnnexB(t, clip)), pictureHashes(t, raw), pictureHashes(t, mp4)
	if len(sent) != 120 || !slices.Equal(sent, inRaw) || !slices.Equal(sent, inMP4) {
		t.Errorf("%d pictures sent, %d in the recording, %d in the MP4, or not the same ones", len(sent), len(inRaw), len(inMP4))
	}
	for _, path := range []string{raw, mp4} {
		if got := strings.TrimSpace(string(probe(t, path, "stream=codec_name,width,height"))); got != "h264,854,480\nopus" &&
			got != "h264,854,480\naac" {
			t.Errorf("%s: ffprobe says %q", filepath.Base(path), got)
		}
	}
	// Every picture is decoded when it is shown, one after the other.
	var before float64 = -1
	for line := range strings.Lines(string(runProbe(t, "-select_streams", "v:0", "-show_entries", "packet=pts_time,dts_time",
		"-of", "csv=p=0", mp4))) {
		var pts, dts float64
		if _, err := fmt.Sscanf(strings.TrimRight(strings.TrimSpace(line), ","), "%f,%f", &pts, &dts); err != nil {
			t.Fatalf("%q: %v", line, err)
		}
		if pts != dts || pts <= before {
			t.Fatalf("a picture is shown at %f, decoded at %f, after one at %f", pts, dts, before)
		}
		before = pts
	}
	if !picturesFitMP4(t.Context(), "S_rec1", raw) {
		t.Error("the pictures were encoded, not copied")
	}
	if body := mp4Status(t, "S_rec1"); body["status"] != "ready" || body["duration_ms"].(float64) < 3900 {
		t.Errorf("status %v", body)
	}
	waitDeleted(t, dir, "S_rec1")
}

// writeAnnexB writes the clip as the encoder made it.
func writeAnnexB(t *testing.T, clip h264Clip) string {
	t.Helper()
	const start = "\x00\x00\x00\x01"
	out := []byte(start + clip.params.sps[0].nal + start + clip.params.pps[0].nal)
	for _, f := range clip.frames {
		for _, nal := range f.nals {
			out = append(append(out, start...), nal...)
		}
	}
	path := filepath.Join(t.TempDir(), "sent.h264")
	if err := os.WriteFile(path, out, 0o644); err != nil {
		t.Fatal(err)
	}
	return path
}

func runProbe(t *testing.T, args ...string) []byte {
	t.Helper()
	out, err := exec.Command("ffprobe", append([]string{"-v", "error"}, args...)...).Output()
	if err != nil {
		t.Fatalf("ffprobe %v: %v", args, err)
	}
	return out
}

// An MP4 has one size and one set of parameters.
func TestTheMP4IsEncodedWhenThePicturesChange(t *testing.T) {
	small, large := makeH264Clip(t, "320x240", 2), makeH264Clip(t, "640x360", 2)
	other := makeH264Clip(t, "320x240", 2, "-profile:v", "high", "-bf", "0", "-refs", "2", "-pix_fmt", "yuv420p")
	rich := makeH264Clip(t, "320x240", 2, "-profile:v", "high444", "-bf", "0", "-pix_fmt", "yuv444p")
	for _, tc := range []struct {
		name  string
		clips []h264Clip
		size  string
	}{
		{"the size grows", []h264Clip{small, large}, "640,360"},
		{"the size stays, the settings do not", []h264Clip{small, other}, "320,240"},
		{"and back again", []h264Clip{small, other, small}, "320,240"},
		{"colours that few players know", []h264Clip{rich}, "320,240"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := useRecordingsDir(t)
			raw := sendClips(t, "S_rec1", tc.clips...)
			mp4 := waitForMP4(t, "S_rec1", "ready")
			if picturesFitMP4(t.Context(), "S_rec1", raw) {
				t.Error("the pictures were copied")
			}
			want := "h264," + tc.size + ",yuv420p"
			if got := strings.TrimSpace(string(runProbe(t, "-select_streams", "v:0", "-show_entries",
				"stream=codec_name,width,height,pix_fmt", "-of", "csv=p=0", mp4))); got != want {
				t.Errorf("the MP4 is %s, want %s", got, want)
			}
			// Whether the last picture before a re-publish was complete, nobody can tell any more.
			if n, want := len(pictureHashes(t, mp4)), 60*len(tc.clips)-(len(tc.clips)-1); n != want {
				t.Errorf("%d pictures, want %d", n, want)
			}
			waitDeleted(t, dir, "S_rec1")
		})
	}
}

func TestARecordingWithoutPicturesStillGetsAnMP4(t *testing.T) {
	needFFmpeg(t)
	dir := useRecordingsDir(t)
	t.Setenv(recorderIsolationEnv, recorderModeInline)
	src := h264OnStream1(t)
	if code, body := startRecording(t, "S_rec1"); code != http.StatusOK {
		t.Fatalf("record start: %d %v", code, body)
	}
	for _, a := range (&host{}).silence(2000) {
		src.fanout("audio", a.pkt)
	}
	mediaSwitch.GetRecorder("stream-1").Finalise()
	mp4 := waitForMP4(t, "S_rec1", "ready")
	if got := strings.TrimSpace(string(probe(t, mp4, "stream=codec_name"))); got != "aac" {
		t.Errorf("the MP4 has %q", got)
	}
	mediaSwitch.RemoveSource("stream-1")
	waitDeleted(t, dir, "S_rec1")
}
