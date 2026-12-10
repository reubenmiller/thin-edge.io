package conformance

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "js-advanced",
		Prefix:      "TestJSAdv_",
		Kinds:       NATSKinds,
		Description: "JetStream beyond the basics: rollups, deny flags, purge options, interest and work-queue retention, pull limits, pausing, flow control, direct get, mirrors and sources",
	})
}

var errCodeRE = regexp.MustCompile(`err_code=(\d+)`)

// apiErrCode returns the JetStream error code of err, or 0. Some nats.go
// calls only keep the API error in the text of the error they return.
func apiErrCode(err error) int {
	var je jetstream.JetStreamError
	if errors.As(err, &je) && je.APIError() != nil {
		return int(je.APIError().ErrorCode)
	}
	if err != nil {
		if m := errCodeRE.FindStringSubmatch(err.Error()); m != nil {
			code, _ := strconv.Atoi(m[1])
			return code
		}
	}
	return 0
}

func expectErrCode(t *testing.T, what string, err error, code int) {
	t.Helper()
	if err == nil {
		t.Fatalf("%s: succeeded, want error %d", what, code)
	}
	if got := apiErrCode(err); got != code {
		t.Fatalf("%s: error %v (code %d), want code %d", what, err, got, code)
	}
}

// bg is a context for one call in a test.
func bg(t *testing.T) context.Context {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(cancel)
	return ctx
}

func streamState(t *testing.T, s jetstream.Stream) jetstream.StreamState {
	t.Helper()
	info, err := s.Info(bg(t))
	if err != nil {
		t.Fatal(err)
	}
	return info.State
}

func publishN(t *testing.T, js jetstream.JetStream, subject string, n int) {
	t.Helper()
	for i := 1; i <= n; i++ {
		if _, err := js.Publish(bg(t), subject, []byte(fmt.Sprint(i))); err != nil {
			t.Fatalf("publish %s: %v", subject, err)
		}
	}
}

func TestJSAdv_RollupHeaders(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("ROLL")

	createStream(t, js, ctx, jetstream.StreamConfig{Name: name + "P", Subjects: []string{name + "P.>"}})
	m := nats.NewMsg(name + "P.a")
	m.Header.Set(jetstream.MsgRollup, jetstream.MsgRollupSubject)
	_, err := js.PublishMsg(ctx, m)
	expectErrCode(t, "rollup without allow_rollup_hdrs", err, 10111)

	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, AllowRollup: true})
	publishN(t, js, name+".a", 2)
	publishN(t, js, name+".b", 1)
	m = nats.NewMsg(name + ".a")
	m.Header.Set(jetstream.MsgRollup, jetstream.MsgRollupSubject)
	m.Data = []byte("rolled")
	if _, err := js.PublishMsg(ctx, m); err != nil {
		t.Fatal(err)
	}
	st := streamState(t, s)
	if st.Msgs != 2 || st.FirstSeq != 3 {
		t.Fatalf("after sub rollup: %d messages from %d, want 2 from 3", st.Msgs, st.FirstSeq)
	}
	last, err := s.GetLastMsgForSubject(ctx, name+".a")
	if err != nil || string(last.Data) != "rolled" {
		t.Fatalf("last message on the rolled up subject: %v %v", last, err)
	}

	m = nats.NewMsg(name + ".c")
	m.Header.Set(jetstream.MsgRollup, jetstream.MsgRollupAll)
	if _, err := js.PublishMsg(ctx, m); err != nil {
		t.Fatal(err)
	}
	st = streamState(t, s)
	if st.Msgs != 1 || st.FirstSeq != 5 {
		t.Fatalf("after all rollup: %d messages from %d, want 1 from 5", st.Msgs, st.FirstSeq)
	}

	m = nats.NewMsg(name + ".c")
	m.Header.Set(jetstream.MsgRollup, "bogus")
	_, err = js.PublishMsg(ctx, m)
	expectErrCode(t, "invalid rollup value", err, 10111)
}

