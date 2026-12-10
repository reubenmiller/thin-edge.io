package conformance

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"strings"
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

// pullRaw sends a pull request for a consumer and collects what comes back
// on its inbox within wait.
func pullRaw(t *testing.T, nc *nats.Conn, stream, consumer, request string, wait time.Duration) []*nats.Msg {
	t.Helper()
	inbox := nats.NewInbox()
	sub, err := nc.SubscribeSync(inbox)
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Unsubscribe()
	if err := nc.PublishRequest(fmt.Sprintf("$JS.API.CONSUMER.MSG.NEXT.%s.%s", stream, consumer), inbox, []byte(request)); err != nil {
		t.Fatal(err)
	}
	var out []*nats.Msg
	for {
		m, err := sub.NextMsg(wait)
		if err != nil {
			return out
		}
		out = append(out, m)
		if m.Header.Get("Status") != "" && m.Header.Get("Status") != "100" {
			return out
		}
	}
}

// status is the status line of a reply, "" for a message.
func status(m *nats.Msg) string {
	if m.Header.Get("Status") == "" {
		return ""
	}
	return m.Header.Get("Status") + " " + m.Header.Get("Description")
}

func lastStatus(t *testing.T, msgs []*nats.Msg) string {
	t.Helper()
	if len(msgs) == 0 {
		t.Fatal("no reply to the pull request")
	}
	return status(msgs[len(msgs)-1])
}

func TestJSAdv_PullRequestLimits(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PRL")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	publishN(t, js, name, 3)
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{
		Durable: "c", AckPolicy: jetstream.AckExplicitPolicy,
		MaxRequestBatch: 2, MaxRequestExpires: 5 * time.Second, MaxRequestMaxBytes: 1000, MaxWaiting: 1,
	}); err != nil {
		t.Fatal(err)
	}
	cases := []struct{ request, want string }{
		{`{"batch":3}`, "409 Exceeded MaxRequestBatch of 2"},
		{`{"batch":1,"expires":9000000000}`, "409 Exceeded MaxRequestExpires of 5s"},
		{`{"batch":1,"max_bytes":5000}`, "409 Exceeded MaxRequestMaxBytes of 1000"},
	}
	for _, tc := range cases {
		if got := lastStatus(t, pullRaw(t, nc, name, "c", tc.request, time.Second)); got != tc.want {
			t.Errorf("pull %s: %q, want %q", tc.request, got, tc.want)
		}
	}

	// A request that times out with part of its batch says what is left.
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "t", AckPolicy: jetstream.AckExplicitPolicy, DeliverPolicy: jetstream.DeliverLastPolicy}); err != nil {
		t.Fatal(err)
	}
	got := pullRaw(t, nc, name, "t", `{"batch":2,"expires":500000000}`, 3*time.Second)
	if len(got) != 2 || status(got[0]) != "" || status(got[1]) != "408 Request Timeout" ||
		got[1].Header.Get("Nats-Pending-Messages") != "1" {
		t.Fatalf("partial batch: %v", got)
	}

	// Only max_waiting requests wait at once.
	inbox := nats.NewInbox()
	waiting, _ := nc.SubscribeSync(inbox)
	defer waiting.Unsubscribe()
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "w", AckPolicy: jetstream.AckExplicitPolicy, MaxWaiting: 1, DeliverPolicy: jetstream.DeliverNewPolicy}); err != nil {
		t.Fatal(err)
	}
	nc.PublishRequest(fmt.Sprintf("$JS.API.CONSUMER.MSG.NEXT.%s.w", name), inbox, []byte(`{"batch":1,"expires":5000000000}`))
	nc.Flush()
	if got := lastStatus(t, pullRaw(t, nc, name, "w", `{"batch":1,"expires":5000000000}`, time.Second)); got != "409 Exceeded MaxWaiting" {
		t.Errorf("second waiting request: %q", got)
	}
	// Deleting the consumer ends the request that waits.
	if err := s.DeleteConsumer(ctx, "w"); err != nil {
		t.Fatal(err)
	}
	m, err := waiting.NextMsg(2 * time.Second)
	if err != nil || status(m) != "409 Consumer Deleted" {
		t.Fatalf("waiting request after delete: %v %v", m, err)
	}
}

