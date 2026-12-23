// SPDX-License-Identifier: Apache-2.0
//
// The picture size of the MP4. A WebRTC stream starts small and grows once the bandwidth
// estimate allows it, and a phone can be turned, so one recording holds several sizes.

package main

import (
	"bytes"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestTheMP4SizeIsTheLargestPicture(t *testing.T) {
	for _, tc := range []struct {
		name, probed string
		want         pictureSize
	}{
		{"one size", "640x480\n640x480\n", pictureSize{640, 480}},
		{"grows", "240x360\n240x360\n240x360\n480x720\n", pictureSize{480, 720}},
		{"shrinks again", "240x360\n480x720\n240x360\n240x360\n", pictureSize{480, 720}},
		{"turned: the one shown longest", "480x720\n720x480\n720x480\n", pictureSize{720, 480}},
		{"turned, equally long: the first", "480x720\n720x480\n", pictureSize{480, 720}},
		{"odd sizes become even", "321x241\n", pictureSize{320, 240}},
		{"extra separators and other lines", "\n640x480x\nN/AxN/A\nx\n", pictureSize{640, 480}},
		{"nothing usable", "\n0x0\n1x1\nabc\n", pictureSize{}},
		{"no picture", "", pictureSize{}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := largestPicture(tc.probed); got != tc.want {
				t.Fatalf("largestPicture(%q) = %v, want %v", tc.probed, got, tc.want)
			}
		})
	}
}

// makeSizesWebM joins one second of a single colour per size into one VP8/Opus WebM whose
// picture size changes on the way, as a recording's does.
func makeSizesWebM(t *testing.T, dir string, sizes ...string) string {
	t.Helper()
	for _, bin := range []string{"ffmpeg", "ffprobe"} {
		if _, err := exec.LookPath(bin); err != nil {
			t.Skip(bin + " not installed")
		}
	}
	var list strings.Builder
	for i, size := range sizes {
		part := filepath.Join(dir, fmt.Sprintf("part%d.webm", i))
		runFFmpeg(t, "-f", "lavfi", "-i", "color=c=white:duration=1:rate=15:size="+size,
			"-f", "lavfi", "-i", "sine=frequency=440:duration=1",
			"-c:v", "libvpx", "-b:v", "200k", "-c:a", "libopus", part)
		fmt.Fprintf(&list, "file '%s'\n", part)
	}
	listPath := filepath.Join(dir, "parts.txt")
	if err := os.WriteFile(listPath, []byte(list.String()), 0o600); err != nil {
		t.Fatal(err)
	}
	out := filepath.Join(dir, "rec_sizes.webm")
	runFFmpeg(t, "-f", "concat", "-safe", "0", "-i", listPath, "-c", "copy", out)
	return out
}

func abs(x int) int { return max(x, -x) }

func runFFmpeg(t *testing.T, args ...string) []byte {
	t.Helper()
	cmd := exec.Command("ffmpeg", append([]string{"-loglevel", "error", "-y"}, args...)...)
	var stderr strings.Builder
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("ffmpeg %v: %v: %s", args, err, stderr.String())
	}
	return out
}

func TestTheMP4KeepsTheLargestPictureOfARecording(t *testing.T) {
	for _, tc := range []struct {
		name  string
		sizes []string
		want  pictureSize
		// The part of the picture that is not black, at the end of the recording.
		shown pictureSize
	}{
		{"grows", []string{"120x180", "240x360"}, pictureSize{240, 360}, pictureSize{240, 360}},
		{"shrinks at the end", []string{"240x360", "120x180"}, pictureSize{240, 360}, pictureSize{240, 360}},
		{"turned to landscape", []string{"240x360", "360x240"}, pictureSize{240, 360}, pictureSize{240, 160}},
		{"one size", []string{"320x240"}, pictureSize{320, 240}, pictureSize{320, 240}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			webm := makeSizesWebM(t, dir, tc.sizes...)
			if err := transcodeToMP4("rec_sizes", webm); err != nil {
				t.Fatal(err)
			}
			mp4 := filepath.Join(dir, "rec_sizes.mp4")

			out, err := exec.Command("ffprobe", "-v", "error", "-select_streams", "v",
				"-show_entries", "frame=width,height", "-of", "csv=p=0:s=x", mp4).Output()
			if err != nil {
				t.Fatal(err)
			}
			pictures := strings.Fields(string(out))
			if want := 15 * len(tc.sizes); len(pictures) < want-1 || len(pictures) > want+1 {
				t.Errorf("%d pictures, want about %d", len(pictures), want)
			}
			want := fmt.Sprintf("%dx%d", tc.want.w, tc.want.h)
			for i, p := range pictures {
				if strings.TrimSuffix(p, "x") != want {
					t.Fatalf("picture %d is %s, want %s", i, p, want)
				}
			}

			// The last picture as grey bytes: white where the recording is, black around it.
			grey := runFFmpeg(t, "-sseof", "-0.3", "-i", mp4, "-frames:v", "1",
				"-f", "rawvideo", "-pix_fmt", "gray", "-")
			if len(grey) != tc.want.w*tc.want.h {
				t.Fatalf("last picture has %d bytes, want %d", len(grey), tc.want.w*tc.want.h)
			}
			row, col := 0, 0
			for x := range tc.want.w {
				if grey[tc.want.h/2*tc.want.w+x] > 128 {
					row++
				}
			}
			for y := range tc.want.h {
				if grey[y*tc.want.w+tc.want.w/2] > 128 {
					col++
				}
			}
			if abs(row-tc.shown.w) > 4 || abs(col-tc.shown.h) > 4 {
				t.Errorf("the recording fills %dx%d of the last picture, want %dx%d", row, col, tc.shown.w, tc.shown.h)
			}
		})
	}
}

