package main

import (
	"testing"
	"time"
)

func TestFormatControl(t *testing.T) {
	at := time.Date(2026, 11, 29, 12, 0, 0, 123_000_000, time.UTC)
	tests := []struct {
		name string
		at   time.Time
		raw  string
		want string
	}{
		{"paused with reason", at, `{"type":"paused","source":"stream-x","reason":"publisher_gone"}`,
			"2026-11-29T12:00:00.123Z viewer=3 control type=paused source=stream-x reason=publisher_gone"},
		{"resumed no reason", at, `{"type":"resumed","source":"stream-x"}`,
			"2026-11-29T12:00:00.123Z viewer=3 control type=resumed source=stream-x"},
		{"ended no source", at, `{"type":"ended"}`,
			"2026-11-29T12:00:00.123Z viewer=3 control type=ended"},
		{"non-JSON", at, `not json`,
			"2026-11-29T12:00:00.123Z viewer=3 control raw=not json"},
		{"non-UTC input converted", at.In(time.FixedZone("x", 3600)), `{"type":"ended"}`,
			"2026-11-29T12:00:00.123Z viewer=3 control type=ended"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := formatControl(3, tc.at, []byte(tc.raw)); got != tc.want {
				t.Fatalf("got %q want %q", got, tc.want)
			}
		})
	}
}

func TestIceServersFrom(t *testing.T) {
	const (
		udp = "turn:media.example.org:3478"
		tcp = "turn:media.example.org:3478?transport=tcp"
	)
	t.Run("nothing configured is STUN only", func(t *testing.T) {
		got, err := iceServersFrom("", "", "")
		if err != nil {
			t.Fatal(err)
		}
		if len(got) != 1 || len(got[0].URLs) != 1 || got[0].URLs[0] != stunURL || got[0].Credential != nil {
			t.Fatalf("got %+v, want STUN only", got)
		}
	})
	t.Run("TURN URLs share one username and credential", func(t *testing.T) {
		got, err := iceServersFrom(" "+udp+" ,"+tcp+",", "user", "secret")
		if err != nil {
			t.Fatal(err)
		}
		if len(got) != 2 {
			t.Fatalf("got %d servers, want STUN + TURN", len(got))
		}
		turn := got[1]
		if len(turn.URLs) != 2 || turn.URLs[0] != udp || turn.URLs[1] != tcp {
			t.Fatalf("TURN URLs = %v", turn.URLs)
		}
		if turn.Username != "user" || turn.Credential != "secret" {
			t.Fatalf("TURN auth = %q / %v", turn.Username, turn.Credential)
		}
	})
	for _, tc := range []struct {
		name, urls, user, cred string
	}{
		{"TURN without a credential", udp, "user", ""},
		{"TURN without a username", udp, "", "secret"},
		{"a credential without TURN", "", "", "secret"},
		{"a username without TURN", "", "user", ""},
		{"a URL that is not TURN", "stun:stun.example.org:3478", "user", "secret"},
	} {
		t.Run(tc.name+" is refused", func(t *testing.T) {
			if got, err := iceServersFrom(tc.urls, tc.user, tc.cred); err == nil {
				t.Fatalf("got %+v, want an error", got)
			}
		})
	}
}

func TestOrEnv(t *testing.T) {
	t.Setenv("MM_LOAD_TEST_VAR", "from-env")
	if got := orEnv("from-flag", "MM_LOAD_TEST_VAR"); got != "from-flag" {
		t.Fatalf("flag should win, got %q", got)
	}
	if got := orEnv("", "MM_LOAD_TEST_VAR"); got != "from-env" {
		t.Fatalf("env should fill an empty flag, got %q", got)
	}
}
