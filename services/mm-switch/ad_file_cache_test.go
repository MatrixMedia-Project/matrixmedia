// services/mm-switch/ad_file_cache_test.go
package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/pion/rtp"
	"github.com/prometheus/client_golang/prometheus"
	dto "github.com/prometheus/client_model/go"
)

// The add-file route downloads a remote ad before it answers (see ad_file_cache.go). These tests
// drive handleAddFileSource directly against local httptest servers: no real network.

func sha256Hex(b []byte) string {
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:])
}

// useAdFileCache gives the test a fresh, empty cache of the given total size (no gauge) and
// restores the previous one and the limits afterwards. Registered first in a test, its cleanup
// runs last: after the test's servers were released and closed, it waits for any download still
// running in the background, so none outlives its test.
func useAdFileCache(t *testing.T, maxBytes int64) *adFileCache {
	t.Helper()
	prevCache, prevAnswer, prevDownload, prevMax := adFiles, adFileAnswerTimeout, adFileDownloadTimeout, adFileMaxBytes
	c := newAdFileCache(maxBytes, nil)
	adFiles = c
	t.Cleanup(func() {
		deadline := time.Now().Add(5 * time.Second)
		for c.inflightCount() > 0 && time.Now().Before(deadline) {
			time.Sleep(10 * time.Millisecond)
		}
		if n := c.inflightCount(); n > 0 {
			t.Errorf("%d download(s) still running after the test", n)
		}
		adFiles, adFileAnswerTimeout, adFileDownloadTimeout, adFileMaxBytes = prevCache, prevAnswer, prevDownload, prevMax
	})
	return c
}

// testClock is a hand-moved clock for the remembered-failure TTL.
type testClock struct {
	mu  sync.Mutex
	now time.Time
}

func (k *testClock) Now() time.Time { k.mu.Lock(); defer k.mu.Unlock(); return k.now }
func (k *testClock) advance(d time.Duration) {
	k.mu.Lock()
	k.now = k.now.Add(d)
	k.mu.Unlock()
}

// useTestClock makes c read its failure clock from a testClock. Call before c is used.
func useTestClock(c *adFileCache) *testClock {
	k := &testClock{now: time.Unix(1_800_000_000, 0)}
	c.now = k.Now
	return k
}

func hashKey(hash string) string { return adFileKey(hash, "") }

// useFreshSwitch registers a fresh switch for the handler and stops its sources afterwards.
func useFreshSwitch(t *testing.T) *MediaSwitch {
	t.Helper()
	ms := NewMediaSwitch()
	setSwitch(ms)
	t.Cleanup(func() {
		for _, id := range []string{"ad-1", "ad-2", "ad-3", "ad-a", "ad-b", "ad-c"} {
			if s := ms.GetSource(id); s != nil {
				s.Stop()
			}
		}
		setSwitch(NewMediaSwitch())
	})
	return ms
}

// adServer serves body at every path and counts the requests.
type adServer struct {
	*httptest.Server
	requests atomic.Int64
}

func newAdServer(t *testing.T, h func(w http.ResponseWriter, r *http.Request)) *adServer {
	t.Helper()
	s := &adServer{}
	s.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.requests.Add(1)
		h(w, r)
	}))
	t.Cleanup(func() {
		s.CloseClientConnections() // releases handlers that wait on their request's context
		s.Close()
	})
	return s
}

// waitGate blocks a test server's handler until the gate opens (true) or its client goes (false).
func waitGate(r *http.Request, gate <-chan struct{}) bool {
	select {
	case <-gate:
		return true
	case <-r.Context().Done():
		return false
	}
}

func serveBytes(body []byte) func(w http.ResponseWriter, r *http.Request) {
	return func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Length", strconv.Itoa(len(body)))
		w.Write(body)
	}
}

// serveChunked sends body without a Content-Length, so the switch cannot learn the size up front.
func serveChunked(body []byte) func(w http.ResponseWriter, r *http.Request) {
	return func(w http.ResponseWriter, r *http.Request) {
		w.(http.Flusher).Flush()
		w.Write(body)
	}
}

type addFileReq struct {
	ID     string `json:"id"`
	Path   string `json:"path"`
	Loop   bool   `json:"loop"`
	SHA256 string `json:"sha256,omitempty"`
	Bytes  int64  `json:"bytes,omitempty"`
}

func addFile(t *testing.T, req addFileReq) *httptest.ResponseRecorder {
	t.Helper()
	raw, err := json.Marshal(req)
	if err != nil {
		t.Fatal(err)
	}
	return addFileRaw(string(raw))
}

func addFileRaw(body string) *httptest.ResponseRecorder {
	r := httptest.NewRequest("POST", "/api/sources/file", strings.NewReader(body))
	w := httptest.NewRecorder()
	handleAddFileSource(w, r)
	return w
}

func wantStatus(t *testing.T, w *httptest.ResponseRecorder, code int) {
	t.Helper()
	if w.Code != code {
		t.Fatalf("status %d body %q, want %d", w.Code, strings.TrimSpace(w.Body.String()), code)
	}
}

func wantNotRegistered(t *testing.T, ms *MediaSwitch, id string) {
	t.Helper()
	if ms.GetSource(id) != nil {
		t.Fatalf("source %s was registered after a failed add", id)
	}
}

func readTestWebM(t *testing.T, frames int) []byte {
	t.Helper()
	b, err := os.ReadFile(writeTestWebM(t, frames))
	if err != nil {
		t.Fatal(err)
	}
	return b
}

// wantPlaysFromKeyframe subscribes one viewer and checks the WebM D11 contract: the first video
// packet is the keyframe at timestamp 0 and every frame of the ad arrives.
func wantPlaysFromKeyframe(t *testing.T, src Source, frames int) {
	t.Helper()
	if src.IsActive() {
		t.Fatal("the ad was playing to nobody before its viewer subscribed")
	}
	var (
		mu       sync.Mutex
		firstSet bool
		firstKey bool
		firstTs  uint32
		got      int
	)
	src.Subscribe("viewer-1", func(kind string, pkt *rtp.Packet) {
		if kind != "video" {
			return
		}
		mu.Lock()
		defer mu.Unlock()
		if !firstSet {
			firstSet, firstKey, firstTs = true, IsVP8Keyframe(pkt.Payload), pkt.Timestamp
		}
		if pkt.Marker {
			got++
		}
	})
	waitUntil(t, 3*time.Second, "the whole ad delivered", func() bool {
		mu.Lock()
		defer mu.Unlock()
		return got >= frames
	})
	mu.Lock()
	defer mu.Unlock()
	if !firstKey || firstTs != 0 {
		t.Fatalf("the first video packet is key=%v at ts %d, want the keyframe at ts 0", firstKey, firstTs)
	}
}

// --- hit and miss ----------------------------------------------------------------------------

