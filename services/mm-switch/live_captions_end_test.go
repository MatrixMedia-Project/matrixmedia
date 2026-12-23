// SPDX-License-Identifier: Apache-2.0
//
// The last words of a recording. A line of captions is stored when it has stopped changing,
// so when the recording or the captions end there is usually one that is not stored yet.

package main

import (
	"fmt"
	"net/http"
	"os"
	"strings"
	"sync"
	"testing"
	"time"
)

// recordWithCaptions records id on stream-1 with captions on. The last thing said, "goodbye"
// from 0 to 6 s, is still pending.
func recordWithCaptions(t *testing.T, id string) *captionTap {
	t.Helper()
	recordOnStream1(t, id)
	tap := captionsOn(t)
	tap.transcribe = &scriptTranscriber{texts: []string{"goodbye", "goodbye", "goodbye"}}
	tap.processWindow(make([]byte, 6*captionPCMBytesPerSec), 0)
	return tap
}

// expectGoodbye fails unless a finalise answered with captions that have the last words once.
func expectGoodbye(t *testing.T, code int, body map[string]any) {
	t.Helper()
	vtt, _ := body["live_vtt"].(map[string]any)
	if code != http.StatusOK || vtt == nil {
		t.Fatalf("finalise: %d %v, want captions with the last words", code, body)
	}
	raw, err := os.ReadFile(vtt["storage_key"].(string))
	if err != nil {
		t.Fatal(err)
	}
	if want := "WEBVTT\n\n00:00:00.000 --> 00:00:06.000\ngoodbye\n\n"; string(raw) != want {
		t.Errorf("captions:\n%s\nwant:\n%s", raw, want)
	}
}

func TestTheLastWordsOfARecordingAreStored(t *testing.T) {
	t.Setenv("PATH", "") // nothing is converted
	dir := useRecordingsDir(t)
	tap := recordWithCaptions(t, "W_rec1")
	defer mediaSwitch.StopCaptionTap("stream-1")
	code, body := finaliseStream1(t, "")
	expectGoodbye(t, code, body)

	// For the viewers the line goes on: it is not final twice, nor before its time.
	tap.mu.Lock()
	pending, finals := tap.pending, len(tap.finals)
	tap.mu.Unlock()
	if pending != "goodbye" || finals != 0 {
		t.Errorf("after the recording: %q is pending, %d final lines; want goodbye and none", pending, finals)
	}
	tap.processWindow(make([]byte, 6*captionPCMBytesPerSec), 3)
	tap.processWindow(make([]byte, 6*captionPCMBytesPerSec), 6)
	if raw, _ := os.ReadFile(liveFinalsPath("W_rec1")); len(tap.finals) != 1 || strings.Count(string(raw), "goodbye") != 1 {
		t.Errorf("%d final lines for the viewers, and stored:\n%s\nwant one each", len(tap.finals), raw)
	}
	waitDeleted(t, dir, "W_rec1")
}

// The recording ends while the captions are being turned off: it waits for the last words. They
// are stored once, also when the captions are turned on again at the same moment.
func TestTheLastWordsAreStoredWhenBothEndTogether(t *testing.T) {
	t.Setenv("PATH", "")
	dir := useRecordingsDir(t)
	turn := func(on bool) {
		call(t, roleServer, "POST", "/api/sources/stream-1/captions", fmt.Sprintf(`{"on":%v}`, on))
	}
	// offOnASlowDisk is in the middle of turning the captions off until the disk goes on.
	offOnASlowDisk := func(t *testing.T, id string, meanwhile func()) {
		t.Helper()
		tap := recordWithCaptions(t, id)
		tap.fileMu.Lock()
		var both sync.WaitGroup
		both.Go(func() { turn(false) })
		waitFor(t, "the captions to be stored", func() bool {
			if tap.mu.TryLock() {
				tap.mu.Unlock()
				return false
			}
			return true
		})
		both.Go(meanwhile)
		time.Sleep(200 * time.Millisecond)
		tap.fileMu.Unlock()
		both.Wait()
	}
	t.Run("the recording waits for a slow disk", func(t *testing.T) {
		var code int
		var body map[string]any
		offOnASlowDisk(t, "W_rec2", func() { code, body = finaliseStream1(t, "") })
		expectGoodbye(t, code, body)
		waitDeleted(t, dir, "W_rec2")
	})
	t.Run("turned on again on a slow disk", func(t *testing.T) {
		offOnASlowDisk(t, "W_rec3", func() { turn(true) })
		code, body := finaliseStream1(t, "")
		expectGoodbye(t, code, body)
		mediaSwitch.StopCaptionTap("stream-1")
		waitDeleted(t, dir, "W_rec3")
	})
	t.Run("at any moment", func(t *testing.T) {
		for i := range 100 {
			recordWithCaptions(t, "W_rec4")
			var toggles sync.WaitGroup
			for _, on := range []bool{false, true} {
				toggles.Go(func() {
					time.Sleep(time.Duration(i) * 10 * time.Microsecond)
					turn(on)
				})
			}
			code, body := finaliseStream1(t, "")
			expectGoodbye(t, code, body)
			toggles.Wait()
			mediaSwitch.StopCaptionTap("stream-1")
			waitDeleted(t, dir, "W_rec4")
		}
	})
}
