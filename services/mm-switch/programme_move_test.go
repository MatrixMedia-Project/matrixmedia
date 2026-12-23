// SPDX-License-Identifier: Apache-2.0
//
// A programme move (relay drain / node failure, TWITCH-68): every viewer is
// told {"type":"move"} over mm-control and hung up on, so a client that
// understands the message rejoins at once on a healthy node. The programme
// itself stays up — a move is per-node, not per-broadcast.

package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
)

// expectMoved waits for one control message and checks it is the move
// announcement for sourceID.
func expectMoved(t *testing.T, app *viewerApp, sourceID, reason string) {
	t.Helper()
	select {
	case raw := <-app.messages:
		var msg map[string]string
		if err := json.Unmarshal([]byte(raw), &msg); err != nil {
			t.Fatalf("control message %q is not JSON: %v", raw, err)
		}
		if msg["type"] != "move" || msg["source"] != sourceID || msg["reason"] != reason {
			t.Fatalf("control message = %q, want type=move source=%s reason=%s", raw, sourceID, reason)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("app never heard that it should move")
	}
}

func TestMoveProgrammeTellsViewersAndHangsUp(t *testing.T) {
	ms := NewMediaSwitch()
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)

	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")
	other := connectViewerApp(t, ms, "viewer-b--bob", true)
	watch(t, ms, other, "stream-a")

	moved, err := ms.MoveProgramme("stream-a", "drain")
	if err != nil {
		t.Fatalf("MoveProgramme: %v", err)
	}
	if moved != 2 {
		t.Fatalf("moved = %d, want 2", moved)
	}
	expectMoved(t, app, "stream-a", "drain")
	expectMoved(t, other, "stream-a", "drain")

	// Both viewers are gone from the switch (they rejoin elsewhere); the
	// programme itself is untouched.
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if !viewerRegistered(ms, "viewer-a--alice") && !viewerRegistered(ms, "viewer-b--bob") {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if viewerRegistered(ms, "viewer-a--alice") || viewerRegistered(ms, "viewer-b--bob") {
		t.Fatal("moved viewers are still registered on this switch")
	}
	_ = sourceInfo(t, ms, "stream-a")
}

func TestMoveProgrammeUnknownAndNotProgramme(t *testing.T) {
	ms := NewMediaSwitch()
	if _, err := ms.MoveProgramme("stream-missing", "drain"); err != errNoSource {
		t.Fatalf("unknown source err = %v, want errNoSource", err)
	}
}

// moveRoute serves POST /api/sources/{id}/move the way main() registers it.
func moveRoute(secret string) *http.ServeMux {
	mux := http.NewServeMux()
	mux.Handle("POST /api/sources/{id}/move", wrapAuth(secret, []string{roleServer}, handleMoveSource))
	return mux
}

func TestMoveRouteMovesAndRequiresServerRole(t *testing.T) {
	ms := NewMediaSwitch()
	setSwitch(ms)
	src := newTestWebRTCSource("stream-a")
	src.trackArrived("video", nil, nil)
	ms.AddSource("stream-a", src)
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	mux := moveRoute("s3cret")

	// No token: refused, nobody moved.
	rec := httptest.NewRecorder()
	mux.ServeHTTP(rec, httptest.NewRequest("POST", "/api/sources/stream-a/move", nil))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("unauthenticated move status = %d, want 401", rec.Code)
	}
	if !viewerRegistered(ms, "viewer-a--alice") {
		t.Fatal("an unauthenticated move dropped the viewer")
	}

	// Server token: moved, viewer told.
	req := httptest.NewRequest("POST", "/api/sources/stream-a/move", nil)
	req.Header.Set("Authorization", "Bearer "+generateToken("s3cret", roleServer, "mm-core", 60))
	rec = httptest.NewRecorder()
	mux.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("move status = %d, body %q", rec.Code, rec.Body.String())
	}
	var body map[string]any
	if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
		t.Fatalf("move reply is not JSON: %v", err)
	}
	if body["moved"] != float64(1) {
		t.Fatalf("move reply = %v, want moved=1", body)
	}
	expectMoved(t, app, "stream-a", "drain")

	// Unknown source: 404.
	req = httptest.NewRequest("POST", "/api/sources/stream-nope/move", nil)
	req.Header.Set("Authorization", "Bearer "+generateToken("s3cret", roleServer, "mm-core", 60))
	rec = httptest.NewRecorder()
	mux.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("unknown source move status = %d, want 404", rec.Code)
	}
}

// A relay taken out of use moves all of its viewers, and the time this takes does not grow
// with their number: the caller has a time limit.
func TestMoveProgrammeMovesARelaysViewersTogether(t *testing.T) {
	const n = 200
	ms := NewMediaSwitch()
	src := newTestCascadeSource("stream-r")
	ms.AddSource("stream-r", src)

	// One real control channel, shared by all viewers, so that each of them waits for its
	// message to go out.
	app := connectViewerApp(t, NewMediaSwitch(), "carrier", true)
	app.v.mu.RLock()
	control := app.v.control
	app.v.mu.RUnlock()
	got := make(chan int, 1)
	go func() {
		count := 0
		for count < n {
			select {
			case raw := <-app.messages:
				if raw == moveMessage("stream-r", "drain") {
					count++
				}
			case <-time.After(3 * time.Second):
				got <- count
				return
			}
		}
		got <- count
	}()
	for i := 0; i < n; i++ {
		id := fmt.Sprintf("viewer-r--%d", i)
		v, err := NewViewer(id, mustPC(t, rigSettings(5*time.Second)), ms)
		if err != nil {
			t.Fatal(err)
		}
		v.control = control
		v.currentSource, v.billingSource = "stream-r", "stream-r"
		ms.AddViewer(id, v)
	}

	started := time.Now()
	moved, err := ms.MoveProgramme("stream-r", "drain")
	if err != nil || moved != n {
		t.Fatalf("MoveProgramme = %d, %v; want %d", moved, err, n)
	}
	if took := time.Since(started); took > 2*time.Second {
		t.Fatalf("moving %d viewers took %s", n, took)
	}
	if count := <-got; count != n {
		t.Fatalf("%d of %d viewers were told to move", count, n)
	}
	waitUntil(t, 5*time.Second, "moved viewers leave the switch", func() bool {
		return len(ms.ListViewers()) == 0
	})
	if ms.GetSource("stream-r") != Source(src) {
		t.Fatal("the move removed the source")
	}
}

// Only a programme that viewers can find elsewhere is moved.
func TestMoveProgrammeRefusesAnAd(t *testing.T) {
	ms := NewMediaSwitch()
	ms.AddSource("ad--someone-1", newTestCascadeSource("ad--someone-1"))
	ms.AddSource("stream-file", &fakeSource{typ: "file"})
	for _, id := range []string{"ad--someone-1", "stream-file"} {
		if _, err := ms.MoveProgramme(id, "drain"); err != errNotProgramme {
			t.Errorf("%s: err = %v, want errNotProgramme", id, err)
		}
	}
}
