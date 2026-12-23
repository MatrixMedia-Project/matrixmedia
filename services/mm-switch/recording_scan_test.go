// SPDX-License-Identifier: Apache-2.0

package main

import (
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"testing"
)

// fillRecordings puts n empty files of other recordings into dir, named as mm-core's are.
func fillRecordings(tb testing.TB, dir string, n int) {
	tb.Helper()
	for i := range n {
		name := fmt.Sprintf("%08x-aaaa-7bbb-8ccc-ddddeeeeffff_rec%d.%s", i/5, i%2+1, []string{"webm", "mp4", "jpg", "live.json", "en.vtt"}[i%5])
		if err := os.WriteFile(filepath.Join(dir, name), nil, 0o644); err != nil {
			tb.Fatal(err)
		}
	}
}

// BenchmarkDeleteAmongManyFiles deletes a recording from a folder with 50,000 files.
func BenchmarkDeleteAmongManyFiles(b *testing.B) {
	dir := b.TempDir()
	fillRecordings(b, dir, 50_000)
	mine := []string{"X_rec1.webm", "X_rec1.mp4", "X_rec1.jpg", "X_rec1.en.vtt"}
	b.ReportAllocs()
	for b.Loop() {
		b.StopTimer()
		for _, name := range mine {
			if err := os.WriteFile(filepath.Join(dir, name), nil, 0o644); err != nil {
				b.Fatal(err)
			}
		}
		b.StartTimer()
		if n, err := removeRecordingFiles(dir, "X_rec1"); n != len(mine) || err != nil {
			b.Fatal(n, err)
		}
	}
}

// Every file of the recording is found, wherever it is in a folder with many others, and in
// whatever language its captions are.
func TestDeleteRecordingFindsItsFilesAmongMany(t *testing.T) {
	dir := useRecordingsDir(t)
	const others = 5000
	fillRecordings(t, dir, others)
	for i := range 40 {
		writeFiles(t, dir, fmt.Sprintf("X_rec1.x-lang%02d.vtt", i), fmt.Sprintf("X_rec1.x-lang%02d.vtt.tmp-%d", i, i+1))
	}
	writeFiles(t, dir, "X_rec1.webm", "X_rec1.mp4", "X_rec1.jpg.part", "X_rec1_screen.mp4", "X_rec10.webm")
	code, body := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", "")
	if code != http.StatusOK || body["deleted"] != float64(84) {
		t.Fatalf("got %d %v, want 200 with deleted=84", code, body)
	}
	left := filesIn(t, dir)
	if len(left) != others+1 {
		t.Errorf("%d files left, want the %d of other recordings", len(left), others+1)
	}
	for _, name := range left {
		if isRecordingFile("X_rec1", name) {
			t.Errorf("%s is still there", name)
		}
	}
}

// Opening the folder works and reading it does not: that is not "nothing to delete".
func TestDeleteRecordingFailsWhenTheFolderCannotBeRead(t *testing.T) {
	dir := useRecordingsDir(t)
	writeFiles(t, dir, "folder")
	recordingsDir = filepath.Join(dir, "folder")
	if code, _ := call(t, roleServer, "DELETE", "/api/recordings/X_rec1", ""); code != http.StatusInternalServerError {
		t.Errorf("answered %d, want 500", code)
	}
}
