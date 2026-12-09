package conformance

import (
	"context"
	"fmt"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "js",
		Prefix:      "TestJS_",
		Kinds:       NATSKinds,
		Description: "JetStream streams and consumers: limits, dedupe, purge, ack and redelivery, push, replay, work queues",
	})
}

func newJS(t *testing.T, nc *nats.Conn) (jetstream.JetStream, context.Context) {
	t.Helper()
	js, err := jetstream.New(nc)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	t.Cleanup(cancel)
	return js, ctx
}

func createStream(t *testing.T, js jetstream.JetStream, ctx context.Context, cfg jetstream.StreamConfig) jetstream.Stream {
	t.Helper()
	if cfg.Storage == 0 {
		cfg.Storage = jetstream.FileStorage
	}
	s, err := js.CreateStream(ctx, cfg)
	if err != nil {
		t.Fatalf("create stream %s: %v", cfg.Name, err)
	}
	return s
}

// fetchAll reads up to n messages from a consumer and returns their payloads.
func fetchAll(t *testing.T, c jetstream.Consumer, n int) []string {
	t.Helper()
	var out []string
	deadline := time.Now().Add(5 * time.Second)
	for len(out) < n && time.Now().Before(deadline) {
		batch, err := c.Fetch(n-len(out), jetstream.FetchMaxWait(time.Second))
		if err != nil {
			t.Fatal(err)
		}
		for m := range batch.Messages() {
			out = append(out, string(m.Data()))
			m.Ack()
		}
	}
	return out
}

func TestJS_AccountInfo(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	if _, err := js.AccountInfo(ctx); err != nil {
		t.Fatalf("$JS.API.INFO: %v", err)
	}
}

func TestJS_StreamCRUD(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("CRUD")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}})
	if _, err := s.Info(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := js.UpdateStream(ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, MaxMsgs: 100}); err != nil {
		t.Fatalf("update: %v", err)
	}
	names := js.StreamNames(ctx)
	found := false
	for n := range names.Name() {
		found = found || n == name
	}
	if !found {
		t.Fatal("stream not listed")
	}
	if err := js.DeleteStream(ctx, name); err != nil {
		t.Fatal(err)
	}
}

func TestJS_PublishAckAndDedupe(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("DEDUPE")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	a1, err := js.Publish(ctx, name, []byte("x"), jetstream.WithMsgID("m-1"))
	if err != nil {
		t.Fatal(err)
	}
	a2, err := js.Publish(ctx, name, []byte("x"), jetstream.WithMsgID("m-1"))
	if err != nil {
		t.Fatal(err)
	}
	if a1.Sequence != 1 || !a2.Duplicate {
		t.Fatalf("dedupe broken: first=%+v second=%+v", a1, a2)
	}
}