// Without the sizes the MP4 is made as before: a smaller picture is better than none.
func TestAnMP4IsMadeWhenTheSizesCannotBeRead(t *testing.T) {
	if got := mp4PictureFilter(pictureSize{}); got != "scale=trunc(iw/2)*2:trunc(ih/2)*2" {
		t.Fatalf("filter = %q", got)
	}
	if got := probeLargestPicture(t.Context(), filepath.Join(t.TempDir(), "missing.webm")); got != (pictureSize{}) {
		t.Fatalf("size of a missing file = %v", got)
	}
}

// Reading the sizes is a small part of a conversion. If it hangs, it must not use up the
// hour of the conversion, and what it has found until then still counts.
func TestReadingTheSizesHasItsOwnTimeLimit(t *testing.T) {
	bin := t.TempDir()
	// The last line is cut off by the end: 1920x1080 it was going to be.
	script := "#!/bin/sh\necho 320x240\necho 360x480\nprintf 1920x108\nexec /bin/sleep 30\n"
	if err := os.WriteFile(filepath.Join(bin, "ffprobe"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin)
	old := pictureSizesLimit
	pictureSizesLimit = 500 * time.Millisecond
	defer func() { pictureSizesLimit = old }()

	begin := time.Now()
	got := probeLargestPicture(t.Context(), "any.webm")
	if took := time.Since(begin); took > 10*time.Second {
		t.Errorf("gave up after %s", took)
	}
	if want := (pictureSize{360, 480}); got != want {
		t.Errorf("size = %v, want the largest one read so far, %v", got, want)
	}
}

// dropDefaultDuration takes the frame rate out of a WebM that ffmpeg wrote: the recorder
// writes none. The element (ID 23 E3 83, one byte of length) becomes a Void one as long.
func dropDefaultDuration(t *testing.T, path string) {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	for {
		i := bytes.Index(data[:min(len(data), 4096)], []byte{0x23, 0xE3, 0x83})
		if i < 0 {
			break
		}
		n := int(data[i+3] & 0x7F)
		clear(data[i : i+4+n])
		data[i], data[i+1] = 0xEC, byte(0x80|(n+2))
	}
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
}

// A recording has no frame rate: pictures come when the network delivers them. ffmpeg then
// guesses one, up to 1000 per second, and fills it up with copies of the same picture.
func TestTheMP4HasThePicturesOfTheRecordingAtTheirTimes(t *testing.T) {
	for _, bin := range []string{"ffmpeg", "ffprobe"} {
		if _, err := exec.LookPath(bin); err != nil {
			t.Skip(bin + " not installed")
		}
	}
	dir := t.TempDir()
	webm := filepath.Join(dir, "rec_times.webm")
	// About 30 pictures per second at random times, none for a second in the middle.
	runFFmpeg(t, "-f", "lavfi", "-i", "testsrc2=duration=4:rate=1000:size=160x120",
		"-f", "lavfi", "-i", "sine=frequency=440:duration=4",
		"-vf", "select='lt(random(0),0.03)*not(between(n,1500,2499))'",
		"-fps_mode", "passthrough", "-c:v", "libvpx", "-b:v", "200k", "-c:a", "libopus", webm)
	dropDefaultDuration(t, webm)
	if err := transcodeToMP4("rec_times", webm); err != nil {
		t.Fatal(err)
	}
	times := func(path string) []float64 {
		out, err := exec.Command("ffprobe", "-v", "error", "-select_streams", "v",
			"-show_entries", "frame=pts_time", "-of", "csv=p=0", path).Output()
		if err != nil {
			t.Fatal(err)
		}
		var at []float64
		for line := range strings.Lines(string(out)) {
			if s, err := strconv.ParseFloat(strings.Trim(line, ",\r\n "), 64); err == nil {
				at = append(at, s)
			}
		}
		return at
	}
	recorded, made := times(webm), times(filepath.Join(dir, "rec_times.mp4"))
	if len(recorded) < 50 || len(made) != len(recorded) {
		t.Fatalf("%d pictures recorded, %d in the mp4, want the same number", len(recorded), len(made))
	}
	for i := range recorded {
		if d := (made[i] - made[0]) - (recorded[i] - recorded[0]); d > 0.002 || d < -0.002 {
			t.Fatalf("picture %d is at %.3f s in the mp4, %.3f s in the recording", i, made[i], recorded[i])
		}
	}
	// The level tells a player how fast its decoder must be. From a guessed rate of 1000
	// it comes out so high that a phone may refuse the file (ffmpeg 6, which the image has).
	out, err := exec.Command("ffprobe", "-v", "error", "-select_streams", "v",
		"-show_entries", "stream=level", "-of", "csv=p=0", filepath.Join(dir, "rec_times.mp4")).Output()
	if err != nil {
		t.Fatal(err)
	}
	if level, err := strconv.Atoi(strings.Trim(string(out), ",\r\n ")); err != nil || level > 20 {
		t.Errorf("H.264 level of a 160x120 mp4 = %q, want at most 20", out)
	}
}