// Empty cache + add -> one download, stored; present + add -> no second request.
func TestAdFileMissThenHit(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := readTestWebM(t, 30)
	srv := newAdServer(t, serveBytes(body))
	hash := sha256Hex(body)

	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	if !cache.contains(hash) {
		t.Fatal("a verified download was not stored")
	}
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d HTTP requests for two adds of one hash, want 1", n)
	}
	if ms.GetSource("ad-1") == nil || ms.GetSource("ad-2") == nil {
		t.Fatal("a successful add did not register its source")
	}
}

// Present + add -> served from the cache although the address now fails: the hash is the key.
func TestAdFileHitNeedsNoAddress(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	useFreshSwitch(t)
	body := []byte("not parsed until a viewer subscribes")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
	srv.Close()
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
}

// A source built from cached bytes gives its first subscriber the opening keyframe and plays to
// the end, exactly as a file-backed WebM does (TestWebMFileSourceStartsAtItsFirstSubscriber).
func TestAdFileFromCachePlaysFromItsOpeningKeyframe(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := readTestWebM(t, 30)
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	time.Sleep(300 * time.Millisecond) // D11: nothing plays before the viewer subscribes
	wantPlaysFromKeyframe(t, ms.GetSource("ad-2"), 30)
	// The first source of the same bytes plays independently (the slice is shared, never changed).
	wantPlaysFromKeyframe(t, ms.GetSource("ad-1"), 30)
}

// An IVF from bytes keeps the IVF preload: its first subscriber is handed the keyframe inside
// Subscribe, then all 30 frames (TestFileSourceStartsAtItsFirstSubscriber).
func TestAdFileIVFFromBytesPreloadsTheKeyframe(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body, err := os.ReadFile(writeTestIVF(t, 30))
	if err != nil {
		t.Fatal(err)
	}
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, ".ogg") {
			http.NotFound(w, r) // no companion audio: silence, as for a local IVF without one
			return
		}
		serveBytes(body)(w, r)
	})
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.ivf", SHA256: sha256Hex(body)}), 200)
	src := ms.GetSource("ad-1")
	time.Sleep(300 * time.Millisecond)
	if src.IsActive() {
		t.Fatal("the ad was playing to nobody before its viewer subscribed")
	}
	var c frameCounter
	src.Subscribe("viewer-1", c.handle)
	if c.count() == 0 {
		t.Fatal("the first subscriber was not handed the preloaded keyframe inside Subscribe")
	}
	waitUntil(t, 3*time.Second, "the whole ad delivered", func() bool { return c.count() >= 31 })
}

// --- refusals: nothing stored, nothing registered ------------------------------------------

func TestAdFileWrongHashIsRefused(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("the bytes the server really has")
	srv := newAdServer(t, serveBytes(body))
	w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: sha256Hex([]byte("other")), Bytes: int64(len(body))})
	wantStatus(t, w, 422)
	wantNotRegistered(t, ms, "ad-1")
	if cache.count() != 0 {
		t.Fatal("a body with the wrong hash was stored")
	}
}

func TestAdFileSizeMismatchIsRefused(t *testing.T) {
	body := []byte(strings.Repeat("x", 100))
	for _, tc := range []struct {
		name  string
		serve func([]byte) func(http.ResponseWriter, *http.Request)
		bytes int64
	}{
		{"longer, length known", serveBytes, 50},
		{"longer, chunked", serveChunked, 50},
		{"shorter, length known", serveBytes, 150},
		{"shorter, chunked", serveChunked, 150},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cache := useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			srv := newAdServer(t, tc.serve(body))
			wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: sha256Hex(body), Bytes: tc.bytes}), 422)
			wantNotRegistered(t, ms, "ad-1")
			if cache.count() != 0 {
				t.Fatal("a body of the wrong size was stored")
			}
		})
	}
}

// The same rule without a hash (a legacy upload): the size is still enforced.
func TestAdFileSizeMismatchIsRefusedWithoutHash(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	srv := newAdServer(t, serveChunked([]byte(strings.Repeat("x", 100))))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/legacy.webm", Bytes: 99}), 422)
	wantNotRegistered(t, ms, "ad-1")
}

// A body over the hard limit is refused after reading little more than the limit.
func TestAdFileOverTheHardLimitIsRefusedWithoutReadingItAll(t *testing.T) {
	const total = 32 << 20
	for _, tc := range []struct {
		name          string
		contentLength bool
	}{{"length known", true}, {"chunked", false}} {
		t.Run(tc.name, func(t *testing.T) {
			useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			adFileMaxBytes = 64 << 10
			var written atomic.Int64
			done := make(chan struct{})
			srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
				defer close(done)
				if tc.contentLength {
					w.Header().Set("Content-Length", strconv.Itoa(total))
				}
				chunk := make([]byte, 32<<10)
				for written.Load() < total {
					n, err := w.Write(chunk)
					written.Add(int64(n))
					if err != nil {
						return
					}
					w.(http.Flusher).Flush()
				}
			})
			wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/big.webm"}), 422)
			wantNotRegistered(t, ms, "ad-1")
			select {
			case <-done:
			case <-time.After(5 * time.Second):
				t.Fatal("the server is still sending: the switch kept the connection open")
			}
			if n := written.Load(); n >= total/2 {
				t.Fatalf("the server wrote %d of %d bytes before the switch gave up", n, total)
			}
		})
	}
}

// A size the core names above the hard limit is refused before any request.
func TestAdFileNamedSizeOverTheHardLimitIsRefusedUpFront(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	srv := newAdServer(t, serveBytes([]byte("x")))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: sha256Hex([]byte("x")), Bytes: adFileMaxBytes + 1}), 422)
	wantNotRegistered(t, ms, "ad-1")
	if n := srv.requests.Load(); n != 0 {
		t.Fatalf("%d requests for a file named over the limit, want 0", n)
	}
}

func TestAdFileHTTPErrorStatusIs502(t *testing.T) {
	for _, withHash := range []bool{true, false} {
		t.Run(fmt.Sprintf("sha256=%v", withHash), func(t *testing.T) {
			cache := useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			srv := newAdServer(t, http.NotFound)
			req := addFileReq{ID: "ad-1", Path: srv.URL + "/gone.webm"}
			if withHash {
				req.SHA256 = sha256Hex([]byte("gone"))
			}
			wantStatus(t, addFile(t, req), 502)
			wantNotRegistered(t, ms, "ad-1")
			if cache.count() != 0 {
				t.Fatal("a failed download left a cache entry")
			}
		})
	}
}

func TestAdFileConnectionRefusedIs502(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	srv := httptest.NewServer(http.NotFoundHandler())
	url := srv.URL
	srv.Close() // nothing listens there now
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: url + "/c1.webm", SHA256: sha256Hex([]byte("x"))}), 502)
	wantNotRegistered(t, ms, "ad-1")
}

// hangingServer answers headers (and, with mid, 10 of 1000 body bytes) and then hangs until the
// client goes or the test ends.
func hangingServer(t *testing.T, mid bool) *adServer {
	t.Helper()
	release := make(chan struct{})
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if mid {
			w.Header().Set("Content-Length", "1000")
			w.Write(make([]byte, 10))
			w.(http.Flusher).Flush()
		}
		select {
		case <-r.Context().Done():
		case <-release:
		}
	})
	t.Cleanup(func() { close(release) }) // runs before srv.Close (cleanups are LIFO)
	return srv
}

