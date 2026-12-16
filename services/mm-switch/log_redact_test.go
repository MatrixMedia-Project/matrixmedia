package main

import (
	"bytes"
	"os"
	"os/exec"
	"strings"
	"testing"
)

// Made-up ids. mm-core names a share-link viewer "guest:<share grant id>:<join id>",
// so its switch viewer id is "viewer-<stream>-guest-<share grant id>-<join id>". The
// share grant id is the link's access key: whoever reads it can watch.
const (
	testStreamID = "11111111-2222-4333-8444-555555555555"
	testGrantID  = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
	testJoinID   = "99999999-8888-4777-8666-555555555555"
	// First 8 hex digits of sha256(testGrantID), worked out with shasum and not with the
	// code under test.
	testGrantTag = "feaccd25"

	testGuestViewerID = "viewer-" + testStreamID + "-guest-" + testGrantID + "-" + testJoinID

	logChildEnv = "MM_SWITCH_TEST_LOG_CHILD"
)

func TestLogLinesKeepEverythingButTheShareGrant(t *testing.T) {
	const (
		otherGrantID  = "0f0f0f0f-1111-4222-8333-444444444444"
		otherGrantTag = "7763de04" // sha256(otherGrantID), first 8 hex digits, by shasum
		otherJoinID   = "12121212-3434-4565-8787-909090909090"
	)
	cases := []struct {
		name string
		line string
		want string
	}{
		{
			name: "a guest viewer keeps its stream and join ids",
			line: "[viewer:" + testGuestViewerID + "] live keyframe (seq=15904, ts=2780080648), starting video\n",
			want: "[viewer:viewer-" + testStreamID + "-guest-~" + testGrantTag + "-" + testJoinID + "] live keyframe (seq=15904, ts=2780080648), starting video\n",
		},
		{
			name: "a guest's ad source keeps its join id and its timestamp",
			line: "[switch] source added: ad-guest-" + testGrantID + "-" + testJoinID + "-1764545357123 (file)\n",
			want: "[switch] source added: ad-guest-~" + testGrantTag + "-" + testJoinID + "-1764545357123 (file)\n",
		},
		{
			name: "a seat with no join id",
			line: "[switch] viewer removed: viewer-" + testStreamID + "-guest-" + testGrantID + "\n",
			want: "[switch] viewer removed: viewer-" + testStreamID + "-guest-~" + testGrantTag + "\n",
		},
		{
			name: "two links in one line get their own tags",
			line: "moving viewer-s-guest-" + testGrantID + "-" + testJoinID + ", viewer-s-guest-" + otherGrantID + "-" + otherJoinID + "\n",
			want: "moving viewer-s-guest-~" + testGrantTag + "-" + testJoinID + ", viewer-s-guest-~" + otherGrantTag + "-" + otherJoinID + "\n",
		},
		{
			name: "a tail that is not a grant and a join is hidden whole",
			line: "viewer-s-guest-abc_DEF-123 connected\n",
			want: "viewer-s-guest-~5cd61b34 connected\n", // sha256("abc_DEF-123")
		},
		{
			name: "text glued to the join id is hidden with it, not dropped",
			line: "viewer-s-guest-" + testGrantID + "-" + testJoinID + "_audio ready\n",
			want: "viewer-s-guest-~2d29a528 ready\n", // sha256(testGrantID + "-" + testJoinID + "_audio")
		},
		{
			name: "an upper-case join id is kept like any other",
			line: "viewer-s-guest-" + testGrantID + "-99999999-8888-4777-8666-AAAAAAAAAAAA\n",
			want: "viewer-s-guest-~" + testGrantTag + "-99999999-8888-4777-8666-AAAAAAAAAAAA\n",
		},
		{
			name: "a member's viewer id is left alone",
			line: "[switch] viewer added: viewer-" + testStreamID + "--alice-example.org\n",
			want: "[switch] viewer added: viewer-" + testStreamID + "--alice-example.org\n",
		},
		{
			name: "a line about a source is left alone",
			line: "[switch] source removed: stream-" + testStreamID + "\n",
			want: "[switch] source removed: stream-" + testStreamID + "\n",
		},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := string(redactShareGrants([]byte(c.line))); got != c.want {
				t.Fatalf("got  %q\nwant %q", got, c.want)
			}
		})
	}
}

// The line that goes out is shorter than the line that came in. A writer that reports
// the shorter length breaks the io.Writer contract: callers such as io.Copy take any
// count but the one they passed as a failed write.
func TestTheLogWriterReportsTheCallersLength(t *testing.T) {
	var out bytes.Buffer
	line := []byte("[switch] viewer added: " + testGuestViewerID + "\n")

	n, err := shareGrantRedactor{dst: &out}.Write(line)

	if err != nil || n != len(line) {
		t.Fatalf("Write returned (%d, %v), want (%d, nil)", n, err, len(line))
	}
	want := "[switch] viewer added: viewer-" + testStreamID + "-guest-~" + testGrantTag + "-" + testJoinID + "\n"
	if out.String() != want {
		t.Fatalf("the writer passed on %q, want %q", out.String(), want)
	}
}

// What the process really writes to stderr, read from a child process so nothing in
// the test stands between the switch's log calls and the output. It fails if the
// process logger is ever pointed straight at stderr again.
func TestAShareLinksKeyNeverReachesTheProcessLog(t *testing.T) {
	if os.Getenv(logChildEnv) == "1" {
		NewMediaSwitch().AddViewer(testGuestViewerID, &Viewer{id: testGuestViewerID})
		return
	}

	child := exec.Command(os.Args[0], "-test.run=^TestAShareLinksKeyNeverReachesTheProcessLog$")
	child.Env = append(os.Environ(), logChildEnv+"=1")
	var stderr bytes.Buffer
	child.Stderr = &stderr
	if err := child.Run(); err != nil {
		t.Fatalf("the child process failed: %v\n%s", err, stderr.String())
	}

	out := stderr.String()
	if strings.Contains(out, testGrantID) {
		t.Fatalf("the process log carries the share grant id:\n%s", out)
	}
	want := "[switch] viewer added: viewer-" + testStreamID + "-guest-~" + testGrantTag + "-" + testJoinID + "\n"
	if !strings.Contains(out, want) {
		t.Fatalf("the process log does not have the viewer line in its redacted form\nwant a line ending: %q\ngot:\n%s", want, out)
	}
}
