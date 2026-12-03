package main

// Remote ad files for POST /api/sources/file.
//
// mm-core registers a pre-roll on the node that holds the viewer with an http(s) address, and
// (newer cores) the file's SHA-256 and size. The switch has the bytes in hand BEFORE it answers, so
// a node that cannot fetch the file answers with an error and registers nothing: the core then
// leaves the viewer on the stream and counts no impression. Before this, the address was opened
// only at the first subscriber and a failure was only logged, so the viewer saw black while the ad
// was counted.
//
// Two time limits. An add waits at most adFileAnswerTimeout for the bytes, measured from the start
// of the download it waits on. A download of a file WITH a sha256 runs on, bound to no request, for
// up to adFileDownloadTimeout, and a success is stored: on a slow link the viewers who join while
// it runs are answered "not ready", and the next one after it finishes gets a cache hit. A file
// WITHOUT a sha256 is never stored, so its download is bounded by the answer timeout.
//
// One download per file at a time: adds of the same file (by sha256, or by address without one)
// share it. A failed download is remembered for adFileFailureTTL, and an add for that file inside
// it is answered at once with the same status, without a request to the file server. At most
// adFileMaxDownloads downloads run at once; an add that would start another is answered "busy".
//
// Playback still starts at the first subscriber (internal spec 2026-10-11 D11): only the bytes are
// loaded here.

import (
	"bytes"
	"container/list"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"runtime/debug"
	"strings"
	"sync"
	"time"

	"github.com/prometheus/client_golang/prometheus"
)

const (
	// adFileAnswerTimeoutDefault: the longest an add waits for the bytes, from the start of the
	// download it waits on. Also the whole time limit of a download without a sha256.
	adFileAnswerTimeoutDefault = 5 * time.Second
	// adFileDownloadTimeoutDefault: the longest one download of a file with a sha256 may run,
	// body included. It goes on after the adds waiting on it were answered.
	adFileDownloadTimeoutDefault = 60 * time.Second
	// adFileMaxBytesDefault is the hard upper size of any ad file, whatever the core names. Not
	// below the default upload cap (100 MB): the main server played legacy uploads of that size.
	adFileMaxBytesDefault int64 = 128 << 20
	// adFileCacheMaxBytes is the total size of the in-memory cache.
	adFileCacheMaxBytes int64 = 128 << 20
	// adFileFailureTTL: how long a failed download is remembered.
	adFileFailureTTL = 30 * time.Second
	// adFileFailureMax bounds the remembered failures.
	adFileFailureMax = 256
	// adFileUnknownSizeReserve: the most buffer reserved up front when the core names no size,
	// whatever Content-Length says.
	adFileUnknownSizeReserve int64 = 4 << 20
	// adFileMaxRedirects: redirects followed, each to the first request's host:port only.
	adFileMaxRedirects = 3
	// adFileMaxDownloads bounds the downloads running at once. Each may run for the download
	// timeout and reserves the named size up front (up to the hard limit), outside the cache's
	// own limit: on a small rented relay that memory must stay bounded.
	adFileMaxDownloads = 4
)

// Package variables so tests can shorten or replace them; production never changes them. They
// are read by the add's own goroutine when it starts, never by a download running in the
// background.
var (
	adFileAnswerTimeout   = adFileAnswerTimeoutDefault
	adFileDownloadTimeout = adFileDownloadTimeoutDefault
	adFileMaxBytes        = adFileMaxBytesDefault
	adFiles               = newAdFileCache(adFileCacheMaxBytes, adFileCacheBytes)
	adFileHTTPClient      = &http.Client{CheckRedirect: adFileCheckRedirect}
	adFileFetchFunc       = fetchAdFile
)

// isRemoteAdPath reports whether the add-file route must download path before answering.
func isRemoteAdPath(path string) bool {
	return strings.HasPrefix(path, "http://") || strings.HasPrefix(path, "https://")
}

// isSHA256Hex reports whether s is 64 lower-case hex characters.
func isSHA256Hex(s string) bool {
	if len(s) != 64 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if (c < '0' || c > '9') && (c < 'a' || c > 'f') {
			return false
		}
	}
	return true
}

// adFileKey names one file for the in-flight downloads and the remembered failures: its sha256
// when the core gave one, else its address.
func adFileKey(hash, path string) string {
	if hash != "" {
		return "sha256:" + hash
	}
	return "path:" + path
}