// With a sha256, a hanging address answers "not ready" after about the answer timeout, measured
// from the download's start, before the headers or in the middle of the body. Nothing registered.
func TestAdFileHangingAddressIsNotReadyWithHash(t *testing.T) {
	for _, tc := range []struct {
		name string
		mid  bool
	}{{"before headers", false}, {"mid body", true}} {
		t.Run(tc.name, func(t *testing.T) {
			cache := useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			adFileAnswerTimeout = 300 * time.Millisecond
			adFileDownloadTimeout = 2 * time.Second
			srv := hangingServer(t, tc.mid)
			start := time.Now()
			w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/slow.webm", SHA256: sha256Hex([]byte("slow"))})
			took := time.Since(start)
			wantStatus(t, w, 502)
			if !strings.Contains(w.Body.String(), "not ready") {
				t.Fatalf("reason %q, want not ready", w.Body.String())
			}
			if took < 250*time.Millisecond || took > 2*time.Second {
				t.Fatalf("the hanging fetch was answered after %v, want about 300ms", took)
			}
			wantNotRegistered(t, ms, "ad-1")
			if cache.count() != 0 {
				t.Fatal("a download still in flight left a cache entry")
			}
		})
	}
}

// Without a sha256 the download itself is bounded by the answer timeout (nothing would be stored),
// so the answer is the timeout. Nothing registered, nothing left in flight.
func TestAdFileHangingAddressTimesOutWithoutHash(t *testing.T) {
	for _, tc := range []struct {
		name string
		mid  bool
	}{{"before headers", false}, {"mid body", true}} {
		t.Run(tc.name, func(t *testing.T) {
			cache := useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			adFileAnswerTimeout = 300 * time.Millisecond
			srv := hangingServer(t, tc.mid)
			start := time.Now()
			w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/slow.webm"})
			took := time.Since(start)
			wantStatus(t, w, 502)
			if !strings.Contains(w.Body.String(), "timed out") {
				t.Fatalf("reason %q, want a timeout", w.Body.String())
			}
			if took < 250*time.Millisecond || took > 2*time.Second {
				t.Fatalf("the hanging fetch failed after %v, want about 300ms", took)
			}
			wantNotRegistered(t, ms, "ad-1")
			if cache.inflightCount() != 0 {
				t.Fatal("a timed-out download is still in flight")
			}
		})
	}
}

func TestAdFileMalformedSHA256Is400(t *testing.T) {
	for _, bad := range []string{
		"xyz",
		strings.Repeat("a", 63),
		strings.Repeat("a", 65),
		strings.Repeat("A", 64), // upper case: the contract is lower-case hex
		strings.Repeat("g", 64),
	} {
		t.Run(bad[:3], func(t *testing.T) {
			useAdFileCache(t, adFileCacheMaxBytes)
			ms := useFreshSwitch(t)
			srv := newAdServer(t, serveBytes([]byte("x")))
			wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: bad}), 400)
			wantNotRegistered(t, ms, "ad-1")
			if n := srv.requests.Load(); n != 0 {
				t.Fatalf("%d requests for a malformed hash, want 0", n)
			}
		})
	}
}

func TestAdFileNegativeBytesIs400(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	wantStatus(t, addFileRaw(`{"id":"ad-1","path":"http://media.example.org/c1.webm","bytes":-1}`), 400)
	wantNotRegistered(t, ms, "ad-1")
}

// Failed + add inside the TTL -> the same status at once, "recent failure", no request.
// Failed + add after the TTL -> a new download. A success clears the remembered failure.
func TestAdFileFailureIsRemembered(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	clock := useTestClock(cache)
	ms := useFreshSwitch(t)
	body := []byte("second time lucky")
	var fail atomic.Bool
	fail.Store(true)
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if fail.Load() {
			http.Error(w, "busy", 503)
			return
		}
		serveBytes(body)(w, r)
	})
	req := addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: sha256Hex(body), Bytes: int64(len(body))}
	wantStatus(t, addFile(t, req), 502)
	wantNotRegistered(t, ms, "ad-1")
	fail.Store(false) // the server is fine again, but the failure is remembered
	before := adFileErrorValue("recent_failure")
	start := time.Now()
	w := addFile(t, req)
	wantStatus(t, w, 502)
	if !strings.HasPrefix(w.Body.String(), "recent failure: ") || !strings.Contains(w.Body.String(), "503") {
		t.Fatalf("reason %q, want the remembered failure", w.Body.String())
	}
	if took := time.Since(start); took > 500*time.Millisecond {
		t.Fatalf("a remembered failure took %v to answer, want at once", took)
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests inside the TTL, want 1", n)
	}
	if got := adFileErrorValue("recent_failure") - before; got != 1 {
		t.Fatalf("recent_failure rose by %v, want 1", got)
	}
	wantNotRegistered(t, ms, "ad-1")

	clock.advance(adFileFailureTTL - time.Second) // still inside
	wantStatus(t, addFile(t, req), 502)
	clock.advance(2 * time.Second) // now past it
	wantStatus(t, addFile(t, req), 200)
	if !cache.contains(req.SHA256) || srv.requests.Load() != 2 {
		t.Fatalf("after the TTL the add did not download and store (requests %d)", srv.requests.Load())
	}
	if n := cache.failureCount(); n != 0 {
		t.Fatalf("%d remembered failures after a success, want 0", n)
	}
}

// The same for a file without a sha256: the failure is remembered by its address.
func TestAdFileFailureIsRememberedWithoutHash(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	useTestClock(cache)
	useFreshSwitch(t)
	srv := newAdServer(t, http.NotFound)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/legacy.webm"}), 502)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/legacy.webm"}), 502)
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests, want 1 (the second add answered from the remembered failure)", n)
	}
	// Another address is another key.
	wantStatus(t, addFile(t, addFileReq{ID: "ad-3", Path: srv.URL + "/other.webm"}), 502)
	if n := srv.requests.Load(); n != 2 {
		t.Fatalf("%d requests, want 2", n)
	}
}

// The remembered failures are bounded: expired ones go first, then any.
func TestAdFileRememberedFailuresAreBounded(t *testing.T) {
	c := newAdFileCache(adFileCacheMaxBytes, nil)
	clock := useTestClock(c)
	fail := &adFileError{502, adErrStatus, "fetch failed: http status 404"}
	for i := 0; i < 100; i++ {
		c.rememberFailure(fmt.Sprintf("path:old-%d", i), fail)
	}
	clock.advance(adFileFailureTTL + time.Second) // all 100 expired
	c.rememberFailure("path:new-0", fail)
	if n := c.failureCount(); n != 1 {
		t.Fatalf("%d remembered failures after the old ones expired, want 1 (expired pruned)", n)
	}
	for i := 1; i < 1000; i++ {
		c.rememberFailure(fmt.Sprintf("path:new-%d", i), fail)
	}
	if n := c.failureCount(); n > adFileFailureMax {
		t.Fatalf("%d remembered failures, want at most %d", n, adFileFailureMax)
	}
	if c.recentFailure("path:new-999") == nil {
		t.Fatal("the newest failure was dropped")
	}
}

