// SPDX-License-Identifier: Apache-2.0
//
// A programme can leave ONE node while the broadcast goes on: mm-core stops relay
// delivery for a stream and removes its source from each relay, and the stream continues
// from the origin. The people watching it on the relay must not hear "ended", which an
// app shows as the end of the broadcast. They are told {"type":"move"} and hung up on, so
// an app that understands it rejoins at once and viewer placement puts it on the origin.

package main

import (
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
)

// removeRoute serves DELETE /api/sources/{id} the way main() registers it.
func removeRoute(secret string) *http.ServeMux {
	mux := http.NewServeMux()
	mux.Handle("DELETE /api/sources/{id}", wrapAuth(secret, []string{roleServer}, handleRemoveSource))
	return mux
}

// expectHungUpWithNothingMore waits for the hangup and then checks the app heard no
// second message on its way out.
func expectHungUpWithNothingMore(t *testing.T, app *viewerApp) {
	t.Helper()
	select {
	case <-app.ctlClose:
	case <-time.After(3 * time.Second):
		t.Fatal("switch did not hang up on the viewer")
	}
	select {
	case raw := <-app.messages:
		t.Fatalf("before the hangup the app also heard %q", raw)
	default:
	}
}

func viewersEndedTotal() float64 {
	return testutil.ToFloat64(viewerProgrammeEndedTotal.WithLabelValues("yes")) +
		testutil.ToFloat64(viewerProgrammeEndedTotal.WithLabelValues("no"))
}

// The relay's copy of a live stream is removed: its viewer is told to move, never that
// the broadcast ended, then hung up on, forgotten and metered like any departing viewer.
func TestRemovingAProgrammeThatLeavesTheNodeTellsItsViewersToMove(t *testing.T) {
	useShortEndedGrace(t)
	ms := NewMediaSwitch()
	ms.AddSource("stream-a", &fakeSource{typ: "cascade"})
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")
	movedBefore := testutil.ToFloat64(viewerProgrammeMovedTotal.WithLabelValues("yes"))
	endedBefore := viewersEndedTotal()
	app.v.egressBytes.Add(1234) // what it had been sent before the stream left
	egressBefore := closedEgressFor("stream-a")

	ms.RemoveSourceMovingViewers("stream-a", "feed_removed")

	expectMoved(t, app, "stream-a", "feed_removed")
	expectHungUpWithNothingMore(t, app)
	if ms.GetSource("stream-a") != nil {
		t.Fatal("the source is still registered")
	}
	waitUntil(t, 3*time.Second, "viewer removed from the switch", func() bool {
		return !viewerRegistered(ms, "viewer-a--alice")
	})
	waitUntil(t, 3*time.Second, "moved viewer's egress folded into the meter", func() bool {
		return closedEgressFor("stream-a")-egressBefore == 1234
	})
	if d := testutil.ToFloat64(viewerProgrammeMovedTotal.WithLabelValues("yes")) - movedBefore; d != 1 {
		t.Fatalf("mm_switch_viewer_programme_moved_total{result=yes} grew by %v, want 1", d)
	}
	if d := viewersEndedTotal() - endedBefore; d != 0 {
		t.Fatalf("mm_switch_viewer_programme_ended_total grew by %v for a viewer that was moved, want 0", d)
	}
}

// mm-core asks for it on the removal itself: DELETE …?viewers=move&reason=….
func TestRemoveSourceRouteTellsViewersToMoveWhenAsked(t *testing.T) {
	useShortEndedGrace(t)
	ms := NewMediaSwitch()
	setSwitch(ms)
	ms.AddSource("stream-a", &fakeSource{typ: "cascade"})
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	req := httptest.NewRequest("DELETE", "/api/sources/stream-a?viewers=move&reason=feed_removed", nil)
	req.Header.Set("Authorization", "Bearer "+generateToken("s3cret", roleServer, "mm-core", 60))
	rec := httptest.NewRecorder()
	removeRoute("s3cret").ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("removal status = %d, body %q", rec.Code, rec.Body.String())
	}

	expectMoved(t, app, "stream-a", "feed_removed")
	expectHungUpWithNothingMore(t, app)
}

// A plain removal still means what it always meant: the broadcast is over.
func TestRemoveSourceRouteSaysEndedByDefault(t *testing.T) {
	useShortEndedGrace(t)
	ms := NewMediaSwitch()
	setSwitch(ms)
	ms.AddSource("stream-a", &fakeSource{typ: "cascade"})
	app := connectViewerApp(t, ms, "viewer-a--alice", true)
	watch(t, ms, app, "stream-a")

	req := httptest.NewRequest("DELETE", "/api/sources/stream-a", nil)
	req.Header.Set("Authorization", "Bearer "+generateToken("s3cret", roleServer, "mm-core", 60))
	rec := httptest.NewRecorder()
	removeRoute("s3cret").ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("removal status = %d, body %q", rec.Code, rec.Body.String())
	}

	expectEnded(t, app, "stream-a")
}
