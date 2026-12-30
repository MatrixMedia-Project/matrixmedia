package main

import (
	"fmt"
	"log"
	"sync"
)

// MediaSwitch is the core routing matrix.
// It manages sources (inputs) and viewers (outputs).
// Any viewer can be switched to any source independently.
type MediaSwitch struct {
	// replaceMu serialises ReplaceProgramme and HoldProgramme, so two re-publishes racing
	// under one id cannot interleave their moves, and a hold cannot land its side effects
	// on what a replace has just moved. Taken before mu, never under it.
	replaceMu sync.Mutex

	// recordLocks makes record start, pause and finalise one at a time per source: each looks
	// at the recorder and then acts on it. Taken before replaceMu and mu, never under them.
	recordLocks sourceLocks

	mu        sync.RWMutex
	sources   map[string]Source        // sourceID -> Source
	viewers   map[string]*Viewer       // viewerID -> Viewer
	recorders map[string]*WebMRecorder // sourceID -> recording session (one per source)

	// Live captions (P2): consent per source + at most one tap per source.
	captionCfg    captionConfig
	captionFlags  map[string]bool // sourceID -> streamer opt-in
	captionTaps   map[string]*captionTap
	captionEpochs map[string]int // sourceID -> tap lifetime count (VTT time mapping)
	captionEngine *captionEngine // supervised whisper-server sidecar
}

func NewMediaSwitch() *MediaSwitch {
	return &MediaSwitch{
		sources:       make(map[string]Source),
		viewers:       make(map[string]*Viewer),
		recorders:     make(map[string]*WebMRecorder),
		captionCfg:    captionConfigFromEnv(),
		captionFlags:  make(map[string]bool),
		captionTaps:   make(map[string]*captionTap),
		captionEpochs: make(map[string]int),
	}
}

// GetSource returns the Source registered under id (nil if absent).
// Used by the recording handler to attach a tap.
func (ms *MediaSwitch) GetSource(id string) Source {
	ms.mu.RLock()
	defer ms.mu.RUnlock()
	return ms.sources[id]
}

// GetRecorder returns the active recorder for a source (nil if none).
func (ms *MediaSwitch) GetRecorder(sourceID string) *WebMRecorder {
	ms.mu.RLock()
	defer ms.mu.RUnlock()
	return ms.recorders[sourceID]
}

// RegisterRecorder stores a recorder under its source id. Replaces
// any existing recorder for that source (caller's responsibility to
// finalise the old one first).
func (ms *MediaSwitch) RegisterRecorder(sourceID string, rec *WebMRecorder) {
	ms.mu.Lock()
	defer ms.mu.Unlock()
	ms.recorders[sourceID] = rec
}

// UnregisterRecorder drops rec from the registry, and only rec: the source may have a new
// recorder by now. Does not finalise — caller is responsible.
func (ms *MediaSwitch) UnregisterRecorder(sourceID string, rec *WebMRecorder) {
	ms.mu.Lock()
	defer ms.mu.Unlock()
	if ms.recorders[sourceID] == rec {
		delete(ms.recorders, sourceID)
	}
}

// FailRecorderBySubscriber flips the recorder whose fan-out subscriber
// ID ("recorder-{recording_id}") matches subID to the failed state.
// Called from the quarantine path after a recorder handler panicked.
// The recorder stays in the registry so the control plane still sees
// state "failed" on resume/finalise instead of a 404.
func (ms *MediaSwitch) FailRecorderBySubscriber(subID, reason string) {
	var rec *WebMRecorder
	ms.mu.RLock()
	for _, r := range ms.recorders {
		if "recorder-"+r.id == subID {
			rec = r
			break
		}
	}
	ms.mu.RUnlock()
	if rec != nil {
		// Outside ms.mu — markFailed takes the recorder and source locks.
		rec.markFailed(reason, false)
	}
}

// RecorderStats returns recorder counts by state for /health.
func (ms *MediaSwitch) RecorderStats() map[string]int {
	ms.mu.RLock()
	recs := make([]*WebMRecorder, 0, len(ms.recorders))
	for _, r := range ms.recorders {
		recs = append(recs, r)
	}
	ms.mu.RUnlock()
	stats := make(map[string]int, 4)
	for _, r := range recs {
		stats[string(r.State())]++
	}
	return stats
}

