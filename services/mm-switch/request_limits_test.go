package main

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
	"github.com/prometheus/client_golang/prometheus/testutil"
)

const limitsSecret = "limits-secret"

// countingBody reports how much of a request body a handler consumed. The handler is
// called directly: a real server reads ahead, which would hide the answer.
type countingBody struct {
	r    io.Reader
	read int
}

func (c *countingBody) Read(p []byte) (int, error) {
	n, err := c.r.Read(p)
	c.read += n
	return n, err
}

func (c *countingBody) Close() error { return nil }

func authRejections(t *testing.T) map[string]float64 {
	t.Helper()
	out := map[string]float64{}
	for _, reason := range []string{
		rejReasonMissingHeader, rejReasonWrongScheme, rejReasonMalformed, rejReasonInvalidSig,
		rejReasonInvalidPayload, rejReasonExpired, rejReasonWrongRole,
		rejReasonSubjectMismatch, rejReasonSourceMismatch,
	} {
		out[reason] = testutil.ToFloat64(authRejectionsTotal.WithLabelValues(reason))
	}
	return out
}

func rejectionDelta(before, after map[string]float64) (total float64, reasons []string) {
	for k, v := range after {
		if d := v - before[k]; d != 0 {
			total += d
			reasons = append(reasons, k)
		}
	}
	return total, reasons
}

// send drives the exact handler production serves.
func send(t *testing.T, method, path, token string, body io.Reader) (*httptest.ResponseRecorder, *countingBody) {
	t.Helper()
	cb := &countingBody{r: body}
	req := httptest.NewRequest(method, path, nil)
	req.Body = cb
	req.ContentLength = -1
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	rec := httptest.NewRecorder()
	newHandler(limitsSecret, nodeFlavorOrigin).ServeHTTP(rec, req)
	return rec, cb
}

// offerBody is a syntactically valid JSON offer of about size bytes.
func offerBody(t *testing.T, fields map[string]any, size int) io.Reader {
	t.Helper()
	body := map[string]any{"offer": webrtc.SessionDescription{Type: webrtc.SDPTypeOffer, SDP: strings.Repeat("a", size)}}
	for k, v := range fields {
		body[k] = v
	}
	raw, err := json.Marshal(body)
	if err != nil {
		t.Fatal(err)
	}
	return bytes.NewReader(raw)
}

func TestOversizedBodyIsRefusedOnBothOfferRoutes(t *testing.T) {
	setSwitch(NewMediaSwitch())
	for path, tok := range map[string]string{
		"/api/publish/offer": generateToken(limitsSecret, rolePublisher, "stream-1", 60),
		"/api/viewers/offer": generateToken(limitsSecret, roleViewer, "viewer-1-u", 60),
	} {
		rec, cb := send(t, "POST", path, tok, offerBody(t, nil, 1<<20))
		if rec.Code != http.StatusRequestEntityTooLarge {
			t.Errorf("%s: 1 MiB body answered %d, want 413", path, rec.Code)
		}
		if cb.read > maxBodyBytes+64<<10 {
			t.Errorf("%s: read %d bytes of an oversized body, limit is %d", path, cb.read, maxBodyBytes)
		}
	}
}

func TestBodyUnderTheLimitPassesTheSizeCheck(t *testing.T) {
	setSwitch(NewMediaSwitch())
	tok := generateToken(limitsSecret, rolePublisher, "stream-1", 60)
	rec, _ := send(t, "POST", "/api/publish/offer", tok, offerBody(t, nil, 200<<10))
	// It is not real SDP, so it fails later, in negotiation (500), not on its size.
	if rec.Code != http.StatusInternalServerError {
		t.Fatalf("200 KiB offer answered %d, want 500 from negotiation", rec.Code)
	}
}

// An oversized body must be an error on the routes whose body is optional too: treating it
// as "no body" would turn captions off, for example.
func TestOversizedOptionalBodyIsRefused(t *testing.T) {
	setSwitch(NewMediaSwitch())
	tok := generateToken(limitsSecret, roleServer, "mm-core", 60)
	for _, path := range []string{"/api/sources/s/captions", "/api/sources/s/record", "/api/sources/s/move"} {
		rec, _ := send(t, "POST", path, tok, offerBody(t, nil, 1<<20))
		if rec.Code != http.StatusRequestEntityTooLarge {
			t.Errorf("%s: 1 MiB body answered %d, want 413", path, rec.Code)
		}
	}
}

func TestBadTokenIsRefusedBeforeTheBodyIsRead(t *testing.T) {
	setSwitch(NewMediaSwitch())
	future := time.Now().Add(time.Hour).Unix()
	past := time.Now().Add(-time.Hour).Unix()
	cases := []struct{ name, token, reason string }{
		{"no token", "", rejReasonMissingHeader},
		{"garbage", "garbage", rejReasonMalformed},
		{"wrong secret", generateToken("other", roleViewer, "viewer-1-u", 60), rejReasonInvalidSig},
		{"expired", generateToken(limitsSecret, roleViewer, "viewer-1-u", -60), rejReasonExpired},
		{"relay, wrong secret", mintCascadeTokenForTest("other", "stream-1", "relay-a", future), rejReasonInvalidSig},
		{"relay, expired", mintCascadeTokenForTest(limitsSecret, "stream-1", "relay-a", past), rejReasonExpired},
		{"relay, malformed", "cascade:nothing", rejReasonMalformed},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			before := authRejections(t)
			rec, cb := send(t, "POST", "/api/viewers/offer", tc.token, offerBody(t, nil, 100))
			if rec.Code != http.StatusUnauthorized {
				t.Errorf("answered %d, want 401", rec.Code)
			}
			if cb.read != 0 {
				t.Errorf("read %d body bytes for a refused token, want 0", cb.read)
			}
			if total, reasons := rejectionDelta(before, authRejections(t)); total != 1 || reasons[0] != tc.reason {
				t.Errorf("counted %v rejection(s) as %v, want exactly one as %q", total, reasons, tc.reason)
			}
		})
	}
}

// The parts of a relay token that need the body are still checked, and counted once.
func TestRelayTokenIsMatchedAgainstTheBody(t *testing.T) {
	setSwitch(NewMediaSwitch())
	tok := mintCascadeTokenForTest(limitsSecret, "stream-1", "relay-a", time.Now().Add(time.Hour).Unix())
	post := func(id, relay string) int {
		rec, _ := send(t, "POST", "/api/viewers/offer", tok,
			offerBody(t, map[string]any{"id": id, "relay_node_id": relay}, 10))
		return rec.Code
	}
	for _, tc := range [][2]string{
		{"cascade-stream-2-relay-a", "relay-a"}, // another stream
		{"cascade-stream-1-relay-b", "relay-b"}, // another relay
		{"viewer-1-u", "relay-a"},               // not a relay id
	} {
		before := authRejections(t)
		if code := post(tc[0], tc[1]); code != http.StatusUnauthorized {
			t.Errorf("%v answered %d, want 401", tc, code)
		}
		if total, reasons := rejectionDelta(before, authRejections(t)); total != 1 || reasons[0] != rejReasonSubjectMismatch {
			t.Errorf("%v counted %v as %v, want one %q", tc, total, reasons, rejReasonSubjectMismatch)
		}
	}
	// The matching relay gets past authentication and fails on the fake SDP.
	if code := post("cascade-stream-1-relay-a", "relay-a"); code != http.StatusInternalServerError {
		t.Errorf("a valid relay token answered %d, want 500 from negotiation", code)
	}
}