// Present + add with a size that disagrees with the cached file -> 422, the same answer a
// download would give, so the outcome does not depend on the cache's state.
func TestAdFileHitWithWrongBytesIsRefused(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("cached file")
	srv := newAdServer(t, serveBytes(body))
	hash := sha256Hex(body)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body)) + 1}), 422)
	wantNotRegistered(t, ms, "ad-2")
}

// --- concurrency -----------------------------------------------------------------------------

// waitForWaiters blocks until n adds (the one that started it included) wait on key's download.
func waitForWaiters(t *testing.T, c *adFileCache, key string, n int) {
	t.Helper()
	waitUntil(t, 3*time.Second, fmt.Sprintf("%d add(s) waiting on the download", n), func() bool {
		return c.waiters(key) >= n
	})
}

// Downloading + add -> the second waits for the first's result: one request, both succeed.
func TestAdFileConcurrentAddsDownloadOnce(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("one download for both")
	hash := sha256Hex(body)
	release := make(chan struct{})
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !waitGate(r, release) {
			return
		}
		serveBytes(body)(w, r)
	})
	codes := make([]int, 2)
	var wg sync.WaitGroup
	for i, id := range []string{"ad-1", "ad-2"} {
		wg.Add(1)
		go func(i int, id string) {
			defer wg.Done()
			r := httptest.NewRequest("POST", "/api/sources/file", strings.NewReader(
				fmt.Sprintf(`{"id":%q,"path":%q,"sha256":%q,"bytes":%d}`, id, srv.URL+"/c1.webm", hash, len(body))))
			w := httptest.NewRecorder()
			handleAddFileSource(w, r)
			codes[i] = w.Code
		}(i, id)
	}
	waitUntil(t, 3*time.Second, "the first download to start", func() bool { return srv.requests.Load() == 1 })
	waitForWaiters(t, cache, hashKey(hash), 2)
	close(release)
	wg.Wait()
	if codes[0] != 200 || codes[1] != 200 {
		t.Fatalf("statuses %v, want both 200", codes)
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d HTTP requests for two concurrent adds of one hash, want 1", n)
	}
	if ms.GetSource("ad-1") == nil || ms.GetSource("ad-2") == nil {
		t.Fatal("a concurrent add did not register its source")
	}
}

// Downloading + add, and the download fails -> both get the error; nothing stored; one request.
func TestAdFileConcurrentAddsShareAFailure(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	hash := sha256Hex([]byte("never served"))
	release := make(chan struct{})
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !waitGate(r, release) {
			return
		}
		http.NotFound(w, r)
	})
	codes := make([]int, 2)
	var wg sync.WaitGroup
	for i, id := range []string{"ad-1", "ad-2"} {
		wg.Add(1)
		go func(i int, id string) {
			defer wg.Done()
			w := addFile(t, addFileReq{ID: id, Path: srv.URL + "/c1.webm", SHA256: hash})
			codes[i] = w.Code
		}(i, id)
	}
	waitUntil(t, 3*time.Second, "the first download to start", func() bool { return srv.requests.Load() == 1 })
	waitForWaiters(t, cache, hashKey(hash), 2)
	close(release)
	wg.Wait()
	if codes[0] != 502 || codes[1] != 502 {
		t.Fatalf("statuses %v, want both 502", codes)
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d HTTP requests, want 1", n)
	}
	wantNotRegistered(t, ms, "ad-1")
	wantNotRegistered(t, ms, "ad-2")
	if cache.count() != 0 || cache.inflightCount() != 0 {
		t.Fatal("a failed shared download left state behind")
	}
}

// Present + concurrent adds -> all hits, no request, no race.
func TestAdFileConcurrentHits(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	useFreshSwitch(t)
	body := []byte("hot ad")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
	var wg sync.WaitGroup
	var bad atomic.Int64
	for i := 0; i < 16; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if w := addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash}); w.Code != 200 {
				bad.Add(1)
			}
		}()
	}
	wg.Wait()
	if bad.Load() != 0 || srv.requests.Load() != 1 {
		t.Fatalf("%d failures, %d requests; want 0 and 1", bad.Load(), srv.requests.Load())
	}
}

// --- eviction ----------------------------------------------------------------------------------

// The least recently used entry goes first, a hit refreshes an entry, and an evicted entry is
// downloaded again on its next add.
func TestAdFileCacheEvictsLeastRecentlyUsed(t *testing.T) {
	cache := useAdFileCache(t, 250)
	useFreshSwitch(t)
	files := map[string][]byte{
		"a": []byte(strings.Repeat("a", 100)),
		"b": []byte(strings.Repeat("b", 100)),
		"c": []byte(strings.Repeat("c", 100)),
	}
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		name := strings.TrimSuffix(strings.TrimPrefix(r.URL.Path, "/"), ".webm")
		serveBytes(files[name])(w, r)
	})
	add := func(name string) {
		t.Helper()
		wantStatus(t, addFile(t, addFileReq{ID: "ad-" + name, Path: srv.URL + "/" + name + ".webm", SHA256: sha256Hex(files[name]), Bytes: 100}), 200)
	}
	add("a")
	add("b")
	add("a") // hit: a is now the most recently used
	if n := srv.requests.Load(); n != 2 {
		t.Fatalf("%d requests after a, b, a; want 2", n)
	}
	add("c") // 300 > 250: the least recently used (b) goes
	if !cache.contains(sha256Hex(files["a"])) || cache.contains(sha256Hex(files["b"])) || !cache.contains(sha256Hex(files["c"])) {
		t.Fatalf("after a, b, a, c the cache holds a=%v b=%v c=%v; want a and c",
			cache.contains(sha256Hex(files["a"])), cache.contains(sha256Hex(files["b"])), cache.contains(sha256Hex(files["c"])))
	}
	if got := cache.sizeBytes(); got != 200 {
		t.Fatalf("cache size %d, want 200", got)
	}
	add("b") // evicted -> downloaded again, and now a (least recently used) goes
	if n := srv.requests.Load(); n != 4 {
		t.Fatalf("%d requests, want 4 (b downloaded again after its eviction)", n)
	}
	if cache.contains(sha256Hex(files["a"])) {
		t.Fatal("a should have been evicted as the least recently used")
	}
}