// AddSource registers an input source.
func (ms *MediaSwitch) AddSource(id string, src Source) {
	ms.mu.Lock()
	ms.sources[id] = src
	log.Printf("[switch] source added: %s (%s)", id, src.Type())
	ms.mu.Unlock()
	ms.attachWaitingViewers(id)
	// Consent may have arrived before publish (launch-time opt-in): the
	// tap could not attach without a source, so try now.
	ms.attachCaptionIfOptedIn(id)
}

// AddSourceIfAbsent registers src under id only if the id is free, reporting
// whether it did. One lock acquisition — the atomic test-and-set a handler
// with a fail-fast duplicate contract (409) needs: a GetSource-then-AddSource
// sequence races, and two concurrent same-id requests could both pass the nil
// check and silently overwrite each other.
func (ms *MediaSwitch) AddSourceIfAbsent(id string, src Source) bool {
	ms.mu.Lock()
	if _, exists := ms.sources[id]; exists {
		ms.mu.Unlock()
		return false
	}
	ms.sources[id] = src
	log.Printf("[switch] source added: %s (%s)", id, src.Type())
	ms.mu.Unlock()
	ms.attachWaitingViewers(id)
	ms.attachCaptionIfOptedIn(id)
	return true
}

// attachWaitingViewers puts the viewers that wait for id (see SwitchViewerOrWait) on the
// source now registered under it. The lookup and the switch share one read lock, so a
// source removed meanwhile cannot get a viewer that then never hears of the removal.
func (ms *MediaSwitch) attachWaitingViewers(id string) {
	if !isProgrammeSourceID(id) {
		return // nobody waits for an ad
	}
	ms.mu.RLock()
	defer ms.mu.RUnlock()
	src, ok := ms.sources[id]
	if !ok {
		return
	}
	for _, v := range ms.viewers {
		if v.switchToIfWaiting(id, src) {
			log.Printf("[switch] waiting viewer %s -> source %s", v.id, id)
		}
	}
}

// RemoveSource removes an input source and disconnects viewers using it.
func (ms *MediaSwitch) RemoveSource(id string) {
	ms.removeSource(id, nil, endViewer)
}

// RemoveSourceMovingViewers removes a programme source that is only leaving THIS node:
// the broadcast goes on elsewhere. mm-core does this on a relay when relay delivery is
// stopped for a stream, which continues from the origin.
//
// It is RemoveSource with one difference. The programme's viewers are told
// {"type":"move"} (see programme_move.go) where RemoveSource tells them "ended", so an
// app that understands it rejoins at once, and mm-core places it on a node that still
// has the stream, instead of showing the end of a broadcast that is still live. An app
// that does not sees the same hangup as after "ended".
//
// One call, not a move followed by a removal: the viewers are taken off the switch under
// the same lock that removes the source, so none of them is left to hear "ended", and
// none can join in between.
func (ms *MediaSwitch) RemoveSourceMovingViewers(id, reason string) {
	if reason == "" {
		reason = "drain"
	}
	msg := moveMessage(id, reason)
	ms.removeSource(id, nil, func(v *Viewer, sourceID string) { moveViewer(v, sourceID, msg) })
}

// RemoveSourceIf removes the source registered under `id` ONLY if it is still `want`.
//
// Sources are keyed by a caller-supplied string, and AddSource overwrites without
// checking. So an id can change hands between the moment a caller registers a source and
// the moment it decides to clean up. Removing by id alone would then tear down whoever
// owns the id NOW — including calling DetachSource on their live viewers, which matches
// on the id string, not on the source object.
//
// Any cleanup path that did not itself just create the source it is removing must use
// this, not RemoveSource.
func (ms *MediaSwitch) RemoveSourceIf(id string, want Source) {
	ms.removeSource(id, want, endViewer)
}

