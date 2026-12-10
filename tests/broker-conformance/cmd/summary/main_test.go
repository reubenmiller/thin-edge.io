package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestSummarize(t *testing.T) {
	in := strings.Join([]string{
		`{"Action":"run","Test":"TestCore_PubSub"}`,
		`{"Action":"pass","Test":"TestCore_PubSub"}`,
		`{"Action":"pass","Test":"TestJSRestart_Crash"}`,
		`{"Action":"fail","Test":"TestJS_Purge"}`,
		`{"Action":"pass","Test":"TestJS_Purge/sub"}`,
		`{"Action":"skip","Test":"TestKV_Watch"}`,
		`not json`,
		`{"Action":"fail"}`,
	}, "\n")
	var out bytes.Buffer
	failed, err := summarize(strings.NewReader(in), "x", &out)
	if err != nil || !failed {
		t.Fatalf("failed=%v err=%v", failed, err)
	}
	for _, want := range []string{
		"| Core | 1 | 0 | 0 |",
		"| JS | 0 | 1 | 0 |",
		"| JSRestart | 1 | 0 | 0 |",
		"| KV | 0 | 0 | 1 |",
		"| **total** | **2** | **1** | **1** |",
		"Failed: TestJS_Purge",
	} {
		if !strings.Contains(out.String(), want) {
			t.Errorf("missing %q in\n%s", want, out.String())
		}
	}
}

func TestSummarizeNothing(t *testing.T) {
	var out bytes.Buffer
	failed, err := summarize(strings.NewReader("FAIL build failed\n"), "x", &out)
	if err != nil || !failed {
		t.Fatalf("no results must count as failed: failed=%v err=%v", failed, err)
	}
}

func TestSummarizePass(t *testing.T) {
	var out bytes.Buffer
	failed, _ := summarize(strings.NewReader(`{"Action":"pass","Test":"TestMQTT_Retained"}`), "x", &out)
	if failed {
		t.Fatal("all passed")
	}
}

func TestSummarizeDeviations(t *testing.T) {
	in := strings.Join([]string{
		`{"Action":"output","Test":"TestMQTT5_X","Output":"    x_test.go:1: known deviation of mosquitto, check relaxed: why\n"}`,
		`{"Action":"skip","Test":"TestMQTT5_X"}`,
		`{"Action":"output","Test":"TestMQTT_Y/sub","Output":"    known deviation of nats, check relaxed: why\n"}`,
		`{"Action":"pass","Test":"TestMQTT_Y/sub"}`,
		`{"Action":"pass","Test":"TestMQTT_Y"}`,
		`{"Action":"output","Test":"TestMQTT_Z","Output":"ok\n"}`,
		`{"Action":"pass","Test":"TestMQTT_Z"}`,
	}, "\n")
	var out bytes.Buffer
	if failed, err := summarize(strings.NewReader(in), "x", &out); failed || err != nil {
		t.Fatalf("failed=%v err=%v", failed, err)
	}
	want := "known deviation of the reference broker (see the test log): TestMQTT5_X, TestMQTT_Y\n"
	if !strings.Contains(out.String(), want) {
		t.Errorf("missing %q in\n%s", want, out.String())
	}
}
