// services/mm-switch/source_file_damaged_test.go
package main

import (
	"bytes"
	"encoding/binary"
	"os"
	"runtime"
	"testing"
)

// A damaged ad file ends that ad, not the process with every live stream. The dangerous damage
// is a wrong size: nothing in the file is as large as it says, nor is the memory.
func TestADamagedAdFileEndsOnlyThatAd(t *testing.T) {
	// The size of a WebM's first block replaced by claimed.
	webmClaiming := func(claimed uint64) func(t *testing.T) string {
		return func(t *testing.T) string {
			path := writeTestWebM(t, 10)
			raw, err := os.ReadFile(path)
			if err != nil {
				t.Fatal(err)
			}
			cluster := bytes.Index(raw, []byte{0x1F, 0x43, 0xB6, 0x75})
			block := cluster + bytes.IndexByte(raw[cluster:], 0xA3)
			if cluster < 0 || raw[block+1]&0xC0 != 0x40 {
				t.Fatalf("no block with a size of two bytes: % x", raw[block:block+8])
			}
			size := binary.BigEndian.AppendUint64(nil, 1<<56|claimed)
			return rewrite(t, path, raw[:block+1], size, raw[block+3:])
		}
	}
	// The same for the frame of an IVF file that begins at offset.
	ivfClaiming := func(offset int, claimed uint32) func(t *testing.T) string {
		return func(t *testing.T) string {
			path := writeTestIVF(t, 10)
			raw, err := os.ReadFile(path)
			if err != nil {
				t.Fatal(err)
			}
			return rewrite(t, path, raw[:offset], binary.LittleEndian.AppendUint32(nil, claimed), raw[offset+4:])
		}
	}
	const firstFrame = 32
	secondFrame := firstFrame + 12 + len(adVP8Frame(true))
	for name, file := range map[string]func(t *testing.T) string{
		"a WebM block of 2^55 bytes":      webmClaiming(1 << 55),
		"a WebM block of 2^47 bytes":      webmClaiming(1 << 47),
		"a WebM block of 4 GB":            webmClaiming(4 << 30),
		"an IVF file's first frame, 4 GB": ivfClaiming(firstFrame, 0xFFFFFFFF),
		"an IVF file's next frame, 4 GB":  ivfClaiming(secondFrame, 0xFFFFFFFF),
	} {
		t.Run(name, func(t *testing.T) {
			path := file(t)
			var before, after runtime.MemStats
			runtime.ReadMemStats(&before)
			src, err := NewFileSource("ad-damaged", path, false)
			if err != nil {
				t.Fatal(err)
			}
			src.run() // what the first viewer starts; without a loop it returns when the ad is over
			src.Stop()
			runtime.ReadMemStats(&after)
			if got := (after.TotalAlloc - before.TotalAlloc) >> 20; got > 100 {
				t.Errorf("%d MB were allocated for a file of a few KB", got)
			}
		})
	}
}

// rewrite replaces the file at path by parts.
func rewrite(t *testing.T, path string, parts ...[]byte) string {
	t.Helper()
	if err := os.WriteFile(path, bytes.Join(parts, nil), 0o644); err != nil {
		t.Fatal(err)
	}
	return path
}
