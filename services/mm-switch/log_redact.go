package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"log"
	"os"
	"regexp"
)

// A share-link viewer has no account. mm-core names it "guest:<share grant id>:<join id>"
// and builds the ids it gives the switch from that name: the viewer id
// "viewer-<stream>-guest-<grant>-<join>" and, for an ad break, the ad source id
// "ad-guest-<grant>-<join>-<milliseconds>". The share grant id is the link's access
// key, and the switch prints viewer and source ids in most of its log lines, so
// without this file every share link in use is readable in the log.
//
// The ids themselves cannot change: mm-core finds a link's seats by the grant id in
// the name, and the apps use the viewer id as mm-core hands it out. So the grant id is
// replaced where a line is written, not where the id is made.

var (
	guestMarker = []byte("guest-")

	// A guest name inside a switch id: the marker and everything up to the first
	// character such an id cannot hold.
	guestName = regexp.MustCompile(`guest-[A-Za-z0-9_-]+`)

	// What follows the grant id in a guest name: "-<join id>", and in an ad source id
	// "-<join id>-<milliseconds>". The join id is a UUID.
	afterGrant = regexp.MustCompile(`^(.+?)(-[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}(?:-[0-9]+)?)$`)
)

// Every line the switch logs goes through the redactor, from the first one: the lines
// that print an id are spread over the whole package, and one that is added later
// must not need to remember this.
func init() {
	log.SetOutput(shareGrantRedactor{dst: os.Stderr})
}

// shareGrantRedactor passes what it is given on to dst with the share grant ids taken
// out.
//
// It looks at one Write at a time, so it must only be given whole lines. The log
// package does that. Do not hand it to anything that writes in arbitrary pieces (a
// child process's stderr, io.Copy): an id cut in two by a write boundary would pass.
type shareGrantRedactor struct{ dst io.Writer }

// Write reports the length it was given, not the shorter length it wrote: a caller
// that copies into this writer treats any other count as a failed write.
func (r shareGrantRedactor) Write(p []byte) (int, error) {
	if _, err := r.dst.Write(redactShareGrants(p)); err != nil {
		return 0, err
	}
	return len(p), nil
}

// redactShareGrants returns line with every share grant id replaced by "~" and the
// first 8 hex digits of its SHA-256. The tag is the same for every viewer of one link
// and cannot be turned back into the id. The join id stays, so one viewer's lines can
// still be followed and matched to its ad sources. A name with no join id in it is
// hidden whole.
//
// A member whose Matrix id happens to contain "guest-" gets the same treatment. That
// costs a readable name in the log and nothing else.
func redactShareGrants(line []byte) []byte {
	if !bytes.Contains(line, guestMarker) {
		return line
	}
	return guestName.ReplaceAllFunc(line, func(name []byte) []byte {
		grant, rest := name[len(guestMarker):], []byte(nil)
		if m := afterGrant.FindSubmatch(grant); m != nil {
			grant, rest = m[1], m[2]
		}
		sum := sha256.Sum256(grant)
		out := append([]byte(nil), guestMarker...)
		out = append(out, '~')
		out = append(out, hex.EncodeToString(sum[:4])...)
		return append(out, rest...)
	})
}