// adFileKeyLabel is a key as it may be logged: 8 characters of the hash, never the address.
func adFileKeyLabel(key string) string {
	if h, ok := strings.CutPrefix(key, "sha256:"); ok && len(h) >= 8 {
		return h[:8]
	}
	return "(no sha256)"
}

// Error kinds: the reason label of mm_switch_ad_file_errors_total. A fixed set.
const (
	adErrFetch         = "fetch"          // transport error: refused, reset, DNS, …
	adErrStatus        = "status"         // the file server answered 400 or more
	adErrTimeout       = "timeout"        // the download ran out of time
	adErrNotReady      = "not_ready"      // the add's wait ran out; the download goes on
	adErrSize          = "size"           // wrong size, over the limit, or empty
	adErrHash          = "hash"           // the body's SHA-256 differs
	adErrRedirect      = "redirect"       // a redirect the rules refuse
	adErrRecentFailure = "recent_failure" // answered from a remembered failure
	adErrCancelled     = "cancelled"      // the caller left
	adErrInternal      = "internal"       // the download panicked, or returned no error and no bytes
	adErrBusy          = "busy"           // too many downloads running; not remembered
)

// adFileError is a refused ad file: status is the HTTP status the add-file route answers with
// (502 could not fetch, timed out or not ready, 422 wrong size or hash), kind the metric reason,
// reason the short plain text (never an address).
type adFileError struct {
	status int
	kind   string
	reason string
}

func (e *adFileError) Error() string { return e.reason }

// asAdFileError returns err as an *adFileError, wrapping any other error as a fetch failure.
func asAdFileError(err error) *adFileError {
	var ae *adFileError
	if errors.As(err, &ae) {
		return ae
	}
	return &adFileError{502, adErrFetch, "fetch failed: " + err.Error()}
}

func adFileStatus(err error) int { return asAdFileError(err).status }

var errAdFileRedirect = errors.New("redirect refused")

// adFileCheckRedirect follows at most adFileMaxRedirects redirects, each to the first request's
// host:port, and never from https to http. The refusal names no address.
func adFileCheckRedirect(req *http.Request, via []*http.Request) error {
	if len(via) == 0 {
		return nil
	}
	if len(via) > adFileMaxRedirects {
		return errAdFileRedirect
	}
	if adFileHostPort(req.URL) != adFileHostPort(via[0].URL) {
		return errAdFileRedirect
	}
	if req.URL.Scheme != "https" {
		for _, v := range via {
			if v.URL.Scheme == "https" {
				return errAdFileRedirect
			}
		}
	}
	return nil
}

func adFileHostPort(u *url.URL) string {
	port := u.Port()
	if port == "" {
		port = "80"
		if u.Scheme == "https" {
			port = "443"
		}
	}
	return net.JoinHostPort(strings.ToLower(u.Hostname()), port)
}

// adFileFetchParams is everything one download needs, captured when the add starts so that a
// download running on in the background reads no package variable.
type adFileFetchParams struct {
	url       string
	wantBytes int64 // > 0: the size the core names
	wantHash  string
	maxBytes  int64
	timeout   time.Duration // the deadline is ctx's; this names it in the reason
	client    *http.Client
}

