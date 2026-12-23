// SPDX-License-Identifier: Apache-2.0

package main

import (
	"encoding/json"
	"errors"
	"log"
)

// holdReason says why a programme is held. "Hold" rather than "pause" so it cannot be
// mistaken for a recording pause: a hold stops the whole programme (viewers, recorder,
// caption recording), and the recorder's own pause is one of its effects.
type holdReason string

const (
	// The host asked for the pause (server-side pause route).
	holdByHost holdReason = "host"
	// The publisher's PeerConnection reached Failed or Closed.
	holdPublisherGone holdReason = "publisher_gone"
)

var (
	errNoSource     = errors.New("no such source")
	errNotProgramme = errors.New("source is not a programme")
)

// watchPublisher makes the loss of src's publisher hold the programme instead of leaving
// its viewers on a frozen picture. The callback names src itself, so a source that has
// since been replaced under the same id cannot hold its successor (see HoldProgramme).
func (ms *MediaSwitch) watchPublisher(id string, src *WebRTCSource) {
	src.mu.Lock()
	src.onPublisherGone = func() { _, _ = ms.HoldProgramme(id, src, holdPublisherGone) }
	src.mu.Unlock()
}

// HoldProgramme holds the programme registered under id: it stops forwarding, pauses an
// active recording and the caption recording window, and tells every viewer whose
// programme it is (including viewers on an ad break) {"type":"paused"}. The viewers stay
// connected.
//
// Compare-and-act: when want is not nil and id now names another object, it does nothing
// and returns ("", nil), so a replaced source's late callback stays inert.
//
// The first reason wins and the side effects happen once; a repeat call returns the
// reason already in force.
func (ms *MediaSwitch) HoldProgramme(id string, want Source, reason holdReason) (holdReason, error) {
	// replaceMu spans the compare AND the side effects below: otherwise a replace could
	// run between them, and the hold would pause the recorder it just moved (stuck
	// paused under a live programme) and send "paused" after "resumed". Never called
	// under ms.mu or replaceMu: the callers are the pause route and pion's state handler,
	// which pion runs on its own goroutine (so Stop() inside a replace cannot re-enter).
	ms.replaceMu.Lock()
	defer ms.replaceMu.Unlock()

	// Under ms.mu so the lookup, the compare and the hold are atomic with respect to a
	// source being replaced or removed (both take ms.mu for writing).
	ms.mu.RLock()
	src, ok := ms.sources[id]
	if !ok {
		ms.mu.RUnlock()
		return "", errNoSource
	}
	if want != nil && src != want {
		ms.mu.RUnlock()
		return "", nil
	}
	wsrc, isWebRTC := src.(*WebRTCSource)
	// A WHIP source is never held (plan rule Q9): a WHIP re-publish is refused (409), so
	// nothing would ever lift the hold.
	if !isWebRTC || !isProgrammeSourceID(id) || wsrc.whip {
		ms.mu.RUnlock()
		return "", errNotProgramme
	}
	if !wsrc.hold(reason) {
		ms.mu.RUnlock()
		return wsrc.heldFor(), nil
	}
	rec := ms.recorders[id]
	var viewers []*Viewer
	for _, v := range ms.viewers {
		if v.ProgrammeSourceID() == id {
			viewers = append(viewers, v)
		}
	}
	ms.mu.RUnlock()
	if holdCompared != nil {
		holdCompared()
	}

	// Outside ms.mu: these take recorder, caption-tap and viewer locks of their own.
	programmeHoldsTotal.WithLabelValues(string(reason)).Inc()
	log.Printf("[switch] programme %s held (%s); telling %d viewer(s)", id, reason, len(viewers))
	if rec != nil {
		rec.pauseForHold()
	}
	ms.PauseCaptionRecording(id)
	msg := pausedMessage(id, reason)
	for _, v := range viewers {
		v.sendControlText("paused", msg)
	}
	return reason, nil
}

// holdCompared, when set, runs inside HoldProgramme between the compare and the side
// effects. Tests only: it lets one interleave a replace there. Always nil in production.
var holdCompared func()

// pausedMessage is the mm-control announcement of a hold.
func pausedMessage(id string, reason holdReason) string {
	msg, _ := json.Marshal(map[string]string{"type": "paused", "source": id, "reason": string(reason)})
	return string(msg)
}

