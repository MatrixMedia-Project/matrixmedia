package main

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/pion/webrtc/v4"
)

// A viewer id is made from a Matrix name, which may contain a `/` or a `+`. mm-core encodes the
// id in the address, and the route must find the viewer all the same: this is how somebody who
// may not watch any more is disconnected.
func TestRemoveViewerFindsAnEncodedId(t *testing.T) {
	ms := NewMediaSwitch()
	setSwitch(ms)
	t.Cleanup(func() { setSwitch(NewMediaSwitch()) })
	const id = "viewer-s1--a/b=c+d-hs"
	pc, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	viewer, err := NewViewer(id, pc, ms)
	if err != nil {
		t.Fatal(err)
	}
	ms.AddViewer(id, viewer)

	req := httptest.NewRequest(http.MethodDelete, "/api/viewers/viewer-s1--a%2Fb=c+d-hs", nil)
	req.Header.Set("Authorization", "Bearer "+generateToken("secret", roleServer, "mm-core", 60))
	res := httptest.NewRecorder()
	newRouter("secret", nodeFlavorOrigin).ServeHTTP(res, req)

	if res.Code != http.StatusOK {
		t.Fatalf("status %d: %s", res.Code, res.Body)
	}
	if left := ms.ListViewers(); len(left) != 0 {
		t.Fatalf("still there: %v", left)
	}
}