// fetchAdFile downloads f.url within ctx. It never reads more than f.wantBytes when that is given,
// nor more than f.maxBytes in any case, plus the one byte that proves a body longer than that. A
// body of another size than f.wantBytes, and, with f.wantHash, a body whose SHA-256 differs, is
// refused.
func fetchAdFile(ctx context.Context, f adFileFetchParams) ([]byte, error) {
	limit := f.maxBytes
	if f.wantBytes > 0 {
		if f.wantBytes > limit {
			return nil, &adFileError{422, adErrSize, fmt.Sprintf("named size %d bytes is over the %d byte limit", f.wantBytes, limit)}
		}
		limit = f.wantBytes
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, f.url, nil)
	if err != nil {
		return nil, &adFileError{502, adErrFetch, "fetch failed: bad address"}
	}
	resp, err := f.client.Do(req)
	if err != nil {
		return nil, fetchFailure(ctx, f.timeout, err)
	}
	defer resp.Body.Close() // unread: closes the connection rather than draining it
	if resp.StatusCode >= 400 {
		return nil, &adFileError{502, adErrStatus, fmt.Sprintf("fetch failed: http status %d", resp.StatusCode)}
	}
	if n := resp.ContentLength; n >= 0 {
		if f.wantBytes > 0 && n != f.wantBytes {
			return nil, &adFileError{422, adErrSize, fmt.Sprintf("size %d bytes, want %d", n, f.wantBytes)}
		}
		if n > limit {
			return nil, &adFileError{422, adErrSize, fmt.Sprintf("size %d bytes is over the %d byte limit", n, limit)}
		}
	}
	// Reserve the size the core names; otherwise at most adFileUnknownSizeReserve up front.
	var buf bytes.Buffer
	if f.wantBytes > 0 {
		buf.Grow(int(f.wantBytes) + 1)
	} else if n := resp.ContentLength; n > 0 {
		buf.Grow(int(min(n+1, adFileUnknownSizeReserve)))
	}
	if _, err := buf.ReadFrom(io.LimitReader(resp.Body, limit+1)); err != nil {
		return nil, fetchFailure(ctx, f.timeout, err)
	}
	data := buf.Bytes()
	switch {
	case int64(len(data)) > limit && f.wantBytes > 0:
		return nil, &adFileError{422, adErrSize, fmt.Sprintf("body longer than the named %d bytes", f.wantBytes)}
	case int64(len(data)) > limit:
		return nil, &adFileError{422, adErrSize, fmt.Sprintf("body over the %d byte limit", limit)}
	case f.wantBytes > 0 && int64(len(data)) != f.wantBytes:
		return nil, &adFileError{422, adErrSize, fmt.Sprintf("size %d bytes, want %d", len(data), f.wantBytes)}
	case len(data) == 0:
		return nil, &adFileError{422, adErrSize, "empty body"}
	}
	if f.wantHash != "" {
		sum := sha256.Sum256(data)
		if got := hex.EncodeToString(sum[:]); got != f.wantHash {
			return nil, &adFileError{422, adErrHash, fmt.Sprintf("sha256 mismatch: got %s, want %s", got[:8], f.wantHash[:8])}
		}
	}
	return data, nil
}

// fetchFailure turns a transport error into a short 502 reason, without the address.
func fetchFailure(ctx context.Context, timeout time.Duration, err error) error {
	if errors.Is(err, errAdFileRedirect) {
		return &adFileError{502, adErrRedirect, "fetch failed: redirect refused"}
	}
	if errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return &adFileError{502, adErrTimeout, fmt.Sprintf("fetch timed out after %v", timeout)}
	}
	var ue *url.Error
	if errors.As(err, &ue) {
		err = ue.Err
	}
	return &adFileError{502, adErrFetch, "fetch failed: " + err.Error()}
}

// loadRemoteAdFile returns the bytes of the remote ad the add-file route registers as source id:
// with a hash from the cache (downloading it on a miss), without one downloaded and not kept. It
// stops waiting when ctx (the add's request) is done; the download goes on.
func loadRemoteAdFile(ctx context.Context, id, path, hash string, wantBytes int64) ([]byte, error) {
	answer, download := adFileAnswerTimeout, adFileDownloadTimeout
	if hash == "" {
		download = answer // never stored: no point downloading after the answer
	}
	f := adFileFetchParams{url: path, wantBytes: wantBytes, wantHash: hash, maxBytes: adFileMaxBytes,
		timeout: download, client: adFileHTTPClient}
	fetch := adFileFetchFunc
	key := adFileKey(hash, path)
	label := adFileKeyLabel(key)
	start := time.Now()

	data, how, err := adFiles.load(ctx, key, hash,
		func(dctx context.Context) ([]byte, error) { return fetch(dctx, f) }, answer, download)
	if err == nil && wantBytes > 0 && int64(len(data)) != wantBytes {
		err = &adFileError{422, adErrSize, fmt.Sprintf("file is %d bytes, want %d", len(data), wantBytes)}
	}
	if err != nil {
		ae := asAdFileError(err)
		adFileTotal.WithLabelValues("error").Inc()
		adFileErrorsTotal.WithLabelValues(ae.kind).Inc()
		log.Printf("[file-source:%s] ad file %s refused after %v: %v",
			id, label, time.Since(start).Round(time.Millisecond), ae)
		return nil, ae
	}
	took := time.Since(start).Round(time.Millisecond)
	switch {
	case hash == "" && how == adFileFromShared:
		adFileTotal.WithLabelValues("uncached").Inc()
		log.Printf("[file-source:%s] ad file (no sha256): %d bytes from another add's download (waited %v), not cached", id, len(data), took)
	case hash == "":
		adFileTotal.WithLabelValues("uncached").Inc()
		log.Printf("[file-source:%s] ad file (no sha256) downloaded: %d bytes in %v, not cached", id, len(data), took)
	case how == adFileFromCache:
		adFileTotal.WithLabelValues("hit").Inc()
		log.Printf("[file-source:%s] ad file cache hit %s (%d bytes)", id, label, len(data))
	case how == adFileFromShared:
		adFileTotal.WithLabelValues("hit").Inc()
		log.Printf("[file-source:%s] ad file cache hit %s (%d bytes, waited %v for another add's download)", id, label, len(data), took)
	default:
		adFileTotal.WithLabelValues("miss").Inc()
		log.Printf("[file-source:%s] ad file cache miss %s: downloaded %d bytes in %v", id, label, len(data), took)
	}
	return data, nil
}

