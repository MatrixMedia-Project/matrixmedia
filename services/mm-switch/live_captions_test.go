package main

// Unit tests for the live-captions producer: wire contract, window
// tracker, gating, and finals persistence. No ffmpeg, engine, or network:
// the transcriber is scripted and emission has no viewers.

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// scriptTranscriber replays canned window texts in order, then silence.
type scriptTranscriber struct {
	texts []string
	i     int
}

func (s *scriptTranscriber) Transcribe(_ context.Context, _ []byte, t0 float64) (captionChunk, error) {
	if s.i >= len(s.texts) {
		return captionChunk{T0: t0}, nil
	}
	t := s.texts[s.i]
	s.i++
	return captionChunk{T0: t0, Text: t, Language: "en"}, nil
}

func testTap(t *testing.T, script []string) *captionTap {
	t.Helper()
	ms := NewMediaSwitch()
	tap := newCaptionTap(ms, "stream-abcdef01", "rec1",
		&scriptTranscriber{texts: script},
		captionConfig{WindowSecs: 6, ShiftSecs: 3})
	return tap
}

// The wire message must stay parseable by LiveCaptionWireMessage.parse:
// {"type":"caption","segments":[{"id","text","final","language"}]}.
func TestCaptionWireGolden(t *testing.T) {
	msg, err := encodeCaptionBatch([]captionWireSegment{
		{ID: "live-stream", Text: "hello world", Final: false, Language: "en"},
	})
	if err != nil {
		t.Fatal(err)
	}
	var v map[string]any
	if err := json.Unmarshal([]byte(msg), &v); err != nil {
		t.Fatal(err)
	}
	if v["type"] != "caption" {
		t.Fatalf("type = %v", v["type"])
	}
	segs, ok := v["segments"].([]any)
	if !ok || len(segs) != 1 {
		t.Fatalf("segments = %v", v["segments"])
	}
	s0 := segs[0].(map[string]any)
	for k, want := range map[string]any{
		"id": "live-stream", "text": "hello world", "final": false, "language": "en",
	} {
		if s0[k] != want {
			t.Errorf("segments[0][%q] = %v, want %v", k, s0[k], want)
		}
	}
	if _, err := encodeCaptionBatch(nil); err == nil {
		t.Error("empty batch must be refused (client drops it)")
	}
}

// Interim under a stable id; promotion to final after repeat windows.
func TestCaptionTrackerInterimThenFinal(t *testing.T) {
	tap := testTap(t, []string{"hello world", "hello world", "hello world"})
	tap.processWindow(make([]byte, 100), 0) // interim, id live-*
	if tap.pending != "hello world" {
		t.Fatalf("pending = %q", tap.pending)
	}
	if len(tap.finals) != 0 {
		t.Fatalf("finals = %v", tap.finals)
	}
	if !strings.Contains(tap.liveID, "live-") {
		t.Fatalf("liveID = %q, want stable live- prefix", tap.liveID)
	}
	tap.processWindow(make([]byte, 100), 3) // stable=1, still interim
	if len(tap.finals) != 0 {
		t.Fatalf("finals after 2 windows = %v", tap.finals)
	}
	tap.processWindow(make([]byte, 100), 6) // stable=2, promotes
	if len(tap.finals) != 1 {
		t.Fatalf("finals after 3 windows = %v", tap.finals)
	}
	if tap.finals[0].Text != "hello world" {
		t.Errorf("final text = %q", tap.finals[0].Text)
	}
	if tap.pending != "" {
		t.Errorf("pending not cleared after promote: %q", tap.pending)
	}
}

// New text replaces the interim; silence holds; flush files the tail.
func TestCaptionTrackerNewTextAndFlush(t *testing.T) {
	tap := testTap(t, []string{"one two", "three four", ""})
	tap.processWindow(make([]byte, 100), 0)
	tap.processWindow(make([]byte, 100), 3)
	if tap.pending != "three four" {
		t.Fatalf("pending = %q, want replaced interim", tap.pending)
	}
	tap.processWindow(make([]byte, 100), 6) // silence
	if tap.pending != "three four" {
		t.Fatalf("silence must hold the line, pending = %q", tap.pending)
	}
	tap.flushPending()
	if tap.pending != "" || len(tap.finals) != 1 || tap.finals[0].Text != "three four" {
		t.Fatalf("flush must file the tail: pending=%q finals=%v", tap.pending, tap.finals)
	}
}