// An entry larger than the whole cache is played but not stored, and evicts nothing.
func TestAdFileLargerThanTheCacheIsPlayedNotStored(t *testing.T) {
	cache := useAdFileCache(t, 150)
	ms := useFreshSwitch(t)
	small := []byte(strings.Repeat("s", 100))
	big := []byte(strings.Repeat("b", 200))
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if strings.Contains(r.URL.Path, "big") {
			serveBytes(big)(w, r)
			return
		}
		serveBytes(small)(w, r)
	})
	wantStatus(t, addFile(t, addFileReq{ID: "ad-a", Path: srv.URL + "/small.webm", SHA256: sha256Hex(small)}), 200)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-b", Path: srv.URL + "/big.webm", SHA256: sha256Hex(big)}), 200)
	if ms.GetSource("ad-b") == nil {
		t.Fatal("a file larger than the cache was not registered")
	}
	if cache.contains(sha256Hex(big)) || !cache.contains(sha256Hex(small)) {
		t.Fatal("a file larger than the cache was stored, or evicted the small one")
	}
	wantStatus(t, addFile(t, addFileReq{ID: "ad-c", Path: srv.URL + "/big.webm", SHA256: sha256Hex(big)}), 200)
	if n := srv.requests.Load(); n != 3 {
		t.Fatalf("%d requests, want 3 (the big file is fetched each time)", n)
	}
}

// --- without sha256 (an older core, or a legacy upload) ----------------------------------------

// Downloaded before the answer, plays from its opening keyframe, never cached.
func TestAdFileWithoutHashIsDownloadedFirstAndNotCached(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := readTestWebM(t, 30)
	srv := newAdServer(t, serveBytes(body))
	// Exactly the body an older core sends: no sha256, no bytes.
	w := addFileRaw(fmt.Sprintf(`{"id":"ad-1","path":%q,"loop":false}`, srv.URL+"/legacy.webm"))
	wantStatus(t, w, 200)
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests before the answer, want 1 (download first)", n)
	}
	wantStatus(t, addFileRaw(fmt.Sprintf(`{"id":"ad-2","path":%q,"loop":false}`, srv.URL+"/legacy.webm")), 200)
	if n := srv.requests.Load(); n != 2 {
		t.Fatalf("%d requests for two adds without a hash, want 2 (no cache)", n)
	}
	if cache.count() != 0 {
		t.Fatal("a file without a hash was cached")
	}
	time.Sleep(300 * time.Millisecond)
	wantPlaysFromKeyframe(t, ms.GetSource("ad-1"), 30)
	if n := srv.requests.Load(); n != 2 {
		t.Fatalf("playback fetched the address again (%d requests): it must play the downloaded bytes", n)
	}
}

// --- local files: as before --------------------------------------------------------------------

func TestAdFileLocalPathBehavesAsBefore(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: writeTestWebM(t, 30)}), 200)
	src := ms.GetSource("ad-1")
	if src == nil || src.Type() != "file" {
		t.Fatal("a local WebM was not registered as a file source")
	}
	time.Sleep(300 * time.Millisecond)
	wantPlaysFromKeyframe(t, src, 30)

	// IVF: the keyframe preload still happens at registration.
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: writeTestIVF(t, 30)}), 200)
	fs := ms.GetSource("ad-2").(*FileSource)
	fs.mu.RLock()
	preloaded := len(fs.cachedKF)
	fs.mu.RUnlock()
	if preloaded == 0 {
		t.Fatal("a local IVF was not preloaded at registration")
	}
	// A missing local file is still accepted (today's behaviour: the failure surfaces at playback).
	wantStatus(t, addFile(t, addFileReq{ID: "ad-3", Path: "/nonexistent/ad.webm"}), 200)
	if cache.count() != 0 {
		t.Fatal("a local file went into the cache")
	}
}

// --- metric ------------------------------------------------------------------------------------

func TestAdFileCounter(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	useFreshSwitch(t)
	body := []byte("counted")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	before := map[string]float64{}
	for _, r := range []string{"hit", "miss", "uncached", "error"} {
		before[r] = adFileCounterValue(r)
	}
	addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash})
	addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash})
	addFile(t, addFileReq{ID: "ad-3", Path: srv.URL + "/c1.webm"})
	addFile(t, addFileReq{ID: "ad-a", Path: srv.URL + "/c1.webm", SHA256: sha256Hex([]byte("wrong"))})
	for r, want := range map[string]float64{"hit": 1, "miss": 1, "uncached": 1, "error": 1} {
		if got := adFileCounterValue(r) - before[r]; got != want {
			t.Errorf("result=%s rose by %v, want %v", r, got, want)
		}
	}
}

func adFileCounterValue(result string) float64 {
	var m dto.Metric
	if err := adFileTotal.WithLabelValues(result).Write(&m); err != nil {
		return -1
	}
	return m.GetCounter().GetValue()
}

func adFileErrorValue(reason string) float64 {
	var m dto.Metric
	if err := adFileErrorsTotal.WithLabelValues(reason).Write(&m); err != nil {
		return -1
	}
	return m.GetCounter().GetValue()
}

func addFileCtx(t *testing.T, ctx context.Context, req addFileReq) *httptest.ResponseRecorder {
	t.Helper()
	raw, err := json.Marshal(req)
	if err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequest("POST", "/api/sources/file", strings.NewReader(string(raw))).WithContext(ctx)
	w := httptest.NewRecorder()
	handleAddFileSource(w, r)
	return w
}

// newGate returns a channel a test server blocks on and its opener; the opener is safe to call
// more than once and is called at cleanup, so a failing test never leaves a server blocked.
func newGate(t *testing.T) (<-chan struct{}, func()) {
	t.Helper()
	ch := make(chan struct{})
	var once sync.Once
	open := func() { once.Do(func() { close(ch) }) }
	t.Cleanup(open)
	return ch, open
}

// --- round 1 fixes -----------------------------------------------------------------------------

// D. The caller leaves (the viewer closed the app, the core's request is dropped) while the file
// downloads: nothing is registered and it is counted, but the download of a hashed file goes on
// and is stored, so the next viewer gets a cache hit.
func TestAdFileCallerLeavesDuringTheDownload(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("still wanted by the next viewer")
	hash := sha256Hex(body)
	gate, open := newGate(t)
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !waitGate(r, gate) {
			return
		}
		serveBytes(body)(w, r)
	})
	before := adFileErrorValue("cancelled")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan *httptest.ResponseRecorder, 1)
	go func() {
		done <- addFileCtx(t, ctx, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))})
	}()
	waitUntil(t, 3*time.Second, "the download to start", func() bool { return srv.requests.Load() == 1 })
	waitForWaiters(t, cache, hashKey(hash), 1)
	cancel()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("the add did not stop waiting when its caller left")
	}
	wantNotRegistered(t, ms, "ad-1")
	if got := adFileErrorValue("cancelled") - before; got != 1 {
		t.Fatalf("cancelled rose by %v, want 1", got)
	}
	open()
	waitUntil(t, 3*time.Second, "the abandoned download to be stored", func() bool { return cache.contains(hash) })
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}), 200)
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests, want 1 (the next viewer is a cache hit)", n)
	}
}

// D. The check right before registering: a caller already gone when the bytes are in hand (here a
// cache hit, which never waits) registers nothing.
func TestAdFileCallerGoneBeforeRegisteringRegistersNothing(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("cached")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
	before := adFileErrorValue("cancelled")
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	addFileCtx(t, ctx, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash})
	wantNotRegistered(t, ms, "ad-2")
	if got := adFileErrorValue("cancelled") - before; got != 1 {
		t.Fatalf("cancelled rose by %v, want 1", got)
	}
	// A local file too: the check sits right before AddSource for every path.
	addFileCtx(t, ctx, addFileReq{ID: "ad-3", Path: writeTestWebM(t, 3)})
	wantNotRegistered(t, ms, "ad-3")
}