// adFileOrigin says where load found the bytes.
type adFileOrigin int

const (
	adFileDownloaded adFileOrigin = iota // this add started the download
	adFileFromCache                      // a cache entry
	adFileFromShared                     // another add's download of the same file
)

// adFileFetch downloads one file within ctx.
type adFileFetch func(ctx context.Context) ([]byte, error)

// adFileCache keeps verified ad files in memory, keyed by SHA-256, up to maxBytes in total; the
// least recently used entry goes first. Entries are immutable byte slices shared with the sources
// built from them: nothing may modify one. It also runs the downloads (one per file key at a time)
// and remembers recent failures. Safe for concurrent use. Every method that takes mu releases it
// with defer, so a panic while it is held cannot leave it locked.
type adFileCache struct {
	mu       sync.Mutex
	maxBytes int64
	size     int64
	gauge    prometheus.Gauge // total bytes stored; nil: not reported
	lru      *list.List       // of *adFileEntry; front = most recently used
	entries  map[string]*list.Element
	inflight map[string]*adFileCall   // by adFileKey
	failures map[string]adFileFailure // by adFileKey
	now      func() time.Time         // the clock of the remembered failures
	// maxDownloads bounds the downloads running at once (adFileMaxDownloads; tests lower it).
	maxDownloads int
}

type adFileEntry struct {
	hash string
	data []byte
}

type adFileFailure struct {
	err   *adFileError
	until time.Time
}

// adFileCall is one download in flight; done closes once data and err are set.
type adFileCall struct {
	started time.Time
	done    chan struct{}
	data    []byte
	err     error
	waiting int // adds waiting on it, the one that started it included; guarded by the cache's mu
}

func newAdFileCache(maxBytes int64, gauge prometheus.Gauge) *adFileCache {
	return &adFileCache{
		maxBytes: maxBytes,
		gauge:    gauge,
		lru:      list.New(),
		entries:  make(map[string]*list.Element),
		inflight: make(map[string]*adFileCall),
		failures: make(map[string]adFileFailure),
		now:      time.Now,

		maxDownloads: adFileMaxDownloads,
	}
}

// load returns the file's bytes: from the cache (storeHash set and present), at once as a
// remembered failure, or from the download of key, which it starts when none runs. It waits for
// that download until ctx is done or, with storeHash, until answerTimeout after the download
// started; without storeHash the download itself ends by then. On success a download with
// storeHash is stored, even when every add waiting on it has already been answered.
func (c *adFileCache) load(ctx context.Context, key, storeHash string, fetch adFileFetch, answerTimeout, downloadTimeout time.Duration) ([]byte, adFileOrigin, error) {
	data, call, origin, err := c.begin(key, storeHash, fetch, downloadTimeout)
	if call == nil {
		return data, origin, err
	}
	defer c.leave(call)

	notReady := &adFileError{502, adErrNotReady, "not ready: still downloading"}
	var deadline <-chan time.Time
	if storeHash != "" {
		wait := time.Until(call.started.Add(answerTimeout))
		if wait <= 0 { // the deadline passed before this add arrived: answer at once
			select {
			case <-call.done:
				return call.data, origin, call.err
			default:
				return nil, origin, notReady
			}
		}
		timer := time.NewTimer(wait)
		defer timer.Stop()
		deadline = timer.C
	}
	select {
	case <-call.done:
		return call.data, origin, call.err
	case <-ctx.Done():
		return nil, origin, &adFileError{502, adErrCancelled, "cancelled: the caller left"}
	case <-deadline:
		return nil, origin, notReady
	}
}

