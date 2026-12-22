// SPDX-License-Identifier: Apache-2.0
//
// MP4 rendition of finalised recordings. The .webm written by
// WebMRecorder stays the source of truth; transcodeToMP4 derives an
// H.264/AAC faststart MP4 sibling so AVPlayer / ExoPlayer / <video>
// can play VOD natively. Runs async after Finalise (like the
// thumbnail); mm-core polls GET /api/recordings/{id}/mp4 and owns
// the mm_recordings.mp4_status column.

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

// One ffmpeg transcode at a time — stream-ends are rare and the box
// also relays live media; never fork N x264 encoders concurrently.
var transcodeSem = make(chan struct{}, 1)

var (
	transcodeMu     sync.Mutex
	transcodeStates = map[string]string{}       // recording id → pending|ready|failed
	recordingMeta   = map[string]recMetaEntry{} // recording id → finalised size+duration
)

// recMetaEntry carries the measured size + playback duration of a finalised
// recording so the status endpoint can hand them to mm-core (which persists
// size_bytes / duration_ms — they were NULL because mm-switch never reported
// them and mm-core's mark-ready UPDATE left them unset).
type recMetaEntry struct {
	sizeBytes  int64
	durationMs int64
}

func setTranscodeState(id, st string) {
	transcodeMu.Lock()
	transcodeStates[id] = st
	transcodeMu.Unlock()
}

// setRecordingMeta records the finalised file size + duration for `id`.
func setRecordingMeta(id string, sizeBytes, durationMs int64) {
	transcodeMu.Lock()
	recordingMeta[id] = recMetaEntry{sizeBytes: sizeBytes, durationMs: durationMs}
	transcodeMu.Unlock()
}

// recordingMetaFor returns the finalised size+duration if known.
func recordingMetaFor(id string) (recMetaEntry, bool) {
	transcodeMu.Lock()
	m, ok := recordingMeta[id]
	transcodeMu.Unlock()
	return m, ok
}

// forgetRecording drops what is remembered about a recording whose files are gone.
func forgetRecording(id string) {
	transcodeMu.Lock()
	delete(transcodeStates, id)
	delete(recordingMeta, id)
	transcodeMu.Unlock()
}

// transcodeState resolves via the in-memory map first, then falls
// back to disk so status survives an mm-switch restart.
func transcodeState(id string) string { return transcodeStateIn(recordingsDir, id) }

func transcodeStateIn(dir, id string) string {
	transcodeMu.Lock()
	st, ok := transcodeStates[id]
	transcodeMu.Unlock()
	if ok {
		return st
	}
	base := filepath.Join(dir, id)
	if fi, err := os.Stat(base + ".mp4"); err == nil && fi.Size() > 0 {
		return "ready"
	}
	if _, err := os.Stat(base + ".mp4.part"); err == nil {
		return "pending"
	}
	return "unknown"
}

func transcodeTimeout() time.Duration {
	if v := os.Getenv("MM_TRANSCODE_TIMEOUT_MIN"); v != "" {
		if n, err := strconv.Atoi(v); err == nil && n > 0 {
			return time.Duration(n) * time.Minute
		}
	}
	return 60 * time.Minute
}

// pictureSize is a width and height in pixels; the zero value means "not known".
type pictureSize struct{ w, h int }

// probeLargestPicture reads the sizes of a recording's pictures. VP8 changes its size only
// at a keyframe, so only those are decoded. Not known when that fails.
func probeLargestPicture(ctx context.Context, webmPath string) pictureSize {
	out, err := exec.CommandContext(ctx, "ffprobe",
		"-v", "error",
		"-threads", "1",
		"-skip_frame", "nokey",
		"-select_streams", "v:0",
		"-show_entries", "frame=width,height",
		"-of", "csv=p=0:s=x",
		webmPath,
	).Output()
	if err != nil {
		log.Printf("[transcode] picture sizes of %s not known, the mp4 takes the first one: %v",
			filepath.Base(webmPath), err)
		return pictureSize{}
	}
	return largestPicture(string(out))
}

// largestPicture picks from "WxH" lines the size with the most pixels, made even as yuv420p
// needs. Of equally large ones, such as a phone held upright and then turned, it takes the
// one shown longest.
func largestPicture(probed string) pictureSize {
	var best pictureSize
	seen := map[pictureSize]int{}
	var order []pictureSize
	for line := range strings.Lines(probed) {
		w, h, _ := strings.Cut(strings.Trim(line, "x\r\n "), "x")
		width, errW := strconv.Atoi(w)
		height, errH := strconv.Atoi(h)
		if errW != nil || errH != nil || width < 2 || height < 2 {
			continue
		}
		size := pictureSize{width &^ 1, height &^ 1}
		if seen[size] == 0 {
			order = append(order, size)
		}
		seen[size]++
	}
	for _, size := range order {
		pixels, most := size.w*size.h, best.w*best.h
		if pixels > most || (pixels == most && seen[size] > seen[best]) {
			best = size
		}
	}
	return best
}

// mp4PictureFilter fits every picture into one size without stretching it, with black bars
// where its shape differs. An MP4 has one size: left alone, ffmpeg takes that of the first
// picture, and a WebRTC stream starts small and grows.
func mp4PictureFilter(size pictureSize) string {
	if size == (pictureSize{}) {
		return "scale=trunc(iw/2)*2:trunc(ih/2)*2"
	}
	return fmt.Sprintf("scale=%[1]d:%[2]d:force_original_aspect_ratio=decrease:force_divisible_by=2,"+
		"pad=%[1]d:%[2]d:(ow-iw)/2:(oh-ih)/2,setsar=1", size.w, size.h)
}