func TestJSAdv_PullMaxBytes(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PMB")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	payload := make([]byte, 100)
	for i := 0; i < 5; i++ {
		if _, err := js.Publish(ctx, name, payload); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy}); err != nil {
		t.Fatal(err)
	}
	got := pullRaw(t, nc, name, "c", `{"batch":5,"max_bytes":300}`, 2*time.Second)
	if len(got) < 2 || len(got) > 3 || lastStatus(t, got) != "409 Message Size Exceeds MaxBytes" {
		t.Fatalf("batch of 5 within 300 bytes: %d replies, last %q", len(got), lastStatus(t, got))
	}
	// nats.go turns it into the end of a byte-limited fetch.
	c, _ := s.Consumer(ctx, "c")
	batch, err := c.FetchBytes(300, jetstream.FetchMaxWait(time.Second))
	if err != nil {
		t.Fatal(err)
	}
	n := 0
	for range batch.Messages() {
		n++
	}
	if n == 0 || batch.Error() != nil {
		t.Fatalf("FetchBytes: %d messages, error %v", n, batch.Error())
	}
	if got := lastStatus(t, pullRaw(t, nc, name, "c", `{"batch":1,"max_bytes":10}`, time.Second)); got != "409 Message Size Exceeds MaxBytes" {
		t.Fatalf("message larger than max_bytes: %q", got)
	}
}

func TestJSAdv_PullFromPushConsumer(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PFP")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	if _, err := js.CreateOrUpdatePushConsumer(ctx, name, jetstream.ConsumerConfig{Durable: "p", DeliverSubject: nats.NewInbox(), AckPolicy: jetstream.AckExplicitPolicy}); err != nil {
		t.Fatal(err)
	}
	if got := lastStatus(t, pullRaw(t, nc, name, "p", `{"batch":1}`, time.Second)); got != "409 Consumer is push based" {
		t.Fatalf("pull from a push consumer: %q", got)
	}
}

func TestJSAdv_PauseConsumer(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("PAUSE")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	publishN(t, js, name, 2)
	until := time.Now().Add(time.Hour).UTC().Truncate(time.Second)
	c, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy, PauseUntil: &until})
	if err != nil {
		t.Fatal(err)
	}
	info, err := c.Info(ctx)
	if err != nil || !info.Paused || info.PauseRemaining <= 0 {
		t.Fatalf("created paused: %+v %v", info, err)
	}
	batch, err := c.Fetch(1, jetstream.FetchMaxWait(500*time.Millisecond))
	if err != nil {
		t.Fatal(err)
	}
	for m := range batch.Messages() {
		t.Fatalf("a paused consumer delivered %q", m.Data())
	}
	resp, err := js.ResumeConsumer(ctx, name, "c")
	if err != nil || resp.Paused {
		t.Fatalf("resume: %+v %v", resp, err)
	}
	if got := fetchAll(t, c, 2); len(got) != 2 {
		t.Fatalf("after resume got %v", got)
	}
	resp, err = js.PauseConsumer(ctx, name, "c", until)
	if err != nil || !resp.Paused || !resp.PauseUntil.Equal(until) || resp.PauseRemaining <= 0 {
		t.Fatalf("pause: %+v %v", resp, err)
	}
	info, err = c.Info(ctx)
	if err != nil || !info.Paused || info.Config.PauseUntil == nil || !info.Config.PauseUntil.Equal(until) {
		t.Fatalf("info while paused: %+v %v", info, err)
	}
	resp, err = js.PauseConsumer(ctx, name, "c", time.Now().Add(-time.Hour))
	if err != nil || resp.Paused {
		t.Fatalf("pause until a past time: %+v %v", resp, err)
	}
	if _, err := js.PauseConsumer(ctx, name, "nope", until); !errors.Is(err, jetstream.ErrConsumerNotFound) {
		t.Fatalf("pause a missing consumer: %v", err)
	}
}