// A. A slow link: the first add is answered "not ready" at about the answer timeout; a second add
// after that deadline is answered at once; the download goes on and, once stored, an add is a hit.
// One request to the file server throughout.
func TestAdFileSlowDownloadKeepsGoingAfterTheAnswer(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	// 1 s, so that "at once" (under 500 ms, roomy for a loaded runner) still tells apart an add that
	// wrongly waited a whole answer timeout from its own arrival.
	adFileAnswerTimeout = time.Second
	adFileDownloadTimeout = 10 * time.Second
	body := readTestWebM(t, 3)
	hash := sha256Hex(body)
	gate, open := newGate(t)
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Length", strconv.Itoa(len(body)))
		w.(http.Flusher).Flush()
		if !waitGate(r, gate) {
			return
		}
		w.Write(body)
	})
	req := func(id string) addFileReq {
		return addFileReq{ID: id, Path: srv.URL + "/c1.webm", SHA256: hash, Bytes: int64(len(body))}
	}
	start := time.Now()
	w := addFile(t, req("ad-1"))
	took := time.Since(start)
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "not ready") {
		t.Fatalf("reason %q, want not ready", w.Body.String())
	}
	if took < 900*time.Millisecond || took > 3*time.Second {
		t.Fatalf("first add answered after %v, want about 1s", took)
	}
	wantNotRegistered(t, ms, "ad-1")

	start = time.Now()
	w = addFile(t, req("ad-2"))
	took = time.Since(start)
	wantStatus(t, w, 502)
	if took > 500*time.Millisecond {
		t.Fatalf("an add after the deadline waited %v, want an answer at once", took)
	}
	wantNotRegistered(t, ms, "ad-2")
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests while one download runs, want 1", n)
	}

	open()
	waitUntil(t, 3*time.Second, "the download to be stored", func() bool { return cache.contains(hash) })
	wantStatus(t, addFile(t, req("ad-3")), 200)
	if ms.GetSource("ad-3") == nil {
		t.Fatal("the add after the download finished did not register its source")
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests, want 1", n)
	}
}

// A + B. The download timeout ends a hashed download: the add waiting on it gets the timeout, the
// in-flight entry is cleared, and the failure is remembered (the next add makes no request).
func TestAdFileDownloadTimeoutIsRemembered(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	useTestClock(cache)
	ms := useFreshSwitch(t)
	adFileAnswerTimeout = 3 * time.Second
	adFileDownloadTimeout = 300 * time.Millisecond
	srv := hangingServer(t, true)
	hash := sha256Hex([]byte("never finishes"))
	start := time.Now()
	w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/slow.webm", SHA256: hash})
	took := time.Since(start)
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "timed out") {
		t.Fatalf("reason %q, want a timeout", w.Body.String())
	}
	if took < 250*time.Millisecond || took > 2*time.Second {
		t.Fatalf("answered after %v, want about the 300ms download timeout", took)
	}
	if n := cache.inflightCount(); n != 0 {
		t.Fatalf("%d downloads still in flight after the timeout", n)
	}
	w = addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/slow.webm", SHA256: hash})
	wantStatus(t, w, 502)
	if !strings.HasPrefix(w.Body.String(), "recent failure: ") {
		t.Fatalf("reason %q, want the remembered timeout", w.Body.String())
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests, want 1", n)
	}
	wantNotRegistered(t, ms, "ad-1")
	wantNotRegistered(t, ms, "ad-2")
}

// E. Redirects: followed on the same host:port, at most 3 hops; to another host refused without
// naming it.
func TestAdFileRedirects(t *testing.T) {
	useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := []byte("redirected ad")
	other := newAdServer(t, serveBytes(body))
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/same.webm":
			http.Redirect(w, r, "/file.webm", http.StatusFound)
		case "/other.webm":
			http.Redirect(w, r, other.URL+"/file.webm", http.StatusFound)
		case "/three.webm":
			http.Redirect(w, r, "/two.webm", http.StatusFound)
		case "/two.webm":
			http.Redirect(w, r, "/one.webm", http.StatusFound)
		case "/one.webm":
			http.Redirect(w, r, "/file.webm", http.StatusFound)
		case "/loop.webm":
			http.Redirect(w, r, "/loop.webm", http.StatusFound)
		default:
			serveBytes(body)(w, r)
		}
	})
	wantStatus(t, addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/same.webm"}), 200)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/three.webm"}), 200)

	w := addFile(t, addFileReq{ID: "ad-3", Path: srv.URL + "/other.webm"})
	wantStatus(t, w, 502)
	otherAddr := strings.TrimPrefix(other.URL, "http://")
	if !strings.Contains(w.Body.String(), "redirect") || strings.Contains(w.Body.String(), otherAddr) {
		t.Fatalf("reason %q: want a refused redirect that does not name the target", w.Body.String())
	}
	if n := other.requests.Load(); n != 0 {
		t.Fatalf("the other host got %d requests, want 0", n)
	}
	wantNotRegistered(t, ms, "ad-3")

	before := srv.requests.Load()
	w = addFile(t, addFileReq{ID: "ad-a", Path: srv.URL + "/loop.webm"})
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "redirect") {
		t.Fatalf("reason %q, want a refused redirect", w.Body.String())
	}
	if n := srv.requests.Load() - before; n != 4 {
		t.Fatalf("%d requests for a redirect loop, want 4 (the first and 3 hops)", n)
	}
	wantNotRegistered(t, ms, "ad-a")
}

// E. The redirect rule itself, including https to http (no TLS server needed).
func TestAdFileRedirectCheck(t *testing.T) {
	mk := func(u string) *http.Request {
		r, err := http.NewRequest("GET", u, nil)
		if err != nil {
			t.Fatal(err)
		}
		return r
	}
	for _, tc := range []struct {
		name string
		via  []string
		next string
		ok   bool
	}{
		{"same host", []string{"http://media.example.org/a.webm"}, "http://media.example.org/b.webm", true},
		{"same host, explicit default port", []string{"http://media.example.org/a.webm"}, "http://media.example.org:80/b.webm", true},
		{"https to https", []string{"https://media.example.org/a.webm"}, "https://media.example.org/b.webm", true},
		{"https to http", []string{"https://media.example.org:8443/a.webm"}, "http://media.example.org:8443/b.webm", false},
		{"other host", []string{"http://media.example.org/a.webm"}, "http://cdn.example.org/b.webm", false},
		{"other port", []string{"http://media.example.org/a.webm"}, "http://media.example.org:8080/b.webm", false},
		{"third hop", []string{"http://media.example.org/1", "http://media.example.org/2", "http://media.example.org/3"}, "http://media.example.org/4", true},
		{"fourth hop", []string{"http://media.example.org/1", "http://media.example.org/2", "http://media.example.org/3", "http://media.example.org/4"}, "http://media.example.org/5", false},
		{"https to http on the same host, after an https hop", []string{"https://media.example.org/1", "https://media.example.org/2"}, "http://media.example.org/3", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var via []*http.Request
			for _, u := range tc.via {
				via = append(via, mk(u))
			}
			err := adFileCheckRedirect(mk(tc.next), via)
			if (err == nil) != tc.ok {
				t.Fatalf("err %v, want ok=%v", err, tc.ok)
			}
			if err != nil && strings.Contains(err.Error(), "example.org") {
				t.Fatalf("the refusal %q names an address", err)
			}
		})
	}
}

