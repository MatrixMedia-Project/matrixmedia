// SPDX-License-Identifier: Apache-2.0
//
// MP4 rendition of finalised recordings. The .webm written by
// WebMRecorder stays the source of truth; transcodeToMP4 derives an
// H.264/AAC faststart MP4 sibling so AVPlayer / ExoPlayer / <video>
// can play VOD natively. Pictures that are H.264 already (from OBS) are
// copied into it, all others are encoded. Runs async after Finalise, together with the
// preview picture; mm-core polls GET /api/recordings/{id}/mp4 and owns
// the mm_recordings.mp4_status column. What a restart cut off is made
// when mm-core asks for it (POST on the same path).

package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"math"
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

// One preview picture at a time, for the same reason: several streams may end together, and
// after a restart mm-core may ask for many recordings at once. Not transcodeSem, because the
// picture is wanted right away and a conversion can take hours. It is one thread for at
// most 30 seconds, so at any time all recordings together get one conversion
// (transcodeThreads) and that.
var thumbnailSem = make(chan struct{}, 1)

var (
	transcodeMu     sync.Mutex
	transcodeStates = map[string]string{}       // recording id → pending|ready|failed
	recordingMeta   = map[string]recMetaEntry{} // recording id → finalised size+duration
)

// recMetaEntry carries the measured size + playback duration of a finalised
// recording so the status endpoint can hand them to mm-core (which persists
// size_bytes / duration_ms — they were NULL because mm-switch never reported
// them and mm-core's mark-ready UPDATE left them unset). -1 is a value that could not be
// read from the files.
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

// measureRecording finds out size and duration of a recording this process did not write
// itself, because of a restart. The size is that of the .webm. A .webm written live has no
// duration in its header, so the MP4's is taken; only with scan, because it reads the whole
// file (about a second per GB from memory), is the .webm searched for its last packet.
func measureRecording(id, webmPath string, scan bool) {
	if m, ok := recordingMetaFor(id); ok && (m.durationMs >= 0 || !scan) {
		return
	}
	mp4Path := strings.TrimSuffix(webmPath, ".webm") + ".mp4"
	sizeBytes, durationMs := int64(-1), int64(-1)
	for _, path := range []string{webmPath, mp4Path} {
		if fi, err := os.Stat(path); err == nil {
			sizeBytes = fi.Size()
			break
		}
	}
	if hasContent(mp4Path) {
		durationMs = largestTimeMs(id, mp4Path, "format=duration", 10*time.Second)
	}
	if durationMs < 0 && scan {
		durationMs = largestTimeMs(id, webmPath, "packet=pts_time", 5*time.Minute)
	}
	setRecordingMeta(id, sizeBytes, durationMs)
}

// largestTimeMs is the largest of the times ffprobe prints for entry, in ms; -1 without any.
func largestTimeMs(id, path, entry string, limit time.Duration) int64 {
	ctx, cancel := context.WithTimeout(context.Background(), limit)
	defer cancel()
	cmd := exec.CommandContext(ctx, "ffprobe", "-v", "error",
		"-show_entries", entry, "-of", "csv=p=0", path)
	out, err := cmd.StdoutPipe()
	if err == nil {
		err = cmd.Start()
	}
	largest := int64(-1)
	if err == nil {
		// Line by line: there is one for every packet of the recording.
		for lines := bufio.NewScanner(out); lines.Scan(); {
			if sec, err := strconv.ParseFloat(strings.Trim(lines.Text(), ", "), 64); err == nil {
				largest = max(largest, int64(math.Round(sec*1000)))
			}
		}
		err = cmd.Wait()
	}
	if err != nil {
		log.Printf("[transcode:%s] duration of %s: %v", id, filepath.Base(path), err)
	}
	if ctx.Err() != nil {
		return -1 // cut off, so the last one was not reached
	}
	return largest
}

// hasContent reports whether path is a file that is not empty.
func hasContent(path string) bool {
	fi, err := os.Stat(path)
	return err == nil && fi.Mode().IsRegular() && fi.Size() > 0
}