// want == nil means "remove whatever is there".
//
// Removing a programme source (`stream-…`) ends the broadcast for everyone watching it,
// including viewers on an ad break that interrupted it: they are dropped from the switch
// and told (Viewer.EndProgramme) instead of being left on a black picture until their app
// next polls. Removing any other source (an ad, a file) only detaches its viewers; mm-core
// moves them on.
//
// The recorder of the source is closed: its source was all it recorded. Nothing that goes on
// comes through here, except when the app takes over at this very moment (see
// finaliseWithoutSource). A re-publish keeps the id and moves the recorder (ReplaceProgramme),
// moving the viewers away leaves the source (MoveProgramme), and a programme that only
// leaves this node is a relay's copy, which is never recorded.
//
// leave finishes each dropped viewer of a programme: endViewer when the broadcast is
// over, moveViewer when the programme only leaves this node.
func (ms *MediaSwitch) removeSource(id string, want Source, leave func(v *Viewer, sourceID string)) {
	ms.mu.Lock()
	src, ok := ms.sources[id]
	if !ok {
		ms.mu.Unlock()
		return
	}
	if want != nil && src != want {
		// The id belongs to someone else now. Not ours to remove.
		ms.mu.Unlock()
		return
	}
	delete(ms.sources, id)
	rec := ms.recorders[id]

	programme := isProgrammeSourceID(id)
	var ended []*Viewer
	for vid, v := range ms.viewers {
		switch {
		case programme && (v.CurrentSourceID() == id || v.ProgrammeSourceID() == id):
			delete(ms.viewers, vid)
			ended = append(ended, v)
		case v.CurrentSourceID() == id:
			v.DetachSource()
		}
	}
	ms.mu.Unlock()

	// All outside ms.mu, which every viewer and every request needs: telling the viewer
	// waits for the message to go out, and closing a viewer or a source can block.
	for _, v := range ended {
		go leave(v, id)
	}
	// A departing publisher takes its captions tap with it; finals already
	// persisted stay on disk for finalise. By id, so before the stop, which can take a
	// while: the id may have a new source by then.
	ms.StopCaptionTap(id)
	if rec != nil {
		// It stays registered, closed: when an encoder hangs up, mm-core hears of it only
		// after this and then asks how the recording ended (handleFinaliseRecording). In
		// the background, so that a disk that hangs cannot keep the publisher connected.
		go ms.finaliseWithoutSource(id, rec)
	}
	src.Stop()
	log.Printf("[switch] source removed: %s", id)
}

// finaliseWithoutSource closes rec, whose source was removed from id, unless a take-over
// (ReplaceProgramme) came right after the removal: then the recording goes on with the new one.
func (ms *MediaSwitch) finaliseWithoutSource(id string, rec *WebMRecorder) {
	if src, live := ms.recordsLive(id, rec); !live {
		rec.finaliseOn(src) // a take-over may still move it
	}
}

// recordsLive returns the source that rec records, and whether that is the one registered
// under id. Under replaceMu, because in the middle of a take-over the new source is there and
// the recorder is still on its way to it.
func (ms *MediaSwitch) recordsLive(id string, rec *WebMRecorder) (src *WebRTCSource, live bool) {
	ms.replaceMu.Lock()
	defer ms.replaceMu.Unlock()
	src = rec.Source()
	return src, ms.GetSource(id) == Source(src)
}

// endViewer finishes what removeSource started for a viewer of an ended programme: tell
// the app, hang up, then fold its egress into the meter exactly as removeViewer does for
// any departing viewer (after Close, so the count includes everything drained).
func endViewer(v *Viewer, sourceID string) {
	v.EndProgramme(sourceID)
	src, bytes := v.EgressSnapshot()
	recordClosedViewerEgress(src, bytes)
	log.Printf("[switch] viewer removed: %s (programme %s ended)", v.id, sourceID)
}

// moveViewer is endViewer for a programme that only leaves this node: the app is told to
// move (msg), not that the broadcast ended.
func moveViewer(v *Viewer, sourceID, msg string) {
	v.moveProgramme(msg)
	src, bytes := v.EgressSnapshot()
	recordClosedViewerEgress(src, bytes)
	log.Printf("[switch] viewer removed: %s (programme %s left this node, told to move)", v.id, sourceID)
}