// Replay is the key requirement: a consumer can start from any point in the
// stored history.
func TestJS_ReplayPolicies(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("REPLAY")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}})
	for i := 1; i <= 10; i++ {
		if i == 6 {
			time.Sleep(50 * time.Millisecond)
		}
		if _, err := js.Publish(ctx, fmt.Sprintf("%s.dev%d", name, i%2), []byte(fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
	msg6, err := s.GetMsg(ctx, 6)
	if err != nil {
		t.Fatalf("direct/msg get: %v", err)
	}
	start := msg6.Time

	cases := []struct {
		name string
		cfg  jetstream.OrderedConsumerConfig
		want []string
	}{
		{"all", jetstream.OrderedConsumerConfig{DeliverPolicy: jetstream.DeliverAllPolicy}, []string{"1", "2", "3", "4", "5", "6", "7", "8", "9", "10"}},
		{"by_start_seq", jetstream.OrderedConsumerConfig{DeliverPolicy: jetstream.DeliverByStartSequencePolicy, OptStartSeq: 8}, []string{"8", "9", "10"}},
		{"by_start_time", jetstream.OrderedConsumerConfig{DeliverPolicy: jetstream.DeliverByStartTimePolicy, OptStartTime: &start}, []string{"6", "7", "8", "9", "10"}},
		{"last", jetstream.OrderedConsumerConfig{DeliverPolicy: jetstream.DeliverLastPolicy}, []string{"10"}},
		{"last_per_subject", jetstream.OrderedConsumerConfig{DeliverPolicy: jetstream.DeliverLastPerSubjectPolicy}, []string{"9", "10"}},
		{"filtered", jetstream.OrderedConsumerConfig{FilterSubjects: []string{name + ".dev1"}}, []string{"1", "3", "5", "7", "9"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c, err := s.OrderedConsumer(ctx, tc.cfg)
			if err != nil {
				t.Fatal(err)
			}
			got := fetchAll(t, c, len(tc.want))
			if fmt.Sprint(got) != fmt.Sprint(tc.want) {
				t.Fatalf("got %v want %v", got, tc.want)
			}
		})
	}
}

func TestJS_DurableAckRedelivery(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("ACK")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	js.Publish(ctx, name, []byte("job"))
	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{
		Durable: "worker", AckPolicy: jetstream.AckExplicitPolicy, AckWait: time.Second,
	})
	if err != nil {
		t.Fatal(err)
	}
	b, _ := c.Fetch(1, jetstream.FetchMaxWait(2*time.Second))
	for range b.Messages() {
		// deliberately not acked
	}
	time.Sleep(1500 * time.Millisecond)
	b, _ = c.Fetch(1, jetstream.FetchMaxWait(3*time.Second))
	n := 0
	for m := range b.Messages() {
		md, _ := m.Metadata()
		if md.NumDelivered != 2 {
			t.Fatalf("NumDelivered = %d, want 2", md.NumDelivered)
		}
		m.Ack()
		n++
	}
	if n != 1 {
		t.Fatal("message was not redelivered after AckWait")
	}
}

func TestJS_PushConsumer(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("PUSH")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	for i := 0; i < 5; i++ {
		js.Publish(ctx, name, []byte("x"))
	}
	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "push", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatal(err)
	}
	got := make(chan struct{}, 10)
	cc, err := c.Consume(func(m jetstream.Msg) { m.Ack(); got <- struct{}{} })
	if err != nil {
		t.Fatal(err)
	}
	defer cc.Stop()
	for i := 0; i < 5; i++ {
		select {
		case <-got:
		case <-time.After(3 * time.Second):
			t.Fatalf("received %d of 5", i)
		}
	}
}

func TestJS_LimitsDiscardOld(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("LIMITS")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, MaxMsgs: 3})
	for i := 0; i < 5; i++ {
		js.Publish(ctx, name, []byte("x"))
	}
	info, err := s.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if info.State.Msgs != 3 || info.State.FirstSeq != 3 {
		t.Fatalf("state %+v, want 3 msgs starting at seq 3", info.State)
	}
}

func TestJS_MaxAge(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("AGE")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, MaxAge: time.Second})
	js.Publish(ctx, name, []byte("x"))
	time.Sleep(2500 * time.Millisecond)
	info, _ := s.Info(ctx)
	if info.State.Msgs != 0 {
		t.Fatalf("expired message still stored: %+v", info.State)
	}
}

func TestJS_WorkQueue(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("WQ")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, Retention: jetstream.WorkQueuePolicy})
	js.Publish(ctx, name, []byte("x"))
	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "wq", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatal(err)
	}
	fetchAll(t, c, 1)
	time.Sleep(200 * time.Millisecond)
	info, _ := s.Info(ctx)
	if info.State.Msgs != 0 {
		t.Fatalf("acked work-queue message not removed: %+v", info.State)
	}
}

func TestJS_Purge(t *testing.T) {
	requireTier(t, "js")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("PURGE")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}})
	js.Publish(ctx, name+".a", nil)
	js.Publish(ctx, name+".b", nil)
	if err := s.Purge(ctx, jetstream.WithPurgeSubject(name+".a")); err != nil {
		t.Fatal(err)
	}
	info, _ := s.Info(ctx)
	if info.State.Msgs != 1 {
		t.Fatalf("subject purge: %+v", info.State)
	}
}