// KV Purge publishes a rollup marker, so the history of the key really goes.
func TestJSAdv_KVPurgeRemovesHistory(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	kv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: uniq("purge"), History: 10})
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 3; i++ {
		if _, err := kv.Put(ctx, "k", []byte(fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
	kv.Put(ctx, "other", []byte("x"))
	if err := kv.Purge(ctx, "k"); err != nil {
		t.Fatal(err)
	}
	h, err := kv.History(ctx, "k")
	if err != nil {
		t.Fatal(err)
	}
	if len(h) != 1 || h[0].Operation() != jetstream.KeyValuePurge {
		t.Fatalf("history after purge: %d entries, want only the purge marker", len(h))
	}
	if _, err := kv.Get(ctx, "k"); !errors.Is(err, jetstream.ErrKeyNotFound) {
		t.Fatalf("get after purge: %v", err)
	}
	if err := kv.PurgeDeletes(ctx, jetstream.DeleteMarkersOlderThan(-1)); err != nil {
		t.Fatal(err)
	}
	st, err := kv.Status(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if st.Values() != 1 {
		t.Fatalf("values after purging delete markers: %d, want 1", st.Values())
	}
	keys, err := kv.Keys(ctx)
	if err != nil || len(keys) != 1 || keys[0] != "other" {
		t.Fatalf("keys: %v %v", keys, err)
	}
}

func TestJSAdv_DenyDeleteAndPurge(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("DENY")
	_, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: name + "X", Subjects: []string{name + "X"}, AllowRollup: true, DenyPurge: true, Storage: jetstream.FileStorage})
	if err == nil {
		t.Fatal("rollups without purge permission were accepted")
	}
	cfg := jetstream.StreamConfig{Name: name, Subjects: []string{name}, DenyDelete: true, DenyPurge: true}
	s := createStream(t, js, ctx, cfg)
	publishN(t, js, name, 2)
	expectErrCode(t, "delete", s.DeleteMsg(ctx, 1), 10057)
	expectErrCode(t, "purge", s.Purge(ctx), 10110)
	cfg.DenyDelete = false
	cfg.Storage = jetstream.FileStorage
	if _, err := js.UpdateStream(ctx, cfg); err == nil {
		t.Fatal("deny_delete was cancelled by an update")
	}
	if st := streamState(t, s); st.Msgs != 2 {
		t.Fatalf("%d messages, want 2", st.Msgs)
	}
}

func TestJSAdv_SealedStream(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("SEAL")
	cfg := jetstream.StreamConfig{Name: name, Subjects: []string{name}, Storage: jetstream.FileStorage}
	s := createStream(t, js, ctx, cfg)
	publishN(t, js, name, 1)
	cfg.Sealed = true
	if _, err := js.UpdateStream(ctx, cfg); err != nil {
		t.Fatalf("seal: %v", err)
	}
	_, err := js.Publish(ctx, name, []byte("x"))
	expectErrCode(t, "publish to a sealed stream", err, 10109)
	expectErrCode(t, "purge a sealed stream", s.Purge(ctx), 10109)
	cfg.Sealed = false
	if _, err := js.UpdateStream(ctx, cfg); err == nil {
		t.Fatal("a sealed stream was unsealed")
	}
}

func TestJSAdv_DiscardNewPerSubject(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("DNPS")
	_, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: name + "X", Subjects: []string{name + "X"}, Discard: jetstream.DiscardNew, DiscardNewPerSubject: true, Storage: jetstream.FileStorage})
	if err == nil {
		t.Fatal("discard new per subject without max_msgs_per_subject was accepted")
	}
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, Discard: jetstream.DiscardNew, DiscardNewPerSubject: true, MaxMsgsPerSubject: 2})
	publishN(t, js, name+".a", 2)
	_, err = js.Publish(ctx, name+".a", []byte("3"))
	expectErrCode(t, "third message on a full subject", err, 10077)
	if _, err := js.Publish(ctx, name+".b", []byte("1")); err != nil {
		t.Fatalf("other subject: %v", err)
	}

	// Plain discard new with max_msgs.
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name + "M", Subjects: []string{name + "M"}, Discard: jetstream.DiscardNew, MaxMsgs: 2})
	publishN(t, js, name+"M", 2)
	_, err = js.Publish(ctx, name+"M", []byte("3"))
	expectErrCode(t, "message beyond max_msgs", err, 10077)
}

func TestJSAdv_MaxMsgsPerSubjectLoweredByUpdate(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("MMPS")
	cfg := jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, Storage: jetstream.FileStorage}
	s := createStream(t, js, ctx, cfg)
	publishN(t, js, name+".a", 5)
	publishN(t, js, name+".b", 5)
	cfg.MaxMsgsPerSubject = 2
	if _, err := js.UpdateStream(ctx, cfg); err != nil {
		t.Fatal(err)
	}
	if st := streamState(t, s); st.Msgs != 4 {
		t.Fatalf("%d messages after lowering the per-subject limit, want 4", st.Msgs)
	}
	publishN(t, js, name+".a", 1)
	if st := streamState(t, s); st.Msgs != 4 {
		t.Fatalf("%d messages after one more, want 4", st.Msgs)
	}
	last, err := s.GetLastMsgForSubject(ctx, name+".b")
	if err != nil || string(last.Data) != "5" {
		t.Fatalf("newest message of a trimmed subject: %v %v", last, err)
	}
}