// tellHoldIfHeld sends {"type":"paused"} when the viewer's programme is held. It reaches
// the viewers HoldProgramme could not: those whose control channel opens during a hold,
// and those put (back) onto a held programme, e.g. at the end of an ad break. Repeats
// are harmless; the app treats "paused" as a state, not an event.
//
// Under replaceMu, like HoldProgramme and ReplaceProgramme: otherwise a whole replace
// could run between the lookup and the send, and a stale "paused" would follow its
// "resumed". Takes replaceMu, then ms.mu and v.mu briefly; the caller must hold none of
// them. The callers are SwitchViewer (after it releases ms.mu; only the HTTP handlers
// call it, never under replaceMu) and the control channel's OnOpen, which pion runs on
// its own goroutine.
func (v *Viewer) tellHoldIfHeld() {
	if v.sw == nil {
		return
	}
	v.sw.replaceMu.Lock()
	defer v.sw.replaceMu.Unlock()
	id := v.ProgrammeSourceID()
	if id == "" {
		return
	}
	v.sw.mu.RLock()
	src := v.sw.sources[id]
	v.sw.mu.RUnlock()
	if tellHoldLookedUp != nil {
		tellHoldLookedUp()
	}
	wsrc, ok := src.(*WebRTCSource)
	if !ok {
		return
	}
	if reason := wsrc.heldFor(); reason != "" {
		v.sendControlText("paused", pausedMessage(id, reason))
	}
}

// tellHoldLookedUp, when set, runs inside tellHoldIfHeld between the source lookup and the
// hold check. Tests only: it lets one interleave a replace there. Always nil in production.
var tellHoldLookedUp func()

// registerRecorderOn registers rec, a new recording built on wsrc, under id. A re-publish
// may have replaced wsrc while the recorder was being built: that replace found no
// recorder to move, so this moves it to the source now under id. Under replaceMu, so a
// replace either finished before (and the move happens here) or starts after (and moves
// the registered recorder itself), never both.
//
// It returns false, and registers nothing, when wsrc was removed meanwhile. Look-up and
// registration are one step under ms.mu, as in removeSource, which closes the recorder it
// finds: a recorder is never left behind without a source.
func (ms *MediaSwitch) registerRecorderOn(id string, rec *WebMRecorder, wsrc *WebRTCSource) bool {
	ms.replaceMu.Lock()
	defer ms.replaceMu.Unlock()
	ms.mu.Lock()
	cur, ok := ms.sources[id].(*WebRTCSource)
	if ok {
		ms.recorders[id] = rec
	}
	ms.mu.Unlock()
	if !ok {
		return false
	}
	// Outside ms.mu: moveTo takes the recorder and source locks.
	if cur != wsrc {
		rec.moveTo(cur)
	}
	return true
}

// ReplaceProgramme registers src as the programme under id, replacing whatever source
// was there: the host re-published (reconnected after a drop, or resumed a pause). The old
// source is stopped, and what was subscribed to it moves to src:
//
//   - viewers whose CURRENT source is id (a viewer on an ad break stays on its ad and
//     comes back to src when the break ends);
//   - the recorder, rebased onto src's RTP timeline and resumed if a hold paused it (a
//     recording the host paused stays paused);
//   - the caption tap.
//
// An old WHIP source's session is ended without telling mm-core the broadcast ended.
//
// When there was an old source, every viewer whose programme it is, ad breaks included,
// is told {"type":"resumed"}. Returns the old source (nil on a first publish).
//
// The entry is swapped under ms.mu before the old source is stopped: its Closed callback
// (watchPublisher) then finds another object under id and does nothing.
func (ms *MediaSwitch) ReplaceProgramme(id string, src *WebRTCSource) (old Source) {
	ms.replaceMu.Lock()
	defer ms.replaceMu.Unlock()

	ms.mu.Lock()
	old = ms.sources[id]
	ms.sources[id] = src
	rec := ms.recorders[id]
	var move, tell []*Viewer
	for _, v := range ms.viewers {
		if v.CurrentSourceID() == id {
			move = append(move, v)
		}
		if v.ProgrammeSourceID() == id {
			tell = append(tell, v)
		}
	}
	ms.mu.Unlock()
	log.Printf("[switch] programme %s replaced (re-publish); moving %d viewer(s)", id, len(move))

	// Outside ms.mu: each of these takes viewer, recorder, caption-tap and source locks.
	for _, v := range move {
		// The ad-return path: the subscription's keyframe burst starts the picture.
		v.switchToIfOn(id, src)
	}
	ms.attachWaitingViewers(id)
	if rec != nil {
		rec.moveTo(src)
		rec.resumeAfterHold()
	}
	ms.attachCaptionIfOptedIn(id)
	if old == nil {
		return nil
	}
	// The app took over a WHIP (OBS) broadcast: the broadcast goes on, so stopping the
	// WHIP source must not tell mm-core it ended. Detached before Stop, so no gone
	// callback can run with the end notification still attached.
	if w, ok := old.(*WebRTCSource); ok && w.whip {
		whipReg.detachSource(w)
	}
	old.Stop()
	msg := resumedMessage(id)
	for _, v := range tell {
		v.sendControlText("resumed", msg)
	}
	return old
}

// resumedMessage is the mm-control announcement that a programme is live again.
func resumedMessage(id string) string {
	msg, _ := json.Marshal(map[string]string{"type": "resumed", "source": id})
	return string(msg)
}