// Flow control: the server asks a push subscriber to answer after about
// 1 MiB, stops at about 2 MiB until it does, and names the request in its
// heartbeats while stalled.
func TestJSAdv_PushFlowControl(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("FC")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	payload := make([]byte, 50_000)
	const total = 100
	for i := 0; i < total; i++ {
		js.PublishAsync(name, payload)
	}
	select {
	case <-js.PublishAsyncComplete():
	case <-time.After(10 * time.Second):
		t.Fatal("publishes not acknowledged")
	}

	deliver := nats.NewInbox()
	type event struct {
		data    bool
		fc      string
		stalled string
	}
	events := make(chan event, 1000)
	sub, err := nc.Subscribe(deliver, func(m *nats.Msg) {
		switch {
		case len(m.Data) > 0:
			events <- event{data: true}
		case m.Header.Get("Description") == "FlowControl Request":
			events <- event{fc: m.Reply}
		case m.Header.Get("Nats-Consumer-Stalled") != "":
			events <- event{stalled: m.Header.Get("Nats-Consumer-Stalled")}
		}
	})
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Unsubscribe()
	if _, err := js.CreateOrUpdatePushConsumer(ctx, name, jetstream.ConsumerConfig{
		Durable: "c", DeliverSubject: deliver, AckPolicy: jetstream.AckNonePolicy,
		FlowControl: true, IdleHeartbeat: 500 * time.Millisecond,
	}); err != nil {
		t.Fatal(err)
	}

	received, requests := 0, 0
	var stalledOn string
	timeout := time.After(10 * time.Second)
	for stalledOn == "" {
		select {
		case e := <-events:
			switch {
			case e.data:
				received++
			case e.fc != "":
				requests++
			default:
				stalledOn = e.stalled
			}
		case <-timeout:
			t.Fatalf("no stalled heartbeat; %d messages, %d flow control requests", received, requests)
		}
	}
	if requests != 1 || received == 0 || received >= total {
		t.Fatalf("stalled after %d of %d messages with %d flow control requests", received, total, requests)
	}
	// Answering (here the request named in the heartbeat) lets delivery go on.
	for received < total {
		if err := nc.Publish(stalledOn, nil); err != nil {
			t.Fatal(err)
		}
		stalledOn = ""
		for stalledOn == "" && received < total {
			select {
			case e := <-events:
				switch {
				case e.data:
					received++
				case e.fc != "":
					stalledOn = e.fc
				default:
					stalledOn = e.stalled
				}
			case <-timeout:
				t.Fatalf("delivery did not resume: %d of %d messages", received, total)
			}
		}
	}
}

// The jetstream push consumer of nats.go answers flow control itself.
func TestJSAdv_PushConsumerWithFlowControl(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("FCC")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	payload := make([]byte, 20_000)
	const total = 300
	for i := 0; i < total; i++ {
		js.PublishAsync(name, payload)
	}
	<-js.PublishAsyncComplete()
	c, err := js.CreateOrUpdatePushConsumer(ctx, name, jetstream.ConsumerConfig{
		Durable: "c", DeliverSubject: nats.NewInbox(), AckPolicy: jetstream.AckExplicitPolicy,
		FlowControl: true, IdleHeartbeat: 500 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	got := make(chan struct{}, total)
	cc, err := c.Consume(func(m jetstream.Msg) {
		m.Ack()
		got <- struct{}{}
	})
	if err != nil {
		t.Fatal(err)
	}
	defer cc.Stop()
	for i := 0; i < total; i++ {
		select {
		case <-got:
		case <-time.After(10 * time.Second):
			t.Fatalf("received %d of %d messages", i, total)
		}
	}
}

// directGet sends a direct get request and collects the replies up to the
// first status.
func directGet(t *testing.T, nc *nats.Conn, subject, request string) []*nats.Msg {
	t.Helper()
	inbox := nats.NewInbox()
	sub, err := nc.SubscribeSync(inbox)
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Unsubscribe()
	if err := nc.PublishRequest(subject, inbox, []byte(request)); err != nil {
		t.Fatal(err)
	}
	var out []*nats.Msg
	for {
		m, err := sub.NextMsg(2 * time.Second)
		if err != nil {
			t.Fatalf("%s %s: after %d replies: %v", subject, request, len(out), err)
		}
		out = append(out, m)
		// A single message has no Nats-Num-Pending; a batch ends with a status.
		if m.Header.Get("Status") != "" || m.Header.Get("Nats-Num-Pending") == "" {
			return out
		}
	}
}

func TestJSAdv_DirectGetBatches(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("DG")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, AllowDirect: true})
	for i, s := range []string{"a", "b", "a", "c"} {
		if _, err := js.Publish(ctx, name+"."+s, []byte(fmt.Sprint(i+1))); err != nil {
			t.Fatal(err)
		}
	}
	api := "$JS.API.DIRECT.GET." + name
	summary := func(msgs []*nats.Msg) []string {
		var out []string
		for _, m := range msgs {
			if st := status(m); st != "" {
				line := st
				for _, h := range []string{"Nats-Num-Pending", "Nats-Last-Sequence", "Nats-UpTo-Sequence"} {
					if v := m.Header.Get(h); v != "" {
						line += " " + h + "=" + v
					}
				}
				out = append(out, line)
				continue
			}
			out = append(out, fmt.Sprintf("%s %s pending=%s last=%s", m.Header.Get("Nats-Sequence"),
				m.Header.Get("Nats-Subject"), m.Header.Get("Nats-Num-Pending"), m.Header.Get("Nats-Last-Sequence")))
		}
		return out
	}
	cases := []struct {
		request string
		want    []string
	}{
		{fmt.Sprintf(`{"next_by_subj":"%s.a","batch":5}`, name), []string{
			fmt.Sprintf("1 %s.a pending=1 last=0", name),
			fmt.Sprintf("3 %s.a pending=0 last=1", name),
			"204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=3",
		}},
		{`{"seq":2,"batch":2}`, []string{
			fmt.Sprintf("2 %s.b pending=2 last=0", name),
			fmt.Sprintf("3 %s.a pending=1 last=2", name),
			"204 EOB Nats-Num-Pending=1 Nats-Last-Sequence=3",
		}},
		{fmt.Sprintf(`{"multi_last":["%[1]s.a","%[1]s.b"],"up_to_seq":2}`, name), []string{
			fmt.Sprintf("1 %s.a pending=1 last=0", name),
			fmt.Sprintf("2 %s.b pending=0 last=1", name),
			"204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=2 Nats-UpTo-Sequence=2",
		}},
		{fmt.Sprintf(`{"last_by_subj":"%s.*"}`, name), []string{fmt.Sprintf("4 %s.c pending= last=", name)}},
		{`{"seq":99,"batch":2}`, []string{"404 Message Not Found"}},
		{``, []string{"408 Empty Request"}},
		{`{}`, []string{"408 Empty Request"}},
		{`not json`, []string{"408 Malformed Request"}},
	}
	for _, tc := range cases {
		got := summary(directGet(t, nc, api, tc.request))
		if fmt.Sprint(got) != fmt.Sprint(tc.want) {
			t.Errorf("direct get %s:\n got %q\nwant %q", tc.request, got, tc.want)
		}
	}

	// Without allow_direct nobody answers.
	other := uniq("NODG")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: other, Subjects: []string{other}})
	if _, err := nc.Request("$JS.API.DIRECT.GET."+other, []byte(`{"seq":1}`), time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Errorf("direct get without allow_direct: %v", err)
	}
}