// AddViewer registers a viewer output.
//
// A duplicate id displaces the previous viewer. The displaced one is closed: it owns a
// PeerConnection, a subscription and (in async mode) a writer goroutine, and once it is
// out of the map nothing else holds a reference that could ever shut it down.
func (ms *MediaSwitch) AddViewer(id string, v *Viewer) {
	ms.mu.Lock()
	displaced, existed := ms.viewers[id]
	ms.viewers[id] = v
	ms.mu.Unlock()

	if existed && displaced != v {
		log.Printf("[switch] viewer %s displaced by a new registration; closing the old one", id)
		displaced.Close() // outside ms.mu — Close can block for viewerDrainTimeout
	}
	log.Printf("[switch] viewer added: %s", id)
}

// RemoveViewer removes a viewer.
func (ms *MediaSwitch) RemoveViewer(id string) {
	ms.removeViewer(id, nil)
}

// RemoveViewerIf removes the viewer registered under `id` ONLY if it is still `want`.
// Same hazard as RemoveSourceIf: ids can change hands, and closing the wrong viewer
// kills a live session.
func (ms *MediaSwitch) RemoveViewerIf(id string, want *Viewer) {
	ms.removeViewer(id, want)
}

func (ms *MediaSwitch) removeViewer(id string, want *Viewer) {
	ms.mu.Lock()
	v, ok := ms.viewers[id]
	if !ok || (want != nil && v != want) {
		ms.mu.Unlock()
		return
	}
	delete(ms.viewers, id)
	ms.mu.Unlock()

	// Close OUTSIDE ms.mu. It waits up to viewerDrainTimeout for the writer goroutine,
	// and a wedged viewer is precisely the case that exists — holding the switch lock
	// across it would freeze the entire control plane (publish, health, list) behind one
	// bad client.
	v.Close()

	// Fold this viewer's egress into the running total BEFORE it is dropped.
	// Without this, every byte delivered to a viewer would vanish from the meter the
	// moment they disconnected — and disconnecting is the normal end of a viewer's
	// life, not an exception, so the meter would only ever show bytes for people who
	// happened to still be watching when mm-core polled (FR-302a/b).
	//
	// After Close, so the counter includes everything the writer goroutine drained.
	src, bytes := v.EgressSnapshot()
	recordClosedViewerEgress(src, bytes)

	log.Printf("[switch] viewer removed: %s", id)
}

// SwitchViewer routes a viewer to a different source.
// This is the core operation: seamless source switching per viewer.
func (ms *MediaSwitch) SwitchViewer(viewerID, sourceID string) error {
	return ms.switchViewer(viewerID, sourceID, false)
}

// SwitchViewerOrWait is SwitchViewer for a viewer that joins: when the programme has no
// source yet, the viewer waits and is attached as soon as there is one. A stream from OBS
// is announced when its key is checked, a moment before its source exists. Nothing but a
// programme is waited for.
func (ms *MediaSwitch) SwitchViewerOrWait(viewerID, sourceID string) error {
	return ms.switchViewer(viewerID, sourceID, true)
}

func (ms *MediaSwitch) switchViewer(viewerID, sourceID string, wait bool) error {
	ms.mu.RLock()
	v, ok := ms.viewers[viewerID]
	if !ok {
		ms.mu.RUnlock()
		return fmt.Errorf("viewer %s not found", viewerID)
	}

	src, ok := ms.sources[sourceID]
	if !ok {
		if wait && isProgrammeSourceID(sourceID) {
			// Still under ms.mu: a source is added under the same lock, so it either was
			// found above or finds this viewer waiting.
			v.waitFor(sourceID)
			ms.mu.RUnlock()
			log.Printf("[switch] viewer %s waits for source %s", viewerID, sourceID)
			return nil
		}
		ms.mu.RUnlock()
		return fmt.Errorf("source %s not found", sourceID)
	}

	v.SwitchTo(sourceID, src)
	ms.mu.RUnlock()
	log.Printf("[switch] viewer %s -> source %s", viewerID, sourceID)

	// Onto a held programme (back from an ad, or a channel that opened before the
	// switch): tell the viewer now. Outside ms.mu: it sends on the data channel.
	if isProgrammeSourceID(sourceID) {
		v.tellHoldIfHeld()
	}
	return nil
}

