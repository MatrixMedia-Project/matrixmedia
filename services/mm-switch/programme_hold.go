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
	if !isWebRTC || !isProgrammeSourceID(id) {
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

	// Outside ms.mu: these take recorder, caption-tap and viewer locks of their own.
	programmeHoldsTotal.WithLabelValues(string(reason)).Inc()
	log.Printf("[switch] programme %s held (%s); telling %d viewer(s)", id, reason, len(viewers))
	if rec != nil {
		rec.pauseForHold()
	}
	ms.PauseCaptionRecording(id)
	msg, _ := json.Marshal(map[string]string{"type": "paused", "source": id, "reason": string(reason)})
	for _, v := range viewers {
		v.sendControlText("paused", string(msg))
	}
	return reason, nil
}