func TestJSAdv_MsgGetAndDeleteErrors(t *testing.T) {
	requireTier(t, "js-advanced")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("MG")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}})
	publishN(t, js, name+".a", 3)
	if _, err := s.GetLastMsgForSubject(ctx, name+".*"); err != nil {
		t.Errorf("last message of a wildcard subject: %v", err)
	}
	request := func(api, body string) map[string]any {
		t.Helper()
		m, err := nc.Request(fmt.Sprintf("$JS.API.STREAM.MSG.%s.%s", api, name), []byte(body), 2*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		var reply map[string]any
		if err := json.Unmarshal(m.Data, &reply); err != nil {
			t.Fatal(err)
		}
		return reply
	}
	errCode := func(reply map[string]any) float64 {
		e, _ := reply["error"].(map[string]any)
		code, _ := e["err_code"].(float64)
		return code
	}
	for _, tc := range []struct {
		api, body string
		want      float64
	}{
		{"GET", `{}`, 10003},
		{"GET", fmt.Sprintf(`{"seq":1,"last_by_subj":"%s.a"}`, name), 10003},
		{"GET", `{"seq":99}`, 10037},
		{"DELETE", `{}`, 10003},
	} {
		if got := errCode(request(tc.api, tc.body)); got != tc.want {
			t.Errorf("%s %s: err_code %v, want %v", tc.api, tc.body, got, tc.want)
		}
	}
	if err := s.DeleteMsg(ctx, 2); err != nil {
		t.Fatal(err)
	}
	if got := errCode(request("DELETE", `{"seq":2}`)); got != 10043 {
		t.Errorf("delete a deleted message: err_code %v", got)
	}
	info, err := s.Info(ctx)
	if err != nil || info.State.NumDeleted != 1 {
		t.Fatalf("num_deleted: %+v %v", info.State, err)
	}
	info, err = s.Info(ctx, jetstream.WithSubjectFilter(">"))
	if err != nil || info.State.Subjects[name+".a"] != 2 {
		t.Fatalf("subjects: %+v %v", info.State.Subjects, err)
	}
}