// transcodeToMP4 derives {id}.mp4 from webmPath. Writes to a .part
// temp file and renames on success so nginx never serves a torso.
func transcodeToMP4(id, webmPath string) error {
	mp4Path := strings.TrimSuffix(webmPath, ".webm") + ".mp4"
	tmpPath := mp4Path + ".part"
	setTranscodeState(id, "pending")
	transcodeSem <- struct{}{}
	defer func() { <-transcodeSem }()

	ctx, cancel := context.WithTimeout(context.Background(), transcodeTimeout())
	defer cancel()
	cmd := exec.CommandContext(ctx, "ffmpeg",
		"-loglevel", "error", "-y",
		"-i", webmPath,
		"-c:v", "libx264", "-preset", "veryfast", "-crf", "23",
		"-pix_fmt", "yuv420p",
		"-vf", mp4PictureFilter(probeLargestPicture(ctx, webmPath)),
		// Every picture once and at its own time. A recording has no frame rate; ffmpeg would
		// guess one, up to 1000, and fill it up with copies.
		"-fps_mode", "vfr", "-enc_time_base", "1:1000",
		// The H.264 level is worked out from this rate, not from the guessed one.
		"-x264-params", "fps=60",
		"-c:a", "aac", "-b:a", "128k", "-ar", "48000",
		"-movflags", "+faststart",
		"-f", "mp4",
		tmpPath,
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		os.Remove(tmpPath)
		setTranscodeState(id, "failed")
		return fmt.Errorf("ffmpeg mp4: %v: %s", err, strings.TrimSpace(string(out)))
	}
	fi, statErr := os.Stat(tmpPath)
	if statErr != nil || fi.Size() == 0 {
		os.Remove(tmpPath)
		setTranscodeState(id, "failed")
		return fmt.Errorf("ffmpeg mp4: produced no output")
	}
	if err := os.Rename(tmpPath, mp4Path); err != nil {
		os.Remove(tmpPath)
		setTranscodeState(id, "failed")
		return fmt.Errorf("ffmpeg mp4: rename: %w", err)
	}
	setTranscodeState(id, "ready")
	log.Printf("[transcode:%s] mp4 ready → %s (%d bytes)", id, mp4Path, fi.Size())
	return nil
}

// removeUnfinishedMP4s deletes the partial files of conversions that a restart cut off.
// While such a file exists, its recording reads "pending" though nothing works on it;
// without it, "unknown", and mm-core can ask for the conversion again (handleConvertToMP4).
// Only for the start, before anything converts.
func removeUnfinishedMP4s(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return // no recordings here, a relay for example
	}
	for _, e := range entries {
		id, isPart := strings.CutSuffix(e.Name(), ".mp4.part")
		if !isPart || !validRecordingID(id) || !e.Type().IsRegular() {
			continue
		}
		if err := os.Remove(filepath.Join(dir, e.Name())); err != nil {
			log.Printf("[transcode:%s] could not remove the unfinished mp4: %v", id, err)
			continue
		}
		log.Printf("[transcode:%s] removed an mp4 left unfinished by a restart", id)
	}
}

// POST /api/recordings/{id}/mp4 — convert a recording to MP4 again. For one whose status is
// "unknown": a restart cut its conversion off. No body.
//
//	202 {"id", "status": "pending"}: the conversion is queued or running already or from now
//	    on; follow it with GET on the same path
//	200 {"id", "status": "ready"}: there is an MP4 already, nothing was started
//	400 not a recording id
//	404 {"error": "no_recording"}: there is no .webm to convert
//	409 {"error": "recording_in_use"}: still being recorded, or being deleted
//
// A build without this route answers 405.
func handleConvertToMP4(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validRecordingID(id) {
		http.Error(w, `{"error":"bad recording id"}`, http.StatusBadRequest)
		return
	}
	reply := func(code int, status string) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(code)
		_ = json.NewEncoder(w).Encode(map[string]string{"id": id, "status": status})
	}
	release, ok := recordingsInUse.holdAlone(id)
	if !ok {
		if transcodeState(id) == "pending" {
			reply(http.StatusAccepted, "pending")
			return
		}
		http.Error(w, `{"error":"recording_in_use"}`, http.StatusConflict)
		return
	}
	webmPath := filepath.Join(recordingsDir, id+".webm")
	if fi, err := os.Stat(filepath.Join(recordingsDir, id+".mp4")); err == nil && fi.Size() > 0 {
		release()
		reply(http.StatusOK, "ready")
		return
	}
	if fi, err := os.Lstat(webmPath); err != nil || !fi.Mode().IsRegular() {
		release()
		http.Error(w, `{"error":"no_recording"}`, http.StatusNotFound)
		return
	}
	// Before the answer, so that the caller's next status request reads "pending".
	setTranscodeState(id, "pending")
	go func() {
		defer release()
		if err := transcodeToMP4(id, webmPath); err != nil {
			log.Printf("[transcode:%s] mp4 transcode failed: %v", id, err)
		}
	}()
	reply(http.StatusAccepted, "pending")
}