// forgetRecording drops what is remembered about a recording whose files are gone.
func forgetRecording(id string) {
	transcodeMu.Lock()
	delete(transcodeStates, id)
	delete(recordingMeta, id)
	transcodeMu.Unlock()
}

// converting reports whether this process has the conversion of id queued or running.
func converting(id string) bool {
	transcodeMu.Lock()
	defer transcodeMu.Unlock()
	return transcodeStates[id] == "pending"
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

// mp4StatusOf is the status of a recording's MP4 with what is known about the recording.
// "ready" is the last thing mm-core asks for, so it comes with size and duration, also when
// the MP4 is from before a restart. While the recording is being deleted it is "unknown".
func mp4StatusOf(id string) (status string, meta recMetaEntry) {
	nothing := recMetaEntry{sizeBytes: -1, durationMs: -1}
	if recordingsInUse.beingDeleted(id) {
		return "unknown", nothing
	}
	status = transcodeState(id)
	meta, known := recordingMetaFor(id)
	if !known {
		meta = nothing
	}
	if known || status != "ready" {
		return status, meta
	}
	// Held, so that a delete at the same moment is not followed by remembering its result.
	release, ok := recordingsInUse.hold(id)
	defer release()
	if !ok || transcodeState(id) != "ready" {
		return "unknown", nothing // being deleted by now, or just gone
	}
	measureRecording(id, filepath.Join(recordingsDir, id+".webm"), false)
	meta, _ = recordingMetaFor(id)
	return status, meta
}

const (
	// transcodeTimePerLength is how much time a conversion gets, in lengths of the recording.
	// With two threads (see transcodeThreads) a minute of 720p at 30 pictures a second took 9 s
	// on a fast laptop and 27 s on a slow machine. 1080p takes about twice as long, so nearly
	// its own length on the slow one, and the live streams next to it take what they need
	// first. Three times the length leaves room for that. A limit that is too long costs little,
	// because an ffmpeg that fails does so at once; one that is too short throws away hours of
	// work, and there is never an MP4.
	transcodeTimePerLength = 3
	// transcodeTimeoutFloor is the limit for everything up to 20 minutes.
	transcodeTimeoutFloor = 60 * time.Minute
	// transcodeUnknownLength is taken for a recording whose length cannot be read: that of the
	// longest broadcast mm-core allows by default.
	transcodeUnknownLength = 12 * time.Hour
)

// transcodeTimeout is how long the conversion of a recording of durationMs (-1: not known) may
// take. MM_TRANSCODE_TIMEOUT_MIN is a fixed limit for all of them instead.
func transcodeTimeout(durationMs int64) time.Duration {
	if v := os.Getenv("MM_TRANSCODE_TIMEOUT_MIN"); v != "" {
		if n, err := strconv.Atoi(v); err == nil && n > 0 {
			return time.Duration(n) * time.Minute
		}
	}
	length := time.Duration(durationMs) * time.Millisecond
	if durationMs < 0 {
		length = transcodeUnknownLength
	}
	return max(transcodeTimeoutFloor, transcodeTimePerLength*length)
}

// transcodeThreads is how many threads the MP4 encoder gets: 2, or MM_TRANSCODE_THREADS.
// Left alone, x264 takes one and a half for every core, and the live streams on this machine
// have to wait for them. A little comes on top: x264 looks ahead in a thread of its own, and
// the other end of ffmpeg decodes. With 2, all of it together was measured at 2.7 cores.
func transcodeThreads() int {
	const byDefault = 2
	v := os.Getenv("MM_TRANSCODE_THREADS")
	if v == "" {
		return byDefault
	}
	// Not 0 either: to ffmpeg that means "as many as there are cores".
	n, err := strconv.Atoi(v)
	if err != nil || n < 1 {
		log.Printf("[transcode] MM_TRANSCODE_THREADS=%q is not a number of threads; using %d", v, byDefault)
		return byDefault
	}
	return n
}

// pictureSize is a width and height in pixels; the zero value means "not known".
type pictureSize struct{ w, h int }

// pictureSizesLimit is how long probeLargestPicture may take: half a minute is usual for a
// recording of two hours. A variable so tests can shorten it.
var pictureSizesLimit = 5 * time.Minute

// probeLargestPicture reads the sizes of a recording's pictures. VP8 changes its size only
// at a keyframe, so only those are decoded. When that fails or takes too long, those read
// until then count; without any the size is not known.
func probeLargestPicture(ctx context.Context, webmPath string) pictureSize {
	ctx, cancel := context.WithTimeout(ctx, pictureSizesLimit)
	defer cancel()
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
		log.Printf("[transcode] not every picture size of %s could be read: %v", filepath.Base(webmPath), err)
		out = out[:bytes.LastIndexByte(out, '\n')+1] // the last line may be cut off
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

// completeRecording makes what a closed recording still lacks: the preview picture first
// (fast, feeds the VOD tile), then the MP4. The caller holds the recording's files.
// Best effort: a failure is logged and, for the MP4, reported as the status.
func completeRecording(id, webmPath string) {
	makeThumbnail(id, webmPath)
	if err := transcodeToMP4(id, webmPath); err != nil {
		log.Printf("[transcode:%s] mp4 transcode failed: %v", id, err)
	}
}

// makeThumbnail extracts a single JPG frame from a closed recording, or from its MP4, via
// ffmpeg, unless there is one. Tries 3s first (a stable post-keyframe moment),
// falls back to 0s for very short recordings. Output goes alongside
// the recording so nginx serves it under the same /_mm/recordings prefix
// without any new mount, and like the MP4 it gets its name when it is complete.
func makeThumbnail(id, videoPath string) {
	thumbPath := strings.TrimSuffix(videoPath, filepath.Ext(videoPath)) + ".jpg"
	if hasContent(thumbPath) {
		return
	}
	thumbnailSem <- struct{}{}
	defer func() { <-thumbnailSem }()
	tmpPath := thumbPath + ".part"
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	for _, offset := range []string{"00:00:03", "00:00:00.5"} {
		cmd := exec.CommandContext(ctx,
			"ffmpeg",
			"-loglevel", "error",
			"-y",
			// Once for the decoder, for the scaling and for the encoder.
			"-threads", "1", "-filter_threads", "1",
			"-ss", offset,
			"-i", videoPath,
			"-threads", "1",
			"-frames:v", "1",
			"-vf", "scale='min(640,iw)':-1",
			"-q:v", "5",
			// ffmpeg cannot tell the format from the temporary name.
			"-f", "image2", "-update", "1",
			tmpPath,
		)
		out, err := cmd.CombinedOutput()
		if err == nil && hasContent(tmpPath) {
			if err = os.Rename(tmpPath, thumbPath); err == nil {
				log.Printf("[transcode:%s] thumbnail at %s (offset=%s)", id, thumbPath, offset)
				return
			}
		}
		log.Printf("[transcode:%s] ffmpeg thumbnail offset=%s failed: %v %s",
			id, offset, err, strings.TrimSpace(string(out)))
	}
	os.Remove(tmpPath)
	log.Printf("[transcode:%s] thumbnail generation gave up", id)
}

// transcodeToMP4 derives {id}.mp4 from webmPath, one recording at a time, and keeps the
// status that mm-core polls.
func transcodeToMP4(id, webmPath string) error {
	setTranscodeState(id, "pending")
	transcodeSem <- struct{}{}
	defer func() { <-transcodeSem }()
	// The time limit depends on the length, which is not known yet after a restart.
	measureRecording(id, webmPath, true)
	meta, _ := recordingMetaFor(id)
	limit := transcodeTimeout(meta.durationMs)
	log.Printf("[transcode:%s] converting %d ms to mp4, for at most %s", id, meta.durationMs, limit)
	err := convertToMP4(id, webmPath, limit)
	// Again if that did not tell the length: the MP4 may. Before the status, because nobody
	// asks again after "ready" or "failed".
	measureRecording(id, webmPath, true)
	if err != nil {
		setTranscodeState(id, "failed")
		return err
	}
	setTranscodeState(id, "ready")
	return nil
}

// convertToMP4 runs the conversion, for at most limit. Writes to a .part
// temp file and renames on success so nginx never serves a torso.
func convertToMP4(id, webmPath string, limit time.Duration) error {
	mp4Path := strings.TrimSuffix(webmPath, ".webm") + ".mp4"
	tmpPath := mp4Path + ".part"
	ctx, cancel := context.WithTimeout(context.Background(), limit)
	defer cancel()
	copied := false
	if picturesFitMP4(ctx, id, webmPath) {
		err := copyToMP4(ctx, webmPath, tmpPath)
		if copied = err == nil; !copied {
			log.Printf("[transcode:%s] copying the pictures failed, encoding them: %v", id, err)
		}
	}
	if !copied {
		if err := encodeToMP4(ctx, webmPath, tmpPath); err != nil {
			return err
		}
	}
	fi, err := os.Stat(tmpPath)
	if err != nil {
		return fmt.Errorf("ffmpeg mp4: %w", err)
	}
	if err := os.Rename(tmpPath, mp4Path); err != nil {
		os.Remove(tmpPath)
		return fmt.Errorf("ffmpeg mp4: rename: %w", err)
	}
	log.Printf("[transcode:%s] mp4 ready → %s (%d bytes, pictures copied: %t)", id, mp4Path, fi.Size(), copied)
	return nil
}

// picturesFitMP4 reports whether the pictures of a recording can go into its MP4 as they are:
// H.264, in the colours that every player knows, and with one set of parameters from beginning to
// end. An MP4 has these once, in its head. The recorder writes them in between only when they
// change, such as with the size of the picture. All this is read from the file, because the
// process that recorded it may be gone.
func picturesFitMP4(ctx context.Context, id, webmPath string) bool {
	out, err := exec.CommandContext(ctx, "ffprobe", "-v", "error", "-select_streams", "v:0",
		"-show_entries", "stream=codec_name,pix_fmt", "-of", "csv=p=0", webmPath).Output()
	if err != nil {
		log.Printf("[transcode:%s] the kind of video could not be read: %v", id, err)
		return false
	}
	switch strings.TrimSpace(string(out)) {
	case "h264,yuv420p", "h264,yuvj420p":
	default:
		return false
	}
	// Nothing but the parameter sets that are between the pictures. It takes about as long as
	// copying the file.
	cmd := exec.CommandContext(ctx, "ffmpeg", "-loglevel", "error", "-threads", "1", "-i", webmPath,
		"-map", "0:v:0", "-c", "copy", "-bsf:v", "filter_units=pass_types=7|8", "-f", "data", "-")
	var complaints bytes.Buffer
	cmd.Stderr = &complaints
	between, err := cmd.StdoutPipe()
	if err == nil {
		err = cmd.Start()
	}
	if err != nil {
		log.Printf("[transcode:%s] the pictures could not be examined: %v", id, err)
		return false
	}
	n, _ := between.Read(make([]byte, 1))
	if n > 0 {
		_ = cmd.Process.Kill() // one is enough
		_ = cmd.Wait()
		log.Printf("[transcode:%s] the size or the settings of the pictures change on the way", id)
		return false
	}
	err = cmd.Wait()
	// ffmpeg goes on after a picture that the filter cannot read, and succeeds.
	if err != nil || bytes.Contains(complaints.Bytes(), []byte("filter_units")) {
		log.Printf("[transcode:%s] the pictures could not be examined: %v %s", id, err, strings.TrimSpace(complaints.String()))
		return false
	}
	return true
}

// copyToMP4 makes the MP4 of a recording for which picturesFitMP4 is true: only the sound is
// encoded.
func copyToMP4(ctx context.Context, webmPath, tmpPath string) error {
	return runToMP4(ctx, tmpPath, "ffmpeg",
		"-loglevel", "error", "-y",
		"-threads", "1", "-i", webmPath, "-threads", "1",
		// The pictures are in the order in which they are shown (the recorder makes sure of that),
		// but not every encoder says so, and ffmpeg would guess when to decode them.
		"-c:v", "copy", "-bsf:v", "setts=dts=PTS",
		"-c:a", "aac", "-b:a", "128k", "-ar", "48000",
		"-movflags", "+faststart",
		"-f", "mp4",
		tmpPath,
	)
}

// encodeToMP4 makes the MP4 of any recording.
func encodeToMP4(ctx context.Context, webmPath, tmpPath string) error {
	return runToMP4(ctx, tmpPath, "ffmpeg",
		"-loglevel", "error", "-y",
		// "-threads" before "-i" is for the decoder, after it for the encoder. Each of them, and
		// the scaling, would otherwise take a thread per core. The encoder does nearly all of
		// the work, so one thread is enough for the others.
		"-threads", "1", "-filter_threads", "1",
		"-i", webmPath,
		"-threads", strconv.Itoa(transcodeThreads()),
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
}

// runToMP4 runs a command that writes tmpPath, and leaves nothing there unless it succeeds.
func runToMP4(ctx context.Context, tmpPath, name string, args ...string) error {
	out, err := exec.CommandContext(ctx, name, args...).CombinedOutput()
	if err != nil {
		os.Remove(tmpPath)
		return fmt.Errorf("ffmpeg mp4: %v: %s", err, strings.TrimSpace(string(out)))
	}
	if !hasContent(tmpPath) {
		os.Remove(tmpPath)
		return fmt.Errorf("ffmpeg mp4: produced no output")
	}
	return nil
}

// removeUnfinishedFiles deletes the partial MP4s and pictures of a process that was stopped
// while it made them. While a partial MP4 exists, its recording reads "pending" though
// nothing works on it; without it, "unknown", and mm-core can ask for the conversion again
// (handleConvertToMP4). Only for the start, before anything converts.
func removeUnfinishedFiles(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return // no recordings here, a relay for example
	}
	for _, e := range entries {
		id, isPart := strings.CutSuffix(e.Name(), ".mp4.part")
		if !isPart {
			id, isPart = strings.CutSuffix(e.Name(), ".jpg.part")
		}
		if !isPart || !validRecordingID(id) || !e.Type().IsRegular() {
			continue
		}
		if err := os.Remove(filepath.Join(dir, e.Name())); err != nil {
			log.Printf("[transcode:%s] could not remove the unfinished %s: %v", id, e.Name(), err)
			continue
		}
		log.Printf("[transcode:%s] removed %s, left unfinished by a restart", id, e.Name())
	}
}

// POST /api/recordings/{id}/mp4 — make what a recording lacks: the MP4, the preview picture,
// its size and duration. For one whose status is "unknown": a restart cut that off. No body.
//
//	202 {"id", "status": "pending"}: the conversion is queued or running already or from now
//	    on; follow it with GET on the same path
//	200 {"id", "status": "ready"}: there is an MP4 already; a missing picture follows
//	400 not a recording id
//	404 {"error": "no_recording"}: there is no .webm to convert
//	409 {"error": "recording_in_use"}: still being recorded, worked on, or being deleted
//
// A build without this route answers 405. Until the work is done, also after a 200, the
// recording cannot be deleted: a file made afterwards would stay for ever.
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
		// Not transcodeState: part of an MP4 on the disk does not mean that anybody works on it.
		// Its recording may just be deleted.
		if converting(id) {
			reply(http.StatusAccepted, "pending")
			return
		}
		http.Error(w, `{"error":"recording_in_use"}`, http.StatusConflict)
		return
	}
	webmPath, mp4Path := filepath.Join(recordingsDir, id+".webm"), filepath.Join(recordingsDir, id+".mp4")
	if hasContent(mp4Path) {
		go func() {
			defer release()
			if hasContent(webmPath) {
				makeThumbnail(id, webmPath)
			} else {
				makeThumbnail(id, mp4Path)
			}
			measureRecording(id, webmPath, true)
		}()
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
		completeRecording(id, webmPath)
	}()
	reply(http.StatusAccepted, "pending")
}