// begin answers from the cache or a remembered failure (call nil), or joins or starts key's
// download and returns it with this add counted as waiting.
func (c *adFileCache) begin(key, storeHash string, fetch adFileFetch, downloadTimeout time.Duration) ([]byte, *adFileCall, adFileOrigin, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if storeHash != "" {
		if el, ok := c.entries[storeHash]; ok {
			c.lru.MoveToFront(el)
			return el.Value.(*adFileEntry).data, nil, adFileFromCache, nil
		}
	}
	if e := c.recentFailureLocked(key); e != nil {
		return nil, nil, adFileDownloaded, &adFileError{e.status, adErrRecentFailure, "recent failure: " + e.reason}
	}
	call, ok := c.inflight[key]
	origin := adFileFromShared
	if !ok {
		// Joining a running download is not limited; starting another one is. Not remembered as
		// a failure: the next add may start it as soon as a slot is free.
		if len(c.inflight) >= c.maxDownloads {
			return nil, nil, adFileDownloaded, &adFileError{502, adErrBusy, "busy: too many ad downloads"}
		}
		call = &adFileCall{started: time.Now(), done: make(chan struct{})}
		c.inflight[key] = call
		origin = adFileDownloaded
		go c.download(key, storeHash, call, fetch, downloadTimeout)
	}
	call.waiting++
	return nil, call, origin, nil
}

func (c *adFileCache) leave(call *adFileCall) {
	c.mu.Lock()
	defer c.mu.Unlock()
	call.waiting--
}

// download runs one fetch in its own goroutine, bound to no request. Nothing in it may end the
// process (a panic outside a handler goroutine would, and every stream on the node with it): a
// panic in the fetch becomes a 502 "internal error" for the adds waiting on it, and finish
// contains its own.
func (c *adFileCache) download(key, storeHash string, call *adFileCall, fetch adFileFetch, timeout time.Duration) {
	var data []byte
	var err error
	defer func() {
		if p := recover(); p != nil {
			log.Printf("[ad-file-cache] download %s panicked: %v\n%s", adFileKeyLabel(key), p, debug.Stack())
			data, err = nil, &adFileError{502, adErrInternal, "fetch failed: internal error"}
		}
		c.finish(key, storeHash, call, data, err)
	}()
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	data, err = fetch(ctx)
	if err == nil && len(data) == 0 {
		log.Printf("[ad-file-cache] download %s returned neither bytes nor an error", adFileKeyLabel(key))
		err = &adFileError{502, adErrInternal, "fetch failed: internal error"}
	}
}

// finish publishes a download's result: stores a success (with storeHash) and clears any
// remembered failure, or remembers the failure; then releases the adds waiting on it. A failure
// nobody waits for any more is counted here, since no add will count it.
//
// It runs in download's deferred function, after that one's recover, so it contains its own
// panics: one while publishing leaves no in-flight entry, gives the adds waiting a 502 "internal
// error" and closes done exactly once (publish holds mu only under defer, so it is free again).
// Such a panic is not remembered as a failure.
func (c *adFileCache) finish(key, storeHash string, call *adFileCall, data []byte, err error) {
	released := false // call.done closed
	defer func() {
		p := recover()
		if p == nil {
			return
		}
		log.Printf("[ad-file-cache] publishing download %s panicked: %v\n%s", adFileKeyLabel(key), p, debug.Stack())
		if released { // the adds already have the published result
			return
		}
		if c.abandon(key, call) == 0 {
			adFileErrorsTotal.WithLabelValues(adErrInternal).Inc()
		}
		close(call.done)
	}()
	var ae *adFileError
	if err != nil {
		ae = asAdFileError(err)
		err = ae
	}
	waiting := c.publish(key, storeHash, call, data, ae)
	close(call.done)
	released = true
	switch {
	case ae != nil && waiting == 0:
		adFileErrorsTotal.WithLabelValues(ae.kind).Inc()
		log.Printf("[ad-file-cache] download %s failed after its adds were answered: %v", adFileKeyLabel(key), ae)
	case ae == nil && waiting == 0:
		log.Printf("[ad-file-cache] download %s finished after its adds were answered (%d bytes)", adFileKeyLabel(key), len(data))
	}
}

