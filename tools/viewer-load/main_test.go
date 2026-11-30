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
