package main

import (
	"encoding/json"
	"log"
	"time"

	"github.com/pion/webrtc/v4"
)

// Viewer move (relay drain / node failure, TWITCH-68).
//
// When the node a viewer is watching from is draining or has failed its
// health probes, mm-core tells this switch to move the programme's
// viewers: each viewer gets {"type":"move","source":"…","reason":"…"} over
// mm-control and is then hung up after the usual grace, so a client that
// understands "move" rejoins at once — and the viewer proxy's placement
// lands it on a healthy node — while older builds simply see the hangup
// and rejoin through their existing poll, exactly as with "ended". The
// programme itself is untouched: the source stays up for the viewers who
// remain (on the origin, a move is per-node, not per-broadcast).

// MoveProgramme moves every viewer of the programme registered under id
// off this switch. Returns how many viewers were moved. Unlike a hold, a
// move is not sticky and has no compare-and-act: it is a one-shot signal.
func (ms *MediaSwitch) MoveProgramme(id string, reason string) (int, error) {
	if reason == "" {
		reason = "drain"
	}
	ms.mu.RLock()
	src, ok := ms.sources[id]
	if !ok {
		ms.mu.RUnlock()
		return 0, errNoSource
	}
	if _, isWebRTC := src.(*WebRTCSource); !isWebRTC || !isProgrammeSourceID(id) {
		ms.mu.RUnlock()
		return 0, errNotProgramme
	}
	var viewers []*Viewer
	for _, v := range ms.viewers {
		if v.ProgrammeSourceID() == id {
			viewers = append(viewers, v)
		}
	}
	ms.mu.RUnlock()

	log.Printf("[switch] programme %s moving %d viewer(s) off this node (%s)", id, len(viewers), reason)
	msg := moveMessage(id, reason)
	for _, v := range viewers {
		v.moveProgramme(msg)
	}
	return len(viewers), nil
}

func moveMessage(id, reason string) string {
	msg, _ := json.Marshal(map[string]string{"type": "move", "source": id, "reason": reason})
	return string(msg)
}

// moveProgramme signals "move" on the viewer's control channel (when it
// has one), waits the shared grace so SCTP can deliver, then hangs up.
// Mirrors EndProgramme's contract. MoveProgramme calls it for a viewer still
// on the switch; RemoveSourceMovingViewers for one it has already removed.
func (v *Viewer) moveProgramme(msg string) {
	v.mu.RLock()
	dc := v.control
	v.mu.RUnlock()

	signalled := "no"
	if dc != nil && dc.ReadyState() == webrtc.DataChannelStateOpen {
		if err := dc.SendText(msg); err != nil {
			log.Printf("[viewer:%s] could not send move: %v", v.id, err)
		} else {
			signalled = "yes"
			time.Sleep(viewerEndedGrace)
		}
	}
	viewerProgrammeMovedTotal.WithLabelValues(signalled).Inc()
	v.Close()
}