// Engine client parses verbose_json and stamps absolute times.
func TestEngineTranscriberParsesVerboseJSON(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !strings.Contains(r.Header.Get("Content-Type"), "multipart/form-data") {
			t.Errorf("content-type = %q", r.Header.Get("Content-Type"))
		}
		if err := r.ParseMultipartForm(1 << 20); err != nil {
			t.Errorf("multipart: %v", err)
		}
		if r.FormValue("response_format") != "verbose_json" || r.FormValue("language") != "en" {
			t.Errorf("fields = %q / %q", r.FormValue("response_format"), r.FormValue("language"))
		}
		if r.MultipartForm.File["file"] == nil {
			t.Error("missing file field")
		}
		_, _ = w.Write([]byte(`{"text":" hi there ","language":"en",` +
			`"segments":[{"start":0.5,"end":2.0,"text":" hi there "}]}`))
	}))
	defer srv.Close()
	tr := newEngineTranscriber(newCaptionEngine(captionConfig{}), srv.URL)
	chunk, err := tr.transcribeWindow(t.Context(), make([]byte, 32000), 10)
	if err != nil {
		t.Fatal(err)
	}
	if chunk.Text != "hi there" {
		t.Errorf("text = %q (must be normalised)", chunk.Text)
	}
	if len(chunk.Segments) != 1 || chunk.Segments[0].Start != 10.5 || chunk.Segments[0].End != 12 {
		t.Errorf("segments not stamped absolute: %+v", chunk.Segments)
	}
}

// VTT timestamps + sidecar: exact format, empty finals write nothing.
func TestFormatVTTTime(t *testing.T) {
	for in, want := range map[float64]string{
		0:      "00:00:00.000",
		3.2:    "00:00:03.200",
		61.055: "00:01:01.055",
		3723.4: "01:02:03.400",
		-1:     "00:00:00.000",
	} {
		if got := formatVTTTime(in); got != want {
			t.Errorf("formatVTTTime(%v) = %q, want %q", in, got, want)
		}
	}
}

func TestWriteLiveVTT(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	if key, err := writeLiveVTT("rec0", nil); err != nil || key != "" {
		t.Fatalf("empty finals must write nothing: key=%q err=%v", key, err)
	}
	key, err := writeLiveVTT("rec1", []captionFinal{
		{T0: 0.5, T1: 2, Text: "hello world", Language: "en"},
		{T0: 2, T1: 4.25, Text: "  ", Language: "en"},
		{T0: 4.25, T1: 6, Text: "second line", Language: "en"},
	})
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(key)
	if err != nil {
		t.Fatal(err)
	}
	want := "WEBVTT\n\n00:00:00.500 --> 00:00:02.000\nhello world\n\n" +
		"00:00:04.250 --> 00:00:06.000\nsecond line\n\n"
	if string(raw) != want {
		t.Errorf("VTT:\n%s\nwant:\n%s", raw, want)
	}
}

// WAV writer: 44-byte header, RIFF/WAVE magic, exact data length.
func TestEncodeWAV(t *testing.T) {
	pcm := make([]byte, 3200)
	out := encodeWAV(pcm)
	if len(out) != 44+len(pcm) {
		t.Fatalf("len = %d", len(out))
	}
	if string(out[:4]) != "RIFF" || string(out[8:16]) != "WAVEfmt " || string(out[36:40]) != "data" {
		t.Errorf("bad WAV header: %q %q %q", out[:4], out[8:16], out[36:40])
	}
}

// Finals persist as NDJSON and read back for finalise.
func TestLiveFinalsRoundtrip(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	tap := testTap(t, nil)
	tap.recording = "rec9"
	tap.openFinalsFile()
	tap.appendFinal(captionFinal{T0: 1, T1: 2, Text: "alpha", Language: "en"})
	tap.appendFinal(captionFinal{T0: 2, T1: 3, Text: "beta", Language: "en"})
	tap.stop()

	got := readLiveFinals("rec9")
	if len(got) != 2 || got[0].Text != "alpha" || got[1].T1 != 3 {
		t.Fatalf("roundtrip = %+v", got)
	}
	if _, err := os.Stat(filepath.Join(liveFinalsDir, "rec9.live.json")); err != nil {
		t.Fatalf("sidecar file: %v", err)
	}
}

