// SPDX-License-Identifier: Apache-2.0
//
// The files of a recording as one unit: which names belong to an id, who is still writing
// them, and deleting all of them.

package main

import (
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
)

// recordingIDPattern is what may name a recording's files. mm-core uses
// "{stream uuid}_rec1" and "{stream uuid}_seg{N}". Without '.' and '/', an id can neither
// leave the recordings folder nor match the files of another id.
var recordingIDPattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$`)

func validRecordingID(id string) bool { return recordingIDPattern.MatchString(id) }

// recordingUse knows which recordings have files being written. Everything that writes
// takes a hold for as long as it may write; deleting needs that nobody has one, and nobody
// gets one while files are being deleted.
type recordingUse struct {
	mu       sync.Mutex
	holds    map[string]int
	deleting map[string]bool
}

var recordingsInUse = &recordingUse{holds: map[string]int{}, deleting: map[string]bool{}}

// hold marks the files of id as being written until release is called (more than once does
// no harm). ok is false while they are being deleted.
func (u *recordingUse) hold(id string) (release func(), ok bool) { return u.take(id, false) }

// holdAlone is hold for a caller that needs the files to be complete: it succeeds only
// while nobody else holds id.
func (u *recordingUse) holdAlone(id string) (release func(), ok bool) { return u.take(id, true) }

func (u *recordingUse) take(id string, alone bool) (release func(), ok bool) {
	u.mu.Lock()
	defer u.mu.Unlock()
	if u.deleting[id] || (alone && u.holds[id] > 0) {
		return func() {}, false
	}
	u.holds[id]++
	var once sync.Once
	return func() {
		once.Do(func() {
			u.mu.Lock()
			defer u.mu.Unlock()
			if u.holds[id]--; u.holds[id] <= 0 {
				delete(u.holds, id)
			}
		})
	}, true
}

// lockForDelete is the opposite of hold: it succeeds only while nobody holds id.
func (u *recordingUse) lockForDelete(id string) (unlock func(), ok bool) {
	u.mu.Lock()
	defer u.mu.Unlock()
	if u.deleting[id] || u.holds[id] > 0 {
		return func() {}, false
	}
	u.deleting[id] = true
	return func() {
		u.mu.Lock()
		defer u.mu.Unlock()
		delete(u.deleting, id)
	}, true
}

// beingDeleted reports whether the files of id are being deleted right now.
func (u *recordingUse) beingDeleted(id string) bool {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.deleting[id]
}

// isRecordingFile reports whether name belongs to recording id: "{id}.webm", ".mp4",
// ".jpg", their ".part", ".live.json", ".{language}.vtt", the caption worker's
// ".{language}.vtt.tmp-{pid}" and whatever else follows the id and a dot, plus
// "{id}_screen.mp4", the screen share LiveKit writes next to it.
func isRecordingFile(id, name string) bool {
	return strings.HasPrefix(name, id+".") || name == id+"_screen.mp4"
}

// recordingFilesIn finds the names of recording id's files in dir. They cannot be listed
// without looking: any language can be in them, and the number of a process that was killed.
// The folder may hold tens of thousands of others, so it is read in parts and not sorted.
// With an error, what was found until then is returned too.
func recordingFilesIn(dir, id string) (found []string, err error) {
	// A missing folder is an error, not "nothing to delete": it usually means the
	// recordings volume is not mounted.
	folder, err := os.Open(dir)
	if err != nil {
		return nil, err
	}
	defer folder.Close()
	for {
		names, err := folder.Readdirnames(1024)
		for _, name := range names {
			if isRecordingFile(id, name) {
				found = append(found, name)
			}
		}
		if err == io.EOF {
			return found, nil
		}
		if err != nil {
			return found, err
		}
	}
}

// removeRecordingFiles deletes every file of recording id in dir and returns how many
// there were. It goes on after a failure, so a repeat has less left to do.
func removeRecordingFiles(dir, id string) (removed int, err error) {
	// All names first: deleting while a folder is being read can make the reader skip some.
	names, err := recordingFilesIn(dir, id)
	var failed []error
	if err != nil {
		failed = append(failed, err)
	}
	for _, name := range names {
		path := filepath.Join(dir, name)
		if fi, err := os.Lstat(path); err == nil && !fi.Mode().IsRegular() {
			failed = append(failed, fmt.Errorf("%s is not a regular file", name))
			continue
		}
		if err := os.Remove(path); err == nil {
			removed++
		} else if !errors.Is(err, os.ErrNotExist) {
			failed = append(failed, err)
		}
	}
	return removed, errors.Join(failed...)
}

// DELETE /api/recordings/{id} — delete every file of a recording.
//
//	200 {"id", "deleted": number of files}; also when there was nothing left to delete
//	400 not a recording id
//	409 the recording is being written, finalised or converted to MP4; try again later
//	500 a file could not be deleted; try again
//
// A build without this route answers 404, so only 200 means the files are gone.
func handleDeleteRecording(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validRecordingID(id) {
		http.Error(w, `{"error":"bad recording id"}`, http.StatusBadRequest)
		return
	}
	unlock, ok := recordingsInUse.lockForDelete(id)
	if !ok {
		http.Error(w, `{"error":"recording_in_use"}`, http.StatusConflict)
		return
	}
	defer unlock()
	removed, err := removeRecordingFiles(recordingsDir, id)
	if err != nil {
		log.Printf("[recordings] deleting %s: %d file(s) deleted, then: %v", id, removed, err)
		http.Error(w, `{"error":"could not delete every file"}`, http.StatusInternalServerError)
		return
	}
	forgetRecording(id)
	log.Printf("[recordings] deleted %s (%d file(s))", id, removed)
	jsonReply(w, map[string]any{"id": id, "deleted": removed})
}