func TestJSAdv_PurgeKeepAndSequence(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("PKS")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}})
	for i := 1; i <= 10; i++ {
		subj := name + ".odd"
		if i%2 == 0 {
			subj = name + ".even"
		}
		if _, err := js.Publish(ctx, subj, []byte(fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.Purge(ctx, jetstream.WithPurgeSubject(name+".even"), jetstream.WithPurgeKeep(2)); err != nil {
		t.Fatal(err)
	}
	if st := streamState(t, s); st.Msgs != 7 {
		t.Fatalf("after keep 2 of even: %d messages, want 7", st.Msgs)
	}
	if err := s.Purge(ctx, jetstream.WithPurgeSubject(name+".odd"), jetstream.WithPurgeSequence(5)); err != nil {
		t.Fatal(err)
	}
	if st := streamState(t, s); st.Msgs != 5 {
		t.Fatalf("after odd below 5: %d messages, want 5", st.Msgs)
	}
	if err := s.Purge(ctx, jetstream.WithPurgeKeep(1)); err != nil {
		t.Fatal(err)
	}
	st := streamState(t, s)
	if st.Msgs != 1 || st.FirstSeq != 10 {
		t.Fatalf("after keep 1: %d messages from %d, want 1 from 10", st.Msgs, st.FirstSeq)
	}
	publishN(t, js, name+".odd", 3)
	if err := s.Purge(ctx, jetstream.WithPurgeSequence(12)); err != nil {
		t.Fatal(err)
	}
	st = streamState(t, s)
	if st.Msgs != 2 || st.FirstSeq != 12 {
		t.Fatalf("after purge below 12: %d messages from %d, want 2 from 12", st.Msgs, st.FirstSeq)
	}
}

func TestJSAdv_ExpectedLastMsgID(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("ELM")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	if _, err := js.Publish(ctx, name, []byte("1"), jetstream.WithMsgID("a")); err != nil {
		t.Fatal(err)
	}
	if _, err := js.Publish(ctx, name, []byte("2"), jetstream.WithMsgID("b"), jetstream.WithExpectLastMsgID("a")); err != nil {
		t.Fatalf("matching last msg id: %v", err)
	}
	_, err := js.Publish(ctx, name, []byte("3"), jetstream.WithExpectLastMsgID("a"))
	expectErrCode(t, "stale last msg id", err, 10070)
}

func TestJSAdv_InterestRetention(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("INT")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, Retention: jetstream.InterestPolicy})
	ack, err := js.Publish(ctx, name+".a", []byte("nobody"))
	if err != nil {
		t.Fatal(err)
	}
	if st := streamState(t, s); st.Msgs != 0 || st.LastSeq != ack.Sequence {
		t.Fatalf("without consumers: %d messages, last %d; want 0, %d", st.Msgs, st.LastSeq, ack.Sequence)
	}
	ca, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "a", AckPolicy: jetstream.AckExplicitPolicy, FilterSubject: name + ".a"})
	if err != nil {
		t.Fatal(err)
	}
	call, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "all", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatal(err)
	}
	publishN(t, js, name+".a", 1)
	publishN(t, js, name+".b", 1)
	if got := fetchAll(t, call, 2); len(got) != 2 {
		t.Fatalf("consumer all got %v", got)
	}
	waitMsgs(t, s, 1, "after the unfiltered consumer acked both")
	if got := fetchAll(t, ca, 1); len(got) != 1 {
		t.Fatalf("consumer a got %v", got)
	}
	waitMsgs(t, s, 0, "after both consumers acked")

	publishN(t, js, name+".a", 1)
	if err := s.DeleteConsumer(ctx, "all"); err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, s, 1, "after deleting a consumer that has not acked")
	if err := s.DeleteConsumer(ctx, "a"); err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, s, 0, "after deleting the last interested consumer")
}

// waitMsgs waits for removals that nats-server may apply asynchronously.
func waitMsgs(t *testing.T, s jetstream.Stream, want uint64, when string) {
	t.Helper()
	var st jetstream.StreamState
	for deadline := time.Now().Add(3 * time.Second); time.Now().Before(deadline); time.Sleep(20 * time.Millisecond) {
		if st = streamState(t, s); st.Msgs == want {
			return
		}
	}
	t.Fatalf("%s: %d messages, want %d", when, st.Msgs, want)
}

func TestJSAdv_WorkQueueConsumerRules(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("WQR")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, Retention: jetstream.WorkQueuePolicy})
	cases := []struct {
		cfg  jetstream.ConsumerConfig
		code int
	}{
		{jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckNonePolicy}, 10084},
		{jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckAllPolicy}, 10098},
		{jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy, DeliverPolicy: jetstream.DeliverNewPolicy}, 10101},
	}
	for _, tc := range cases {
		_, err := s.CreateConsumer(ctx, tc.cfg)
		expectErrCode(t, fmt.Sprintf("consumer %+v", tc.cfg), err, tc.code)
	}
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "a", AckPolicy: jetstream.AckExplicitPolicy, FilterSubject: name + ".a"}); err != nil {
		t.Fatal(err)
	}
	_, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "b", AckPolicy: jetstream.AckExplicitPolicy, FilterSubject: name + ".*"})
	expectErrCode(t, "overlapping filter", err, 10100)
	_, err = s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "b", AckPolicy: jetstream.AckExplicitPolicy})
	expectErrCode(t, "second unfiltered consumer", err, 10099)
	cb, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "b", AckPolicy: jetstream.AckExplicitPolicy, FilterSubject: name + ".b"})
	if err != nil {
		t.Fatal(err)
	}
	publishN(t, js, name+".b", 2)
	if got := fetchAll(t, cb, 2); len(got) != 2 {
		t.Fatalf("got %v", got)
	}
	waitMsgs(t, s, 0, "after the work was acknowledged")
	_, err = js.UpdateStream(ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, Storage: jetstream.FileStorage})
	if err == nil {
		t.Fatal("retention was changed from workqueue to limits")
	}
}