// waitFor polls until ok or fails after a few seconds.
func waitFor(t *testing.T, what string, ok func() bool) {
	t.Helper()
	for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline); time.Sleep(20 * time.Millisecond) {
		if ok() {
			return
		}
	}
	t.Fatalf("timed out waiting for %s", what)
}

func TestJSAdv_Mirror(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	origin := uniq("MO")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: origin, Subjects: []string{origin + ".*"}})
	for _, s := range []string{"a", "b", "a", "b"} {
		if _, err := js.Publish(ctx, origin+"."+s, []byte(s)); err != nil {
			t.Fatal(err)
		}
	}
	name := uniq("MM")
	m := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Mirror: &jetstream.StreamSource{Name: origin, FilterSubject: origin + ".b"}})
	if _, err := js.Publish(ctx, origin+".b", []byte("b")); err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, m, 3, "mirrored")
	info, err := m.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if info.State.FirstSeq != 2 || info.State.LastSeq != 5 || info.State.NumDeleted != 1 {
		t.Errorf("mirror state: %+v", info.State)
	}
	if info.Mirror == nil || info.Mirror.Name != origin || info.Mirror.FilterSubject != origin+".b" {
		t.Errorf("mirror info: %+v", info.Mirror)
	}
	o, _ := js.Stream(ctx, origin)
	om, _ := o.GetMsg(ctx, 4)
	mm, err := m.GetMsg(ctx, 4)
	if err != nil || !om.Time.Equal(mm.Time) || mm.Subject != origin+".b" || len(mm.Header) != 0 {
		t.Errorf("mirrored message 4: %+v %v", mm, err)
	}

	// A mirror takes no subjects, and its mirror can not change.
	_, err = js.CreateStream(ctx, jetstream.StreamConfig{Name: uniq("MX"), Subjects: []string{uniq("mx")}, Mirror: &jetstream.StreamSource{Name: origin}})
	expectErrCode(t, "mirror with subjects", err, 10034)
	_, err = js.UpdateStream(ctx, jetstream.StreamConfig{Name: name, Mirror: &jetstream.StreamSource{Name: origin}})
	expectErrCode(t, "changing the mirror", err, 10055)
	_, err = js.CreateStream(ctx, jetstream.StreamConfig{Name: uniq("MS"), Mirror: &jetstream.StreamSource{Name: origin}, Sources: []*jetstream.StreamSource{{Name: origin}}})
	expectErrCode(t, "mirror with sources", err, 10031)

	// Starting part way through.
	late := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("ML"), Mirror: &jetstream.StreamSource{Name: origin, OptStartSeq: 3}})
	waitMsgs(t, late, 3, "mirrored from sequence 3")
	if st := streamState(t, late); st.FirstSeq != 3 {
		t.Errorf("mirror from 3 starts at %d", st.FirstSeq)
	}
}