// Attach binds a live tap to a recording: finals from before the record
// press stay live-only, and recorded times shift to record-start origin.
func TestAttachBindsRecordingWindow(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	ms := NewMediaSwitch()
	ms.captionCfg.Enabled = true
	src := &WebRTCSource{
		subscribers: make(map[string]PacketHandler),
		stopCh:      make(chan struct{}),
	}
	ms.AddSource("s1", src)
	ms.SetCaptionFlag("s1", true)

	// Launch-time opt-in attaches a live-only tap with no recording.
	ms.AttachCaptionRecording("s1", "")
	tap := ms.captionTaps["s1"]
	if tap == nil {
		t.Fatal("opt-in at launch must attach a live tap without recording")
	}
	if tap.recording != "" {
		t.Fatalf("live-only tap recording = %q, want empty", tap.recording)
	}
	tap.transcribe = &scriptTranscriber{texts: []string{
		"hello hello", "hello hello", "hello hello",
		"world world", "world world", "world world",
	}}

	// One final before the record press (3 repeats promote).
	for _, t0 := range []float64{0, 3, 6} {
		tap.processWindow(make([]byte, 32000), t0)
	}
	if len(tap.finals) != 1 {
		t.Fatalf("pre-record finals = %d, want 1", len(tap.finals))
	}

	// Record press binds the running tap; the window opens at the tap clock.
	ms.AttachCaptionRecording("s1", "rec1")
	if tap.recording != "rec1" {
		t.Fatalf("tap recording = %q, want rec1", tap.recording)
	}
	for _, t0 := range []float64{9, 12, 15} {
		tap.processWindow(make([]byte, 32000), t0)
	}
	if len(tap.finals) != 2 {
		t.Fatalf("finals = %d, want 2", len(tap.finals))
	}
	ms.PauseCaptionRecording("s1")

	key, err := renderLiveVTT("rec1", 0)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(key)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(raw), "hello") {
		t.Errorf("pre-record text leaked into VTT:\n%s", raw)
	}
	if !strings.Contains(string(raw), "world") {
		t.Errorf("recorded text missing from VTT:\n%s", raw)
	}
	// Window opens at tap-clock 7s (6s + 1s audio) and the recorded final
	// spans tap-clock 9s-16s: the VTT must shift to record-start origin.
	if !strings.Contains(string(raw), "00:00:02.000 --> 00:00:09.000") {
		t.Errorf("VTT not shifted to record origin:\n%s", raw)
	}
	ms.StopCaptionTap("s1")
}

// Pause closes the window and resume opens a new one; the VTT concatenates
// both spans with paused time removed.
func TestPauseResumeWindowsConcatenate(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	ms := NewMediaSwitch()
	ms.captionCfg.Enabled = true
	src := &WebRTCSource{
		subscribers: make(map[string]PacketHandler),
		stopCh:      make(chan struct{}),
	}
	ms.AddSource("s1", src)
	ms.SetCaptionFlag("s1", true)

	ms.AttachCaptionRecording("s1", "rec2")
	tap := ms.captionTaps["s1"]
	if tap == nil {
		t.Fatal("attach must create a tap")
	}
	tap.transcribe = &scriptTranscriber{texts: []string{
		"hello hello", "hello hello", "hello hello",
		"world world", "world world", "world world",
		"third third", "third third", "third third",
	}}
	for _, t0 := range []float64{0, 3, 6} {
		tap.processWindow(make([]byte, 32000), t0)
	}
	ms.PauseCaptionRecording("s1")
	// Paused speech is not recorded even though the tap keeps running live.
	for _, t0 := range []float64{9, 12, 15} {
		tap.processWindow(make([]byte, 32000), t0)
	}
	ms.AttachCaptionRecording("s1", "rec2")
	for _, t0 := range []float64{18, 21, 24} {
		tap.processWindow(make([]byte, 32000), t0)
	}
	ms.PauseCaptionRecording("s1")

	key, err := renderLiveVTT("rec2", 0)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(key)
	if err != nil {
		t.Fatal(err)
	}
	vtt := string(raw)
	if strings.Count(vtt, "-->") != 2 {
		t.Errorf("want 2 recorded cues, got:\n%s", vtt)
	}
	ms.StopCaptionTap("s1")
}

