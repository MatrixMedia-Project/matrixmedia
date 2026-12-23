// SPDX-License-Identifier: Apache-2.0
//
// How much of the machine the work on finished recordings may take. The same process relays
// the live streams.

package main

import (
	"bytes"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"
)

// fakeFFmpeg puts an ffmpeg in the PATH that writes one line per call to the returned file:
// "begin" and "end" with the kind, "picture" or "mp4", and in between its arguments. An mp4
// takes until the file "go" exists next to the log.
func fakeFFmpeg(t *testing.T) (logPath string) {
	t.Helper()
	bin := t.TempDir()
	logPath = filepath.Join(bin, "log")
	script := `#!/bin/sh
for last; do :; done
kind=picture
case "$last" in *.mp4.part) kind=mp4;; esac
echo "begin $kind" >> ` + logPath + `
echo "args $*" >> ` + logPath + `
/bin/sleep 0.05
while [ $kind = mp4 ] && [ ! -e ` + bin + `/go ]; do /bin/sleep 0.02; done
echo made > "$last"
echo "end $kind" >> ` + logPath + `
`
	for name, body := range map[string]string{"ffmpeg": script, "ffprobe": "#!/bin/sh\necho 640x480\n"} {
		if err := os.WriteFile(filepath.Join(bin, name), []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("PATH", bin)
	return logPath
}

// letMP4sFinish lets every mp4 of fakeFFmpeg end.
func letMP4sFinish(t *testing.T, logPath string) { writeFiles(t, filepath.Dir(logPath), "go") }

// callsIn returns the lines of a fakeFFmpeg log.
func callsIn(t *testing.T, logPath string) []string {
	t.Helper()
	raw, err := os.ReadFile(logPath)
	if err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	return strings.Split(strings.TrimSpace(string(raw)), "\n")
}

// valueOf is what follows an option in args; "" without it.
func valueOf(args []string, option string) string {
	if i := slices.Index(args, option); i >= 0 && i+1 < len(args) {
		return args[i+1]
	}
	return ""
}

func TestFFmpegIsToldHowManyThreadsToUse(t *testing.T) {
	for env, want := range map[string]string{
		"": "2", "1": "1", "6": "6",
		"0": "2", "-3": "2", "2.5": "2", "many": "2", // 0 means "all" to ffmpeg
	} {
		t.Run("set to "+env, func(t *testing.T) {
			logPath := fakeFFmpeg(t)
			letMP4sFinish(t, logPath)
			dir := t.TempDir()
			writeFiles(t, dir, "T_rec1.webm")
			t.Cleanup(func() { forgetRecording("T_rec1") })
			t.Setenv("MM_TRANSCODE_THREADS", env)

			var logged bytes.Buffer
			old := log.Writer()
			log.SetOutput(&logged)
			completeRecording("T_rec1", filepath.Join(dir, "T_rec1.webm"))
			log.SetOutput(old)
			calls := callsIn(t, logPath)
			if len(calls) != 6 {
				t.Fatalf("calls: %q, want a picture and an mp4", calls)
			}
			for i, encoder := range map[int]string{1: "1", 4: want} {
				args := strings.Fields(calls[i])
				input := slices.Index(args, "-i")
				if got := valueOf(args[:input], "-threads"); got != "1" {
					t.Errorf("%s: %q threads decode, want 1", calls[i-1], got)
				}
				if got := valueOf(args, "-filter_threads"); got != "1" {
					t.Errorf("%s: %q threads scale, want 1", calls[i-1], got)
				}
				if got := valueOf(args[input:], "-threads"); got != encoder {
					t.Errorf("%s: %q threads encode, want %s", calls[i-1], got, encoder)
				}
			}
			invalid := env != "" && env != want
			if got := strings.Contains(logged.String(), "MM_TRANSCODE_THREADS"); got != invalid {
				t.Errorf("logged: %v, want %v: %s", got, invalid, &logged)
			}
		})
	}
}

// x264 writes the settings it runs with into the video: the threads it really has.
func TestTheEncoderRunsWithTwoThreads(t *testing.T) {
	dir := t.TempDir()
	webm := makeTestWebM(t, dir)
	t.Cleanup(func() { forgetRecording("rec_test") })
	if err := transcodeToMP4("rec_test", webm); err != nil {
		t.Fatal(err)
	}
	mp4, err := os.ReadFile(filepath.Join(dir, "rec_test.mp4"))
	if err != nil {
		t.Fatal(err)
	}
	_, settings, _ := strings.Cut(string(mp4), " threads=")
	settings = settings[:min(len(settings), 40)]
	if !strings.HasPrefix(settings, "2 lookahead_threads=1 ") {
		t.Errorf("x264 ran with threads=%q, want 2 lookahead_threads=1", settings)
	}
}

// Several streams end together. Their pictures do not wait for a conversion, which can take
// an hour, and still there is never more than one of each at a time.
func TestRecordingsThatEndTogetherAreWorkedOnOneByOne(t *testing.T) {
	logPath := fakeFFmpeg(t)
	dir := t.TempDir()
	const recordings = 5
	var all sync.WaitGroup
	for i := range recordings {
		id := fmt.Sprintf("T_end%d", i)
		writeFiles(t, dir, id+".webm")
		t.Cleanup(func() { forgetRecording(id) })
		all.Go(func() { completeRecording(id, filepath.Join(dir, id+".webm")) })
	}
	waitFor(t, "every picture, while the first conversion still runs", func() bool {
		pictures := 0
		for _, name := range filesIn(t, dir) {
			if strings.HasSuffix(name, ".jpg") {
				pictures++
			}
		}
		return pictures == recordings
	})
	time.Sleep(100 * time.Millisecond) // the last one gets in line for its conversion
	letMP4sFinish(t, logPath)
	all.Wait()

	running, made := map[string]int{}, map[string]int{}
	for _, line := range callsIn(t, logPath) {
		what, kind, _ := strings.Cut(line, " ")
		switch what {
		case "begin":
			if running[kind]++; running[kind] > 1 {
				t.Errorf("%d of %q at once", running[kind], kind)
			}
		case "end":
			running[kind]--
			made[kind]++
		}
	}
	if made["picture"] != recordings || made["mp4"] != recordings {
		t.Errorf("made %v, want %d of each", made, recordings)
	}
}