// C. Concurrent adds of one address without a sha256 share one download and its bytes; nothing is
// stored; every add registers its source.
func TestAdFileConcurrentUnhashedAddsDownloadOnce(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	body := readTestWebM(t, 3)
	gate, open := newGate(t)
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !waitGate(r, gate) {
			return
		}
		serveBytes(body)(w, r)
	})
	path := srv.URL + "/legacy.webm"
	ids := []string{"ad-1", "ad-2", "ad-3"}
	codes := make([]int, len(ids))
	var wg sync.WaitGroup
	for i, id := range ids {
		wg.Add(1)
		go func(i int, id string) {
			defer wg.Done()
			codes[i] = addFile(t, addFileReq{ID: id, Path: path}).Code
		}(i, id)
	}
	waitForWaiters(t, cache, adFileKey("", path), len(ids))
	open()
	wg.Wait()
	for i, c := range codes {
		if c != 200 {
			t.Fatalf("add %d answered %d, want 200", i, c)
		}
	}
	if n := srv.requests.Load(); n != 1 {
		t.Fatalf("%d requests for %d concurrent adds of one address, want 1", n, len(ids))
	}
	if cache.count() != 0 {
		t.Fatal("a file without a sha256 was stored")
	}
	for _, id := range ids {
		if ms.GetSource(id) == nil {
			t.Fatalf("%s not registered", id)
		}
	}
}

// A. A download that panics while adds wait on it: every add gets 502 "internal error", nothing
// is registered, the process survives (a panic outside a handler goroutine would end the test
// binary), the in-flight entry is cleared, and after the remembered failure a later add tries again.
func TestAdFilePanickingDownloadIsContained(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	clock := useTestClock(cache)
	ms := useFreshSwitch(t)
	quietLog(t)
	body := []byte("fine the second time")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	gate, open := newGate(t)
	prevFetch := adFileFetchFunc
	adFileFetchFunc = func(ctx context.Context, f adFileFetchParams) ([]byte, error) {
		<-gate
		panic("injected download panic")
	}
	t.Cleanup(func() { adFileFetchFunc = prevFetch })
	before := adFileErrorValue("internal")
	ids := []string{"ad-1", "ad-2", "ad-3"}
	bodies := make([]string, len(ids))
	codes := make([]int, len(ids))
	var wg sync.WaitGroup
	for i, id := range ids {
		wg.Add(1)
		go func(i int, id string) {
			defer wg.Done()
			w := addFile(t, addFileReq{ID: id, Path: srv.URL + "/c1.webm", SHA256: hash})
			codes[i], bodies[i] = w.Code, w.Body.String()
		}(i, id)
	}
	waitForWaiters(t, cache, hashKey(hash), len(ids))
	open()
	wg.Wait()
	for i := range ids {
		if codes[i] != 502 || !strings.Contains(bodies[i], "internal error") {
			t.Fatalf("add %d: %d %q, want 502 internal error", i, codes[i], bodies[i])
		}
		wantNotRegistered(t, ms, ids[i])
	}
	if got := adFileErrorValue("internal") - before; got != float64(len(ids)) {
		t.Fatalf("internal rose by %v, want %d", got, len(ids))
	}
	if n := cache.inflightCount(); n != 0 {
		t.Fatalf("%d downloads in flight after the panic", n)
	}
	adFileFetchFunc = prevFetch
	clock.advance(adFileFailureTTL + time.Second)
	wantStatus(t, addFile(t, addFileReq{ID: "ad-a", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
}

// G. The cache-size gauge follows every store and eviction.
func TestAdFileCacheBytesGauge(t *testing.T) {
	gauge := func() float64 {
		var m dto.Metric
		if err := adFileCacheBytes.Write(&m); err != nil {
			t.Fatal(err)
		}
		return m.GetGauge().GetValue()
	}
	c := newAdFileCache(250, adFileCacheBytes)
	t.Cleanup(func() { adFileCacheBytes.Set(float64(adFiles.sizeBytes())) })
	load := func(s string, n int) {
		t.Helper()
		data := []byte(strings.Repeat(s, n))
		hash := sha256Hex(data)
		_, _, err := c.load(context.Background(), hashKey(hash), hash,
			func(context.Context) ([]byte, error) { return data, nil }, time.Second, time.Second)
		if err != nil {
			t.Fatal(err)
		}
	}
	load("a", 100)
	if g := gauge(); g != 100 {
		t.Fatalf("gauge %v after one 100-byte store, want 100", g)
	}
	load("b", 100)
	if g := gauge(); g != 200 {
		t.Fatalf("gauge %v after two stores, want 200", g)
	}
	load("c", 120) // evicts a: 100 + 120
	if g := gauge(); g != 220 || c.sizeBytes() != 220 {
		t.Fatalf("gauge %v (cache %d) after an eviction, want 220", g, c.sizeBytes())
	}
	load("d", 300) // larger than the cache: not stored, nothing evicted
	if g := gauge(); g != 220 {
		t.Fatalf("gauge %v after a file too large to store, want 220", g)
	}
}

// F. The hard limit is 128 MiB: a file between the old 64 MiB and 128 MiB is accepted. Shown with a
// shortened limit (2048 standing for 128 MiB): 1500 and 2048 bytes are accepted, 2049 refused.
func TestAdFileHardLimitIs128MiB(t *testing.T) {
	if adFileMaxBytesDefault != 128<<20 {
		t.Fatalf("hard limit %d, want 128 MiB", adFileMaxBytesDefault)
	}
	useAdFileCache(t, adFileCacheMaxBytes)
	useFreshSwitch(t)
	adFileMaxBytes = 2048
	for _, tc := range []struct {
		id   string
		n    int
		want int
	}{{"ad-1", 1500, 200}, {"ad-2", 2048, 200}, {"ad-3", 2049, 422}} {
		body := []byte(strings.Repeat("m", tc.n))
		srv := newAdServer(t, serveChunked(body))
		wantStatus(t, addFile(t, addFileReq{ID: tc.id, Path: srv.URL + "/big.webm", SHA256: sha256Hex(body)}), tc.want)
	}
}

// --- round 2 -----------------------------------------------------------------------------------

// A download that fails after every add waiting on it was answered is counted once, with its real
// reason (the adds counted their own "not_ready").
func TestAdFileUnwaitedDownloadFailureIsCountedOnce(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	useFreshSwitch(t)
	adFileAnswerTimeout = 300 * time.Millisecond
	adFileDownloadTimeout = 10 * time.Second
	gate, open := newGate(t)
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !waitGate(r, gate) {
			return
		}
		http.NotFound(w, r)
	})
	statusBefore, notReadyBefore := adFileErrorValue(adErrStatus), adFileErrorValue(adErrNotReady)
	w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/gone.webm", SHA256: sha256Hex([]byte("gone"))})
	wantStatus(t, w, 502)
	open()
	waitUntil(t, 3*time.Second, "the download to end", func() bool { return cache.inflightCount() == 0 })
	if got := adFileErrorValue(adErrStatus) - statusBefore; got != 1 {
		t.Fatalf("status rose by %v, want 1 (the unwaited 404, counted once)", got)
	}
	if got := adFileErrorValue(adErrNotReady) - notReadyBefore; got != 1 {
		t.Fatalf("not_ready rose by %v, want 1 (the add itself)", got)
	}
}

// 1. At most adFileMaxDownloads downloads run at once. Another file's add is answered "busy" at
// once: no request for it, nothing in flight for it, nothing remembered, so it succeeds as soon as
// a slot is free. Joining a download already in flight is not limited.
func TestAdFileDownloadsAreBounded(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	cache.maxDownloads = 1
	ms := useFreshSwitch(t)
	held := []byte("held open")
	other := []byte("another file")
	gate, open := newGate(t)
	var otherRequests atomic.Int64
	srv := newAdServer(t, func(w http.ResponseWriter, r *http.Request) {
		if strings.Contains(r.URL.Path, "other") {
			otherRequests.Add(1)
			serveBytes(other)(w, r)
			return
		}
		if !waitGate(r, gate) {
			return
		}
		serveBytes(held)(w, r)
	})
	heldReq := func(id string) addFileReq {
		return addFileReq{ID: id, Path: srv.URL + "/held.webm", SHA256: sha256Hex(held)}
	}
	otherReq := addFileReq{ID: "ad-b", Path: srv.URL + "/other.webm", SHA256: sha256Hex(other)}

	codes := make([]int, 2)
	var wg sync.WaitGroup
	for i, id := range []string{"ad-1", "ad-2"} {
		wg.Add(1)
		go func(i int, id string) {
			defer wg.Done()
			codes[i] = addFile(t, heldReq(id)).Code
		}(i, id)
	}
	// Both adds of the held file share its one download: joining is not limited.
	waitForWaiters(t, cache, hashKey(sha256Hex(held)), 2)

	before := adFileErrorValue("busy")
	start := time.Now()
	w := addFile(t, otherReq)
	took := time.Since(start)
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "busy") {
		t.Fatalf("reason %q, want busy", w.Body.String())
	}
	if took > 500*time.Millisecond {
		t.Fatalf("a busy add took %v, want an answer at once", took)
	}
	if n := otherRequests.Load(); n != 0 {
		t.Fatalf("%d requests for the refused file, want 0", n)
	}
	if n := cache.inflightCount(); n != 1 {
		t.Fatalf("%d downloads in flight, want 1 (the held one only)", n)
	}
	if n := cache.failureCount(); n != 0 {
		t.Fatalf("%d remembered failures after a busy answer, want 0", n)
	}
	if got := adFileErrorValue("busy") - before; got != 1 {
		t.Fatalf("busy rose by %v, want 1", got)
	}
	wantNotRegistered(t, ms, "ad-b")

	open()
	wg.Wait()
	if codes[0] != 200 || codes[1] != 200 {
		t.Fatalf("held-file adds answered %v, want both 200", codes)
	}
	wantStatus(t, addFile(t, otherReq), 200)
	if n := otherRequests.Load(); n != 1 {
		t.Fatalf("%d requests for the other file after the slot freed, want 1", n)
	}
}