// Pure render: finals are clipped to windows, shifted per window, and
// concatenated across tap epochs in order.
func TestRenderLiveVTTWindows(t *testing.T) {
	old := liveFinalsDir
	liveFinalsDir = t.TempDir()
	defer func() { liveFinalsDir = old }()

	lines := []string{
		`{"t0":100.0,"t1":104.0,"text":"before","language":"en","epoch":0}`,
		`{"window":{"epoch":0,"start":110.0,"end":120.0}}`,
		`{"t0":111.0,"t1":114.0,"text":"first","language":"en","epoch":0}`,
		`{"t0":118.0,"t1":125.0,"text":"spill","language":"en","epoch":0}`,
		`{"window":{"epoch":1,"start":0.0,"end":5.0}}`,
		`{"t0":1.0,"t1":4.0,"text":"second","language":"en","epoch":1}`,
	}
	f, err := os.Create(filepath.Join(liveFinalsDir, "rec3.live.json"))
	if err != nil {
		t.Fatal(err)
	}
	for _, l := range lines {
		if _, err := f.WriteString(l + "\n"); err != nil {
			t.Fatal(err)
		}
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}

	key, err := renderLiveVTT("rec3", 0)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(key)
	if err != nil {
		t.Fatal(err)
	}
	// Epoch 0: "before" dropped (outside window), "first" shifted by -110,
	// "spill" clipped to the window end. Epoch 1 appends after epoch 0's
	// 10 recorded seconds.
	want := "WEBVTT\n\n" +
		"00:00:01.000 --> 00:00:04.000\nfirst\n\n" +
		"00:00:08.000 --> 00:00:10.000\nspill\n\n" +
		"00:00:11.000 --> 00:00:14.000\nsecond\n\n"
	if string(raw) != want {
		t.Errorf("VTT:\n%s\nwant:\n%s", raw, want)
	}
}

// Gating: disabled feature, missing consent, and non-webrtc sources start
// nothing. (The happy path needs a real PeerConnection; covered by E2E.)
type captionFakeSource struct{}

func (captionFakeSource) Type() string                               { return "file" }
func (captionFakeSource) IsActive() bool                             { return true }
func (captionFakeSource) Subscribe(_ string, _ PacketHandler) func() { return func() {} }
func (captionFakeSource) RequestKeyframe()                           {}
func (captionFakeSource) Stop()                                      {}

func TestCaptionGating(t *testing.T) {
	ms := NewMediaSwitch()
	ms.captionCfg.Enabled = false
	ms.AddSource("s1", captionFakeSource{})
	ms.SetCaptionFlag("s1", true)
	ms.MaybeStartCaptionTap("s1", "rec1")
	if len(ms.captionTaps) != 0 {
		t.Fatal("disabled feature must not tap")
	}

	ms.captionCfg.Enabled = true
	ms.MaybeStartCaptionTap("s1", "rec1") // flag on, but non-webrtc source
	if len(ms.captionTaps) != 0 {
		t.Fatal("non-webrtc source must not tap")
	}

	ms.SetCaptionFlag("s2", false)
	if ms.CaptionFlag("s2") {
		t.Fatal("unset consent must read false")
	}
	ms.StopCaptionTap("missing") // no-op, must not panic
}

// Captions can be turned on for every source id, also a short one with a hyphen.
func TestCaptionsWorkForEverySourceID(t *testing.T) {
	useRecordingsDir(t)
	for id, want := range map[string]string{
		"a-b":               "a-b",
		"s-1":               "s-1",
		"":                  "",
		"short":             "short",
		"stream-abcdef01":   "stream-a",
		"0192f0c1-aaaa":     "0192f0c1",
		"longwithouthyphen": "longwith",
	} {
		if got := shortID(id); got != want {
			t.Errorf("shortID(%q) = %q, want %q", id, got, want)
		}
	}

	setSwitch(NewMediaSwitch())
	mediaSwitch.captionCfg.Enabled = true
	mediaSwitch.AddSource("s-1", newTestWebRTCSource("s-1"))
	if code, body := call(t, roleServer, "POST", "/api/sources/s-1/captions", `{"on":true}`); code != http.StatusOK {
		t.Fatalf("captions on: %d %v", code, body)
	}
	mediaSwitch.StopCaptionTap("s-1")
}
