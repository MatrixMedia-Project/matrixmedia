// SPDX-License-Identifier: Apache-2.0
//
// How long a conversion may take. It runs with two threads next to the live streams, so the
// hour that was once enough for every recording is not enough for a long one.

package main

import (
	"bytes"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestTheTimeLimitOfAConversionGrowsWithTheRecording(t *testing.T) {
	const minute = 60_000 // ms
	for _, tc := range []struct {
		name       string
		durationMs int64
		env        string
		want       time.Duration
	}{
		{"nothing", 0, "", time.Hour},
		{"twenty minutes", 20 * minute, "", time.Hour},
		{"half an hour", 30 * minute, "", 90 * time.Minute},
		{"twelve hours", 12 * 60 * minute, "", 36 * time.Hour},
		{"not known", -1, "", 36 * time.Hour},
		{"fixed, for a short one", minute, "90", 90 * time.Minute},
		{"fixed, for a long one", 12 * 60 * minute, "90", 90 * time.Minute},
		{"fixed, shorter than an hour", 12 * 60 * minute, "5", 5 * time.Minute},
		{"not a limit", 30 * minute, "0", 90 * time.Minute},
		{"not a number", 30 * minute, "2h", 90 * time.Minute},
	} {
		t.Setenv("MM_TRANSCODE_TIMEOUT_MIN", tc.env)
		if got := transcodeTimeout(tc.durationMs); got != tc.want {
			t.Errorf("%s: %s, want %s", tc.name, got, tc.want)
		}
	}
}

// The length is known when the conversion begins, whether this process wrote the recording or
// finds it after a restart.
func TestTheLengthIsKnownBeforeTheConversion(t *testing.T) {
	const twoHours = 7_200_000
	for _, tc := range []struct {
		name      string
		recorded  bool   // by this process
		webmTimes string // what ffprobe reads from the .webm
		limit     string
	}{
		{"recorded just now", true, "exit 1", "6h0m0s"},
		{"after a restart", false, "echo 0.02; echo 7200.0; echo 7199.98", "6h0m0s"},
		// The MP4 tells the length afterwards.
		{"after a restart, unreadable", false, "exit 1", "36h0m0s"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := useRecordingsDir(t)
			logPath := fakeFFmpeg(t)
			letMP4sFinish(t, logPath)
			script := "#!/bin/sh\ncase \"$*\" in\n*pts_time*) " + tc.webmTimes + ";;\n*format=duration*) echo 7200.0;;\n*) echo 640x480;;\nesac\n"
			if err := os.WriteFile(filepath.Join(filepath.Dir(logPath), "ffprobe"), []byte(script), 0o755); err != nil {
				t.Fatal(err)
			}
			writeFiles(t, dir, "L_rec1.webm")
			t.Cleanup(func() { forgetRecording("L_rec1") })
			if tc.recorded {
				setRecordingMeta("L_rec1", 1, twoHours) // as closeFile does
			}

			var logged bytes.Buffer
			old := log.Writer()
			log.SetOutput(&logged)
			code, _ := call(t, roleServer, "POST", "/api/recordings/L_rec1/mp4", "")
			waitFor(t, "the end of the conversion", func() bool { return transcodeState("L_rec1") != "pending" })
			log.SetOutput(old)
			if code != http.StatusAccepted || !strings.Contains(logged.String(), "for at most "+tc.limit) {
				t.Errorf("answered %d, want 202 and a limit of %s:\n%s", code, tc.limit, &logged)
			}
			if body := mp4Status(t, "L_rec1"); body["status"] != "ready" || body["duration_ms"] != float64(twoHours) {
				t.Errorf("%v, want ready with duration_ms=%d", body, twoHours)
			}
			waitDeleted(t, dir, "L_rec1")
		})
	}
}

func TestAConversionEndsAtItsTimeLimit(t *testing.T) {
	fakeFFmpeg(t) // its mp4 takes until it is told to finish
	dir := t.TempDir()
	writeFiles(t, dir, "L_rec2.webm")
	begin := time.Now()
	if err := convertToMP4("L_rec2", filepath.Join(dir, "L_rec2.webm"), 500*time.Millisecond); err == nil {
		t.Error("a conversion that never ends was a success")
	}
	if took := time.Since(begin); took > 10*time.Second {
		t.Errorf("it was stopped after %s", took)
	}
	if left := filesIn(t, dir); len(left) != 1 {
		t.Errorf("files %v, want only the .webm", left)
	}
}
