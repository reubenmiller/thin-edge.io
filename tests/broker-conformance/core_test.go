package conformance

import (
	"sync/atomic"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:        "core",
		Prefix:      "TestCore_",
		Kinds:       NATSKinds,
		Description: "Core NATS: pub/sub, wildcards, queue groups, request/reply, headers, no responders, large payloads",
	})
}

func TestCore_PubSub(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	sub, err := nc.SubscribeSync("core.pubsub")
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Publish("core.pubsub", []byte("hello")); err != nil {
		t.Fatal(err)
	}
	m, err := sub.NextMsg(2 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if string(m.Data) != "hello" {
		t.Fatalf("got %q", m.Data)
	}
}

func TestCore_Wildcards(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	star, _ := nc.SubscribeSync("wc.*.temp")
	full, _ := nc.SubscribeSync("wc.>")
	nc.Flush()
	for _, s := range []string{"wc.dev1.temp", "wc.dev2.temp", "wc.dev1.hum", "wc.a.b.c"} {
		nc.Publish(s, []byte(s))
	}
	nc.Flush()
	time.Sleep(200 * time.Millisecond)
	if n, _, _ := star.Pending(); n != 2 {
		t.Fatalf("'*' subscription: want 2 msgs, got %d", n)
	}
	if n, _, _ := full.Pending(); n != 4 {
		t.Fatalf("'>' subscription: want 4 msgs, got %d", n)
	}
}

func TestCore_QueueGroups(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	var a, b atomic.Int32
	nc.QueueSubscribe("core.q", "workers", func(*nats.Msg) { a.Add(1) })
	nc.QueueSubscribe("core.q", "workers", func(*nats.Msg) { b.Add(1) })
	nc.Flush()
	for i := 0; i < 200; i++ {
		nc.Publish("core.q", nil)
	}
	nc.Flush()
	time.Sleep(300 * time.Millisecond)
	if a.Load()+b.Load() != 200 {
		t.Fatalf("queue group delivered %d msgs, want 200", a.Load()+b.Load())
	}
	if a.Load() == 0 || b.Load() == 0 {
		t.Fatalf("queue group did not spread load: %d / %d", a.Load(), b.Load())
	}
}

func TestCore_RequestReply(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	nc.Subscribe("core.svc", func(m *nats.Msg) { m.Respond(append([]byte("re:"), m.Data...)) })
	resp, err := nc.Request("core.svc", []byte("ping"), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if string(resp.Data) != "re:ping" {
		t.Fatalf("got %q", resp.Data)
	}
}

func TestCore_NoResponders(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	_, err := nc.Request("core.nobody.home", nil, time.Second)
	if err != nats.ErrNoResponders {
		t.Fatalf("want ErrNoResponders, got %v", err)
	}
}

func TestCore_Headers(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	if !nc.HeadersSupported() {
		t.Fatal("server does not advertise header support")
	}
	sub, _ := nc.SubscribeSync("core.hdr")
	msg := nats.NewMsg("core.hdr")
	msg.Header.Set("X-Device", "dev-1")
	msg.Data = []byte("x")
	nc.PublishMsg(msg)
	m, err := sub.NextMsg(2 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if m.Header.Get("X-Device") != "dev-1" {
		t.Fatalf("header lost: %v", m.Header)
	}
}

func TestCore_LargePayload(t *testing.T) {
	requireTier(t, "core")
	nc := connectNATS(t)
	if nc.MaxPayload() < 64*1024 {
		t.Fatalf("max_payload %d is below 64 KiB", nc.MaxPayload())
	}
	sub, _ := nc.SubscribeSync("core.big")
	payload := make([]byte, 64*1024)
	for i := range payload {
		payload[i] = byte(i)
	}
	nc.Publish("core.big", payload)
	m, err := sub.NextMsg(2 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if len(m.Data) != len(payload) || m.Data[1000] != payload[1000] {
		t.Fatal("payload corrupted")
	}
}
