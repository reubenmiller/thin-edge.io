package conformance

import (
	"context"
	"testing"
	"time"

	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "js-restart",
		Prefix:      "TestJSRestart_",
		Kinds:       NATSKinds,
		Description: "Streams and consumer positions survive a graceful restart and a crash",
	})
}

// Stream contents and consumer positions must survive a graceful restart and
// a crash (SIGKILL). Messages that were acknowledged by the publisher before a
// crash must not be lost when sync_always is in effect; with the default
// fsync policy we only require that the store is readable and consistent.
func testRestart(t *testing.T, crash bool) {
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("RESTART")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	for i := 0; i < 10; i++ {
		if _, err := js.Publish(ctx, name, []byte("x")); err != nil {
			t.Fatal(err)
		}
	}
	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "d", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatal(err)
	}
	b, err := c.Fetch(4, jetstream.FetchMaxWait(2*time.Second))
	if err != nil {
		t.Fatal(err)
	}
	acked := 0
	for m := range b.Messages() {
		if err := m.DoubleAck(ctx); err != nil {
			t.Fatalf("message %d is not acknowledged: %v", acked+1, err)
		}
		acked++
	}
	if acked != 4 {
		t.Fatalf("got %d messages within 2 s, want 4: %v", acked, b.Error())
	}
	nc.Close()

	if crash {
		time.Sleep(time.Second) // allow the default async flush to run
		broker.Kill()
	} else {
		broker.Stop()
	}
	if err := broker.Start(); err != nil {
		t.Fatal(err)
	}

	nc = connectNATS(t)
	js, _ = newJS(t, nc)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, err = js.Stream(ctx, name)
	if err != nil {
		t.Fatalf("stream lost after restart: %v", err)
	}
	info, _ := s.Info(ctx)
	if info.State.Msgs != 10 {
		t.Fatalf("after restart: %d msgs, want 10", info.State.Msgs)
	}
	c, err = s.Consumer(ctx, "d")
	if err != nil {
		t.Fatalf("consumer lost after restart: %v", err)
	}
	ci, _ := c.Info(ctx)
	if ci.AckFloor.Stream != 4 {
		t.Fatalf("ack floor %d, want 4", ci.AckFloor.Stream)
	}
	b, _ = c.Fetch(1, jetstream.FetchMaxWait(2*time.Second))
	for m := range b.Messages() {
		md, _ := m.Metadata()
		if md.Sequence.Stream != 5 {
			t.Fatalf("resumed at seq %d, want 5", md.Sequence.Stream)
		}
	}
}

func TestJSRestart_Graceful(t *testing.T) {
	requireTier(t, "js-restart")
	testRestart(t, false)
}

func TestJSRestart_Crash(t *testing.T) {
	requireTier(t, "js-restart")
	testRestart(t, true)
}
