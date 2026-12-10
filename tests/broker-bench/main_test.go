package main

import (
	"testing"
	"time"
)

func TestParseCPUTime(t *testing.T) {
	for in, want := range map[string]time.Duration{
		"0:01.50":    1500 * time.Millisecond,
		"1:02.25":    62250 * time.Millisecond,
		"01:00:00":   time.Hour,
		"2-00:00:01": 48*time.Hour + time.Second,
	} {
		got, err := parseCPUTime(in)
		if err != nil || got != want {
			t.Errorf("parseCPUTime(%q) = %v, %v; want %v", in, got, err, want)
		}
	}
}

func TestFormat(t *testing.T) {
	for _, c := range []struct {
		v    float64
		unit string
		want string
	}{
		{2048, "MiB", "2.0"},
		{2_400_000, "msgs/s", "2.40M"},
		{51_300, "msgs/s", "51k"},
		{0.456, "µs", "0.46"},
		{12, "", "12"},
	} {
		if got := format(c.v, c.unit); got != c.want {
			t.Errorf("format(%v, %q) = %q; want %q", c.v, c.unit, got, c.want)
		}
	}
}