// panicGauge panics on Set: it stands for any fault while a download's result is published.
type panicGauge struct{ prometheus.Gauge }

func (panicGauge) Set(float64) { panic("injected gauge panic") }

// 2. A panic while a download's result is published (here in the store) does not end the
// process: the waiting add gets 502 internal, nothing is left in flight, the mutex is free, and a
// later add works.
func TestAdFilePanicWhilePublishingIsContained(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	quietLog(t)
	body := []byte("stored under a faulty gauge")
	hash := sha256Hex(body)
	srv := newAdServer(t, serveBytes(body))
	cache.gauge = panicGauge{}
	w := addFile(t, addFileReq{ID: "ad-1", Path: srv.URL + "/c1.webm", SHA256: hash})
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "internal error") {
		t.Fatalf("reason %q, want internal error", w.Body.String())
	}
	wantNotRegistered(t, ms, "ad-1")
	if n := cache.inflightCount(); n != 0 { // also proves the mutex is free
		t.Fatalf("%d downloads in flight after the panic", n)
	}
	cache.mu.Lock()
	cache.gauge = nil
	cache.mu.Unlock()
	wantStatus(t, addFile(t, addFileReq{ID: "ad-2", Path: srv.URL + "/c1.webm", SHA256: hash}), 200)
	if ms.GetSource("ad-2") == nil {
		t.Fatal("the add after the contained panic did not register its source")
	}
}

// 2. A fetch that returns neither an error nor bytes is an internal error, never an empty entry.
func TestAdFileFetchWithNoDataIsAnInternalError(t *testing.T) {
	cache := useAdFileCache(t, adFileCacheMaxBytes)
	ms := useFreshSwitch(t)
	prevFetch := adFileFetchFunc
	adFileFetchFunc = func(context.Context, adFileFetchParams) ([]byte, error) { return nil, nil }
	t.Cleanup(func() { adFileFetchFunc = prevFetch })
	hash := sha256Hex([]byte("nothing"))
	w := addFile(t, addFileReq{ID: "ad-1", Path: "http://media.example.org/c1.webm", SHA256: hash})
	wantStatus(t, w, 502)
	if !strings.Contains(w.Body.String(), "internal error") {
		t.Fatalf("reason %q, want internal error", w.Body.String())
	}
	if cache.count() != 0 || cache.contains(hash) {
		t.Fatal("a fetch with no data was stored")
	}
	wantNotRegistered(t, ms, "ad-1")
}

// 2. A size count that has gone wrong (here: above the limit with nothing stored) must not make the
// eviction loop dereference a missing entry.
func TestAdFileStoreSurvivesWrongSizeAccounting(t *testing.T) {
	c := newAdFileCache(250, nil)
	c.size = 1000 // wrong: the list is empty
	data := []byte(strings.Repeat("x", 100))
	hash := sha256Hex(data)
	_, _, err := c.load(context.Background(), hashKey(hash), hash,
		func(context.Context) ([]byte, error) { return data, nil }, time.Second, time.Second)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if !c.contains(hash) || c.sizeBytes() != 100 {
		t.Fatalf("contains=%v size=%d after a store with a wrong size count, want stored and 100", c.contains(hash), c.sizeBytes())
	}
}