// abandon is finish's way out of a panic while publishing: the in-flight entry goes and the adds
// waiting get a 502 "internal error". It returns how many wait.
func (c *adFileCache) abandon(key string, call *adFileCall) int {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.inflight[key] == call {
		delete(c.inflight, key)
	}
	call.data, call.err = nil, &adFileError{502, adErrInternal, "fetch failed: internal error"}
	return call.waiting
}

func (c *adFileCache) publish(key, storeHash string, call *adFileCall, data []byte, ae *adFileError) int {
	c.mu.Lock()
	defer c.mu.Unlock()
	delete(c.inflight, key)
	if ae == nil {
		delete(c.failures, key)
		if storeHash != "" {
			c.storeLocked(storeHash, data)
		}
		call.data = data
	} else {
		c.rememberFailureLocked(key, ae)
		call.err = ae
	}
	return call.waiting
}

// storeLocked adds an entry, dropping least recently used ones until it fits. An entry larger
// than the whole cache is not stored (and drops nothing).
func (c *adFileCache) storeLocked(hash string, data []byte) {
	n := int64(len(data))
	if n > c.maxBytes {
		log.Printf("[ad-file-cache] %s: %d bytes is larger than the whole cache (%d), not stored", hash[:8], n, c.maxBytes)
		return
	}
	if _, ok := c.entries[hash]; ok {
		return
	}
	for c.size+n > c.maxBytes {
		back := c.lru.Back()
		if back == nil { // the size count is off: nothing is left to evict, so count again from this entry
			log.Printf("[ad-file-cache] size count %d with no entry left: reset to 0", c.size)
			c.size = 0
			break
		}
		old := back.Value.(*adFileEntry)
		c.lru.Remove(back)
		delete(c.entries, old.hash)
		c.size -= int64(len(old.data))
		log.Printf("[ad-file-cache] evicted %s (%d bytes, least recently used)", old.hash[:8], len(old.data))
	}
	c.entries[hash] = c.lru.PushFront(&adFileEntry{hash: hash, data: data})
	c.size += n
	if c.gauge != nil {
		c.gauge.Set(float64(c.size))
	}
}

// rememberFailureLocked remembers e for key until adFileFailureTTL from now. Expired entries are
// pruned first; if the map is still full, arbitrary other entries go.
func (c *adFileCache) rememberFailureLocked(key string, e *adFileError) {
	now := c.now()
	for k, f := range c.failures {
		if !now.Before(f.until) {
			delete(c.failures, k)
		}
	}
	for k := range c.failures {
		if len(c.failures) < adFileFailureMax {
			break
		}
		if k != key {
			delete(c.failures, k)
		}
	}
	c.failures[key] = adFileFailure{err: e, until: now.Add(adFileFailureTTL)}
}

// recentFailureLocked returns key's remembered failure, or nil (dropping an expired one).
func (c *adFileCache) recentFailureLocked(key string) *adFileError {
	f, ok := c.failures[key]
	if !ok {
		return nil
	}
	if !c.now().Before(f.until) {
		delete(c.failures, key)
		return nil
	}
	return f.err
}

func (c *adFileCache) rememberFailure(key string, e *adFileError) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.rememberFailureLocked(key, e)
}

func (c *adFileCache) recentFailure(key string) *adFileError {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.recentFailureLocked(key)
}

// contains reports whether hash is stored, without refreshing it.
func (c *adFileCache) contains(hash string) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	_, ok := c.entries[hash]
	return ok
}

// count is the number of stored entries.
func (c *adFileCache) count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.entries)
}

// sizeBytes is the total size of the stored entries.
func (c *adFileCache) sizeBytes() int64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.size
}

// waiters is the number of adds waiting on key's download in flight (0 when none runs).
func (c *adFileCache) waiters(key string) int {
	c.mu.Lock()
	defer c.mu.Unlock()
	if call, ok := c.inflight[key]; ok {
		return call.waiting
	}
	return 0
}

// inflightCount is the number of downloads running.
func (c *adFileCache) inflightCount() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.inflight)
}

// failureCount is the number of remembered failures, expired ones included until pruned.
func (c *adFileCache) failureCount() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.failures)
}