// ListSources returns all registered source IDs.
func (ms *MediaSwitch) ListSources() []SourceInfo {
	ms.mu.RLock()
	var result []SourceInfo
	var recs []*WebMRecorder // of result[i], or nil
	for id, src := range ms.sources {
		var held holdReason
		var codec string
		var whip bool
		if w, ok := src.(*WebRTCSource); ok {
			held, codec, whip = w.heldFor(), w.VideoCodec(), w.whip
		}
		result = append(result, SourceInfo{
			ID:   id,
			Type: src.Type(),
			// A held programme is not live, whatever its PeerConnection says.
			Active:      src.IsActive() && held == "",
			Paused:      held != "",
			PauseReason: string(held),
			Recorder:    "none",
			VideoCodec:  codec,
			WHIP:        whip,
		})
		recs = append(recs, ms.recorders[id])
	}
	ms.mu.RUnlock()
	// Outside ms.mu: State takes the recorder's lock.
	for i, rec := range recs {
		if rec != nil {
			result[i].Recorder = string(rec.State())
			result[i].RecordingID = rec.ID()
		}
	}
	return result
}

// ListViewers returns all viewer statuses.
// ViewerObjects returns the live viewers themselves, for callers that need more than
// the ViewerInfo summary — currently only the egress meter, which needs each viewer's
// byte counter and billing source.
//
// A copied slice, not the map: the caller iterates outside ms.mu, and handing out the
// map would be a data race with every AddViewer.
func (ms *MediaSwitch) ViewerObjects() []*Viewer {
	ms.mu.RLock()
	defer ms.mu.RUnlock()
	out := make([]*Viewer, 0, len(ms.viewers))
	for _, v := range ms.viewers {
		out = append(out, v)
	}
	return out
}

func (ms *MediaSwitch) ListViewers() []ViewerInfo {
	ms.mu.RLock()
	defer ms.mu.RUnlock()

	var result []ViewerInfo
	for id, v := range ms.viewers {
		result = append(result, ViewerInfo{
			ID:            id,
			CurrentSource: v.CurrentSourceID(),
			Connected:     v.IsConnected(),
		})
	}
	return result
}

type SourceInfo struct {
	ID     string `json:"id"`
	Type   string `json:"type"`
	Active bool   `json:"active"`
	// Paused is true while the programme is held (see HoldProgramme); PauseReason is the
	// holdReason. Read by mm-core's switch reader.
	Paused      bool   `json:"paused"`
	PauseReason string `json:"pause_reason,omitempty"`
	// Recorder is the state of the source's recorder (a RecordingState), "none" without
	// one. Always present, so a reader can tell "none" from a build without the field.
	Recorder string `json:"recorder"`
	// VideoCodec is "VP8" or "H264"; left out while no video has arrived.
	VideoCodec string `json:"video_codec,omitempty"`
	// WHIP: the publisher is an encoder with a stream key (OBS), not an app.
	WHIP bool `json:"whip,omitempty"`
	// RecordingID is the recording of that recorder; left out without one.
	RecordingID string `json:"recording_id,omitempty"`
}

type ViewerInfo struct {
	ID            string `json:"id"`
	CurrentSource string `json:"current_source"`
	Connected     bool   `json:"connected"`
}

// FinaliseAllRecorders flushes and closes every in-progress recording.
//
// Called from the SIGTERM path. Without it, `docker stop` killed the process
// outright: WebMRecorder.Finalise() never ran, buffered frames were lost, and the
// mm_recordings row was left stuck in a non-finalised state (the .webm on disk is
// usually still playable — WebM tolerates streaming writes — but the control-plane
// state was wrong and the recording never became a VOD).
//
// Only the files are closed. The process ends right after this, so the picture and the MP4
// would only be cut off; mm-core asks for them after the restart (handleConvertToMP4).
// All at once: closing one takes about a second, and longer on a slow disk, and the
// process is killed soon after the signal.
//
// Returns the number of recorders finalised.
func (ms *MediaSwitch) FinaliseAllRecorders() int {
	// Snapshot under the lock; closeFile() takes recorder/source locks of its own,
	// so calling it while holding ms.mu would risk a lock-order inversion.
	ms.mu.RLock()
	pending := make([]*WebMRecorder, 0, len(ms.recorders))
	for _, r := range ms.recorders {
		pending = append(pending, r)
	}
	ms.mu.RUnlock()

	var closing sync.WaitGroup
	for _, r := range pending {
		closing.Go(func() { r.closeFile(nil) })
	}
	closing.Wait()
	return len(pending)
}