func TestJSAdv_Sources(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	a, b := uniq("SA"), uniq("SB")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: a, Subjects: []string{a + ".*"}})
	createStream(t, js, ctx, jetstream.StreamConfig{Name: b, Subjects: []string{b}})
	js.Publish(ctx, a+".x", []byte("1"))
	js.Publish(ctx, a+".y", []byte("2"))
	js.Publish(ctx, b, []byte("3"))
	name := uniq("SS")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Sources: []*jetstream.StreamSource{
		{Name: a, SubjectTransforms: []jetstream.SubjectTransformConfig{{Source: a + ".*", Destination: "moved.{{wildcard(1)}}"}}},
		{Name: b},
		{Name: a, FilterSubject: a + ".y"},
	}})
	waitMsgs(t, s, 4, "sourced")
	seen := map[string]string{}
	for seq := uint64(1); seq <= 4; seq++ {
		m, err := s.GetMsg(ctx, seq)
		if err != nil {
			t.Fatal(err)
		}
		seen[m.Subject+" "+string(m.Data)] = m.Header.Get("Nats-Stream-Source")
	}
	want := map[string]string{
		"moved.x 1": a + " 1 " + a + ".* moved.{{wildcard(1)}} " + a + ".x",
		"moved.y 2": a + " 2 " + a + ".* moved.{{wildcard(1)}} " + a + ".y",
		b + " 3":    b + " 1 > > " + b,
		a + ".y 2":  a + " 2 " + a + ".y > " + a + ".y",
	}
	for k, prefix := range want {
		if got, ok := seen[k]; !ok || !strings.HasPrefix(got, prefix+" ") {
			t.Errorf("message %q: Nats-Stream-Source %q, want %q and an identity", k, got, prefix)
		}
	}
	info, err := s.Info(ctx)
	if err != nil || len(info.Sources) != 3 {
		t.Fatalf("sources info: %+v %v", info, err)
	}
	// The order of info.Sources is not defined: nats-server builds it from a
	// map, so match each configured source wherever it is reported.
	describe := func(name, filter string, transforms []jetstream.SubjectTransformConfig) string {
		d := name + " filter=" + filter
		for _, tr := range transforms {
			d += " " + tr.Source + "->" + tr.Destination
		}
		return d
	}
	wantSources := map[string]bool{
		describe(a, "", []jetstream.SubjectTransformConfig{{Source: a + ".*", Destination: "moved.{{wildcard(1)}}"}}): true,
		describe(b, "", nil):     true,
		describe(a, a+".y", nil): true,
	}
	for _, si := range info.Sources {
		d := describe(si.Name, si.FilterSubject, si.SubjectTransforms)
		if !wantSources[d] {
			t.Errorf("sources info: unexpected or repeated source %q (%+v)", d, si)
		}
		delete(wantSources, d)
	}
	for d := range wantSources {
		t.Errorf("sources info: source %q not reported", d)
	}

	// A source that does not exist reports an error. (nats-server retries
	// it with a back-off of several seconds, so picking it up later is not
	// checked here.)
	w := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("SW"), Sources: []*jetstream.StreamSource{{Name: uniq("SN")}}})
	waitFor(t, "the missing source error", func() bool {
		info, err := w.Info(ctx)
		return err == nil && len(info.Sources) == 1 && info.Sources[0].Error != nil && info.Sources[0].Error.ErrorCode == 10059
	})

	// Cycles are refused.
	_, err = js.CreateStream(ctx, jetstream.StreamConfig{Name: a, Subjects: []string{a + ".*"}, Sources: []*jetstream.StreamSource{{Name: name}}})
	if err == nil {
		_, err = js.UpdateStream(ctx, jetstream.StreamConfig{Name: a, Subjects: []string{a + ".*"}, Sources: []*jetstream.StreamSource{{Name: name}}})
	}
	if err == nil || !strings.Contains(err.Error(), "detected cycle") {
		t.Errorf("a source cycle: %v", err)
	}
}

// Key-value buckets built from others, as nats.go sets them up.
func TestJSAdv_KVMirrorAndSources(t *testing.T) {
	requireTier(t, "js-advanced")
	js, ctx := newJS(t, connectNATS(t))
	bucket := uniq("KVO")
	kv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: bucket, History: 3})
	if err != nil {
		t.Fatal(err)
	}
	kv.Put(ctx, "k1", []byte("v1"))
	kv.Put(ctx, "k2", []byte("v2"))

	// A mirror bucket holds the keys under the origin's subjects.
	mirrorBucket := uniq("KVM")
	if _, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: mirrorBucket, Mirror: &jetstream.StreamSource{Name: bucket}}); err != nil {
		t.Fatal(err)
	}
	ms, err := js.Stream(ctx, "KV_"+mirrorBucket)
	if err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, ms, 2, "mirrored keys")
	if m, err := ms.GetLastMsgForSubject(ctx, "$KV."+bucket+".k2"); err != nil || string(m.Data) != "v2" {
		t.Errorf("mirrored key: %v %v", m, err)
	}
	if info, err := ms.Info(ctx); err != nil || !info.Config.MirrorDirect {
		t.Errorf("mirror bucket config: %+v %v", info, err)
	}

	combined, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: uniq("KVS"), Sources: []*jetstream.StreamSource{{Name: bucket}}})
	if err != nil {
		t.Fatal(err)
	}
	waitFor(t, "the sourced key", func() bool {
		e, err := combined.Get(ctx, "k1")
		return err == nil && string(e.Value()) == "v1"
	})
	kv.Put(ctx, "k1", []byte("v1b"))
	waitFor(t, "the updated sourced key", func() bool {
		e, err := combined.Get(ctx, "k1")
		return err == nil && string(e.Value()) == "v1b"
	})
	kv.Delete(ctx, "k2")
	waitFor(t, "the sourced delete", func() bool {
		_, err := combined.Get(ctx, "k2")
		return errors.Is(err, jetstream.ErrKeyNotFound)
	})
}
