package conformance

import (
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "js-parity",
		Prefix:      "TestJSParity_",
		Kinds:       NATSKinds,
		Description: "JetStream corner cases held to nats-server: consumer filters on mirrors and sources, direct get by time and its limits, rollups taken from an origin, redelivery backoff and delay, pending counts, acks, idle consumers, and what the nats CLI shows",
	})
}

// Consumer filters are checked for their form only, never against the
// stream's subjects: a mirror or a stream with sources lists none.
func TestJSParity_FilteredConsumersOnMirrorsAndSources(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	origin := uniq("PO")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: origin, Subjects: []string{origin + ".*"}})
	for _, s := range []string{"a", "b", "a"} {
		if _, err := js.Publish(ctx, origin+"."+s, []byte(s)); err != nil {
			t.Fatal(err)
		}
	}
	mirror := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PM"), Mirror: &jetstream.StreamSource{Name: origin}})
	sourced := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PS"), Sources: []*jetstream.StreamSource{{Name: origin}}})
	waitMsgs(t, mirror, 3, "mirrored")
	waitMsgs(t, sourced, 3, "sourced")

	for _, s := range []jetstream.Stream{mirror, sourced} {
		name := s.CachedInfo().Config.Name
		c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "a", FilterSubject: origin + ".a", AckPolicy: jetstream.AckNonePolicy})
		if err != nil {
			t.Fatalf("%s: filtered consumer: %v", name, err)
		}
		if got := fetchAll(t, c, 2); fmt.Sprint(got) != "[a a]" {
			t.Errorf("%s: filtered consumer got %q", name, got)
		}
		oc, err := s.OrderedConsumer(ctx, jetstream.OrderedConsumerConfig{FilterSubjects: []string{origin + ".b"}})
		if err != nil {
			t.Fatalf("%s: filtered ordered consumer: %v", name, err)
		}
		m, err := oc.Next(jetstream.FetchMaxWait(5 * time.Second))
		if err != nil || string(m.Data()) != "b" {
			t.Errorf("%s: filtered ordered consumer: %v %v", name, m, err)
		}
	}

	// Filters outside a plain stream's subjects are accepted too.
	plain, _ := js.Stream(ctx, origin)
	if _, err := plain.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "elsewhere", FilterSubject: "elsewhere.>", AckPolicy: jetstream.AckExplicitPolicy}); err != nil {
		t.Errorf("a filter outside the stream's subjects: %v", err)
	}
	for _, tc := range []struct {
		what string
		cfg  jetstream.ConsumerConfig
		code int
	}{
		{"both filter forms", jetstream.ConsumerConfig{FilterSubject: origin + ".a", FilterSubjects: []string{origin + ".b"}}, 10136},
		{"an empty filter", jetstream.ConsumerConfig{FilterSubjects: []string{origin + ".a", ""}}, 10139},
		{"overlapping filters", jetstream.ConsumerConfig{FilterSubjects: []string{origin + ".*", origin + ".a"}}, 10138},
	} {
		tc.cfg.Durable = "bad"
		tc.cfg.AckPolicy = jetstream.AckExplicitPolicy
		_, err := plain.CreateOrUpdateConsumer(ctx, tc.cfg)
		expectErrCode(t, tc.what, err, tc.code)
	}
	// nats.go puts a single filter into the request subject, which an
	// invalid one cannot be part of: sent by hand.
	nc := connectNATS(t)
	request := fmt.Sprintf(`{"stream_name":%q,"config":{"durable_name":"bad","ack_policy":"explicit","filter_subject":%q}}`, origin, origin+"..a")
	reply, err := nc.Request(fmt.Sprintf("$JS.API.CONSUMER.CREATE.%s.bad", origin), []byte(request), 2*time.Second)
	if err != nil || !strings.Contains(string(reply.Data), `"err_code":10052`) {
		t.Errorf("an invalid filter: %v %v", reply, err)
	}
}

// What nats.go's key-value calls do on a bucket built with Mirror or
// Sources. A mirror bucket keeps the origin's subjects, which the bucket's
// own key calls do not look at.
func TestJSParity_KVMirrorAndSourcesKeys(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	bucket := uniq("PKO")
	kv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: bucket, History: 3})
	if err != nil {
		t.Fatal(err)
	}
	kv.Put(ctx, "k1", []byte("v1"))
	kv.Put(ctx, "k1", []byte("v1b"))
	kv.Put(ctx, "k2", []byte("v2"))

	mirrorBucket := uniq("PKM")
	mkv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: mirrorBucket, Mirror: &jetstream.StreamSource{Name: bucket}})
	if err != nil {
		t.Fatal(err)
	}
	ms, _ := js.Stream(ctx, "KV_"+mirrorBucket)
	// The mirror bucket keeps one value a key, its own history setting.
	waitFor(t, "the mirrored keys", func() bool { return streamState(t, ms).LastSeq == 3 })
	if _, err := mkv.Keys(ctx); !errors.Is(err, jetstream.ErrNoKeysFound) {
		t.Errorf("mirror bucket keys: %v, want %v", err, jetstream.ErrNoKeysFound)
	}
	if _, err := mkv.History(ctx, "k1"); !errors.Is(err, jetstream.ErrKeyNotFound) {
		t.Errorf("mirror bucket history: %v, want %v", err, jetstream.ErrKeyNotFound)
	}
	w, err := mkv.WatchAll(ctx)
	if err != nil {
		t.Fatalf("mirror bucket watch: %v", err)
	}
	select {
	case e := <-w.Updates():
		if e != nil {
			t.Errorf("mirror bucket watch: first update %v, want the end of the initial values", e)
		}
	case <-time.After(5 * time.Second):
		t.Error("mirror bucket watch: no end of the initial values")
	}
	w.Stop()

	// A bucket with sources stores the keys under its own name.
	skv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: uniq("PKS"), History: 3, Sources: []*jetstream.StreamSource{{Name: bucket}}})
	if err != nil {
		t.Fatal(err)
	}
	waitFor(t, "the sourced keys", func() bool {
		keys, err := skv.Keys(ctx)
		return err == nil && fmt.Sprint(keys) == "[k1 k2]"
	})
	h, err := skv.History(ctx, "k1")
	if err != nil || len(h) != 2 || string(h[0].Value()) != "v1" || string(h[1].Value()) != "v1b" {
		t.Errorf("sourced bucket history: %v %v", h, err)
	}
	w, err = skv.Watch(ctx, "k2")
	if err != nil {
		t.Fatal(err)
	}
	defer w.Stop()
	select {
	case e := <-w.Updates():
		if e == nil || string(e.Value()) != "v2" {
			t.Errorf("sourced bucket watch: %v", e)
		}
	case <-time.After(5 * time.Second):
		t.Error("sourced bucket watch: nothing")
	}
}

// directSummary sums up direct get replies: "<seq> <subject>" per message,
// with " p=<pending>" in a batch, then the status line and its headers.
func directSummary(msgs []*nats.Msg) []string {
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
		line := m.Header.Get("Nats-Sequence") + " " + m.Header.Get("Nats-Subject")
		if p := m.Header.Get("Nats-Num-Pending"); p != "" {
			line += " p=" + p
		}
		out = append(out, line)
	}
	return out
}

func expectDirect(t *testing.T, nc *nats.Conn, stream, request string, want ...string) {
	t.Helper()
	got := directSummary(directGet(t, nc, "$JS.API.DIRECT.GET."+stream, request))
	if fmt.Sprint(got) != fmt.Sprint(want) {
		t.Errorf("direct get %s:\n got %q\nwant %q", request, got, want)
	}
}

func TestJSParity_DirectGetByStartTime(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PDT")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".*"}, AllowDirect: true})
	for _, k := range []string{"a", "b"} {
		if _, err := js.Publish(ctx, name+"."+k, []byte(k)); err != nil {
			t.Fatal(err)
		}
	}
	time.Sleep(20 * time.Millisecond)
	cut := time.Now().UTC()
	time.Sleep(20 * time.Millisecond)
	for _, k := range []string{"c", "d"} {
		if _, err := js.Publish(ctx, name+"."+k, []byte(k)); err != nil {
			t.Fatal(err)
		}
	}
	epoch := `"start_time":"1970-01-01T00:00:00Z"`
	at := fmt.Sprintf(`"start_time":%q`, cut.Format(time.RFC3339Nano))

	// Without a batch, one message: the first at or after the time.
	expectDirect(t, nc, name, "{"+epoch+"}", "1 "+name+".a")
	expectDirect(t, nc, name, "{"+at+"}", "3 "+name+".c")
	expectDirect(t, nc, name, "{"+at+`,"batch":5}`,
		"3 "+name+".c p=1", "4 "+name+".d p=0", "204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=4")
	expectDirect(t, nc, name, "{"+epoch+fmt.Sprintf(`,"next_by_subj":"%s.b"}`, name), "2 "+name+".b")
	expectDirect(t, nc, name, `{"start_time":"2200-01-01T00:00:00Z"}`, "404 Message Not Found")
	expectDirect(t, nc, name, "{"+epoch+`,"seq":3}`, "408 Bad Request")
	expectDirect(t, nc, name, "{"+epoch+fmt.Sprintf(`,"last_by_subj":"%s.a"}`, name), "408 Bad Request")
	expectDirect(t, nc, name, `{"start_time":"yesterday"}`, "408 Malformed Request")

	// The stream's own message get takes a start time as well.
	reply, err := nc.Request("$JS.API.STREAM.MSG.GET."+name, []byte("{"+at+"}"), 2*time.Second)
	if err != nil || !strings.Contains(string(reply.Data), `"seq":3`) {
		t.Errorf("message get by start time: %v %v", reply, err)
	}
	reply, err = nc.Request("$JS.API.STREAM.MSG.GET."+name, []byte(`{"seq":1,"batch":2}`), 2*time.Second)
	if err != nil || !strings.Contains(string(reply.Data), `"err_code":10003`) {
		t.Errorf("message get with a batch: %v %v", reply, err)
	}
}

func TestJSParity_DirectGetLimits(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PDL")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".>"}, AllowDirect: true})
	for i := 0; i < 1025; i++ {
		if _, err := js.PublishAsync(fmt.Sprintf("%s.k%d", name, i), []byte("0123456789")); err != nil {
			t.Fatal(err)
		}
	}
	select {
	case <-js.PublishAsyncComplete():
	case <-time.After(30 * time.Second):
		t.Fatal("publishing timed out")
	}
	k := func(i int) string { return fmt.Sprintf("%s.k%d", name, i) }

	// max_bytes ends a batch once that much was sent: subject and payload.
	expectDirect(t, nc, name, `{"seq":1,"batch":5,"max_bytes":1}`,
		"1 "+k(0)+" p=1024", "204 EOB Nats-Num-Pending=1024 Nats-Last-Sequence=1")
	size := len(k(0)) + 10
	got := directSummary(directGet(t, nc, "$JS.API.DIRECT.GET."+name, fmt.Sprintf(`{"seq":1,"batch":5,"max_bytes":%d}`, 2*size+1)))
	if len(got) != 4 {
		t.Errorf("batch up to %d bytes: %q", 2*size+1, got)
	}
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":[%q,%q],"max_bytes":1}`, k(1), k(2)),
		"2 "+k(1)+" p=1", "204 EOB Nats-Num-Pending=1 Nats-Last-Sequence=2 Nats-UpTo-Sequence=1025")

	// multi_last answers at most 1024 subjects.
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":["%s.>"]}`, name), "413 Too Many Results")
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":["%s.>"],"up_to_seq":1024}`, name),
		directMultiAll(name, 1024)...)
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":[%q,%q],"batch":1}`, k(1), k(1000)),
		"2 "+k(1)+" p=1", "204 EOB Nats-Num-Pending=1 Nats-Last-Sequence=2 Nats-UpTo-Sequence=1025")
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":[%q,%q],"seq":3}`, k(1), k(1000)),
		"1001 "+k(1000)+" p=0", "204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=1001 Nats-UpTo-Sequence=1025")
	expectDirect(t, nc, name, `{"multi_last":["nothing.here"]}`, "404 No Results")
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":[%q],"up_to_time":"1970-01-01T00:00:00Z"}`, k(1)), "404 No Results")
	expectDirect(t, nc, name, fmt.Sprintf(`{"multi_last":[%q],"next_by_subj":%q}`, k(1), k(1)), "408 Bad Request")

	// no_hdr sends the payload alone.
	msgs := directGet(t, nc, "$JS.API.DIRECT.GET."+name, `{"seq":1,"no_hdr":true}`)
	if len(msgs) != 1 || len(msgs[0].Header) != 0 || string(msgs[0].Data) != "0123456789" {
		t.Errorf("direct get without headers: %+v", msgs)
	}
}

// directMultiAll is the reply to a multi_last over the first n subjects of
// TestJSParity_DirectGetLimits.
func directMultiAll(name string, n int) []string {
	var out []string
	for i := 0; i < n; i++ {
		out = append(out, fmt.Sprintf("%d %s.k%d p=%d", i+1, name, i, n-i-1))
	}
	return append(out, fmt.Sprintf("204 EOB Nats-Num-Pending=0 Nats-Last-Sequence=%d Nats-UpTo-Sequence=%d", n, n))
}

// A mirror or a source stores a Nats-Rollup message of its origin as it
// is; it purges only if it allows rollups itself.
func TestJSParity_RollupsTakenFromAnOrigin(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	origin := uniq("PRO")
	o := createStream(t, js, ctx, jetstream.StreamConfig{Name: origin, Subjects: []string{origin + ".*"}, AllowRollup: true})
	publishN(t, js, origin+".a", 2)
	plainMirror := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PRM"), Mirror: &jetstream.StreamSource{Name: origin}})
	rollupMirror := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PRR"), Mirror: &jetstream.StreamSource{Name: origin}, AllowRollup: true})
	plainSource := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PRS"), Sources: []*jetstream.StreamSource{{Name: origin}}})
	rollupSource := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("PRT"), Sources: []*jetstream.StreamSource{{Name: origin}}, AllowRollup: true})
	all := []jetstream.Stream{plainMirror, rollupMirror, plainSource, rollupSource}
	for _, s := range all {
		waitMsgs(t, s, 2, "the first messages")
	}

	m := nats.NewMsg(origin + ".a")
	m.Header.Set("Nats-Rollup", "sub")
	m.Data = []byte("rolled up")
	if _, err := js.PublishMsg(ctx, m); err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, o, 1, "the origin's rollup")
	waitFor(t, "the rollup to be taken", func() bool {
		for _, s := range all {
			if streamState(t, s).LastSeq != 3 {
				return false
			}
		}
		return true
	})
	for _, tc := range []struct {
		s           jetstream.Stream
		msgs, first uint64
	}{
		{plainMirror, 3, 1},
		{rollupMirror, 1, 3},
		{plainSource, 3, 1},
		{rollupSource, 1, 3},
	} {
		st := streamState(t, tc.s)
		if st.Msgs != tc.msgs || st.FirstSeq != tc.first {
			t.Errorf("%s: %d messages from %d, want %d from %d", tc.s.CachedInfo().Config.Name, st.Msgs, st.FirstSeq, tc.msgs, tc.first)
		}
	}
}

// What the nats CLI shows or relies on, besides what client libraries use.

func TestJSParity_StreamSettingsOfTheCLI(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))

	// nats stream add --first-sequence
	name := uniq("CLIF")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, FirstSeq: 1000})
	ack, err := js.Publish(ctx, name, []byte("x"))
	if err != nil || ack.Sequence != 1000 {
		t.Errorf("first message of a stream starting at 1000: %+v %v", ack, err)
	}

	// nats stream gaps
	publishN(t, js, name, 5)
	for _, seq := range []uint64{1001, 1003} {
		if err := s.DeleteMsg(ctx, seq); err != nil {
			t.Fatal(err)
		}
	}
	info, err := s.Info(ctx, jetstream.WithDeletedDetails(true))
	if err != nil || fmt.Sprint(info.State.Deleted) != "[1001 1003]" {
		t.Errorf("deleted messages %v %v, want [1001 1003]", info.State.Deleted, err)
	}

	// A mirror is up to date although the origin's last messages are gone.
	if err := s.DeleteMsg(ctx, 1005); err != nil {
		t.Fatal(err)
	}
	mirror := createStream(t, js, ctx, jetstream.StreamConfig{Name: uniq("CLIM"), Mirror: &jetstream.StreamSource{Name: name}})
	waitMsgs(t, mirror, 3, "mirrored")
	waitFor(t, "the mirror to have no lag", func() bool {
		info, err := mirror.Info(ctx)
		return err == nil && info.Mirror != nil && info.Mirror.Lag == 0
	})

	// nats stream seal
	cfg := jetstream.StreamConfig{Name: uniq("CLIS"), MaxAge: time.Hour, AllowRollup: true}
	createStream(t, js, ctx, cfg)
	cfg.Sealed = true
	sealed, err := js.UpdateStream(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	c := sealed.CachedInfo().Config
	if c.MaxAge != 0 || c.Discard != jetstream.DiscardNew || !c.DenyDelete || !c.DenyPurge || c.AllowRollup {
		t.Errorf("a sealed stream can still change: %+v", c)
	}

	nc := connectNATS(t)
	for _, subject := range []string{"", "a..b"} {
		reply, err := nc.Request("$JS.API.STREAM.CREATE.CLIBAD", []byte(fmt.Sprintf(`{"name":"CLIBAD","subjects":[%q],"retention":"limits","storage":"file","num_replicas":1,"max_consumers":-1,"max_msgs":-1,"max_bytes":-1,"max_msgs_per_subject":-1}`, subject)), 2*time.Second)
		if err != nil || !strings.Contains(string(reply.Data), `"err_code":10052`) {
			t.Errorf("a stream with subject %q: %v %v", subject, reply, err)
		}
	}
	if ip, err := nc.GetClientIP(); err != nil || !ip.IsLoopback() {
		t.Errorf("client address in INFO: %v %v", ip, err)
	}
}

func TestJSParity_RedeliveryBackoffAndDelay(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("BACK")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	publishN(t, js, name, 1)
	next := func(c jetstream.Consumer) (*jetstream.MsgMetadata, jetstream.Msg) {
		t.Helper()
		m, err := c.Next(jetstream.FetchMaxWait(5 * time.Second))
		if err != nil {
			t.Fatal(err)
		}
		meta, err := m.Metadata()
		if err != nil {
			t.Fatal(err)
		}
		return meta, m
	}

	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "backoff", AckPolicy: jetstream.AckExplicitPolicy,
		MaxDeliver: 4, BackOff: []time.Duration{200 * time.Millisecond, 900 * time.Millisecond}})
	if err != nil {
		t.Fatal(err)
	}
	if got := c.CachedInfo().Config.AckWait; got != 200*time.Millisecond {
		t.Errorf("ack wait %v, want the first backoff", got)
	}
	var last time.Time
	for i, least := range []time.Duration{0, 200 * time.Millisecond, 900 * time.Millisecond, 900 * time.Millisecond} {
		meta, _ := next(c)
		if waited := time.Since(last); waited < least-50*time.Millisecond {
			t.Errorf("delivery %d came after %v, want at least %v", i+1, waited, least)
		}
		last = time.Now()
		if meta.NumDelivered != uint64(i+1) || meta.Sequence.Consumer != uint64(i+1) {
			t.Errorf("delivery %d: %+v", i+1, meta)
		}
	}
	_, err = s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "bad", AckPolicy: jetstream.AckExplicitPolicy,
		MaxDeliver: 1, BackOff: []time.Duration{time.Second, time.Second}})
	expectErrCode(t, "more backoffs than deliveries", err, 10116)

	c, err = s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "delay", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatal(err)
	}
	_, m := next(c)
	if err := m.NakWithDelay(700 * time.Millisecond); err != nil {
		t.Fatal(err)
	}
	start := time.Now()
	_, m = next(c)
	if waited := time.Since(start); waited < 600*time.Millisecond {
		t.Errorf("came again %v after a nak with a delay of 700ms", waited)
	}
	if err := m.DoubleAck(ctx); err != nil {
		t.Fatal(err)
	}
	info, err := c.Info(ctx)
	if err != nil || info.Delivered.Last == nil || info.AckFloor.Last == nil {
		t.Errorf("times of the last delivery and ack: %+v %v", info, err)
	}
}

// A push consumer without heartbeats stays as long as someone listens, and a
// consumer nobody uses goes, a durable one too if it was given a threshold.
func TestJSParity_InactiveConsumers(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PIC")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	inbox := nats.NewInbox()
	sub, err := nc.SubscribeSync(inbox)
	if err != nil {
		t.Fatal(err)
	}
	nc.Flush()
	request := fmt.Sprintf(`{"stream_name":%q,"config":{"name":"push","deliver_subject":%q,"ack_policy":"none","inactive_threshold":500000000}}`, name, inbox)
	reply, err := nc.Request("$JS.API.CONSUMER.CREATE."+name+".push", []byte(request), 2*time.Second)
	if err != nil || strings.Contains(string(reply.Data), `"error"`) {
		t.Fatalf("push consumer: %v %v", reply, err)
	}
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "idle", AckPolicy: jetstream.AckExplicitPolicy, InactiveThreshold: 500 * time.Millisecond}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "stays", AckPolicy: jetstream.AckExplicitPolicy}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "the idle durable consumer to go", func() bool {
		_, err := s.Consumer(ctx, "idle")
		return errors.Is(err, jetstream.ErrConsumerNotFound)
	})
	time.Sleep(time.Second)
	if _, err := js.Publish(ctx, name, []byte("x")); err != nil {
		t.Fatal(err)
	}
	if m, err := sub.NextMsg(2 * time.Second); err != nil || string(m.Data) != "x" {
		t.Errorf("the push consumer went while it was listened to: %v %v", m, err)
	}
	if _, err := s.Consumer(ctx, "stays"); err != nil {
		t.Errorf("a durable consumer without a threshold: %v", err)
	}
}

// An app creates its consumer each time it starts.
func TestJSParity_CreateConsumerAgain(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	name := uniq("PCA")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	cfg := jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy, MaxDeliver: 3}
	for i := 0; i < 2; i++ {
		if _, err := s.CreateConsumer(ctx, cfg); err != nil {
			t.Fatalf("create %d: %v", i, err)
		}
	}
	cfg.MaxDeliver = 4
	if _, err := s.CreateConsumer(ctx, cfg); !errors.Is(err, jetstream.ErrConsumerExists) {
		t.Errorf("create with other settings: %v, want %v", err, jetstream.ErrConsumerExists)
	}
	// An update leaves it paused.
	if _, err := s.PauseConsumer(ctx, "c", time.Now().Add(time.Hour)); err != nil {
		t.Fatal(err)
	}
	c, err := s.UpdateConsumer(ctx, cfg)
	if err != nil {
		t.Fatal(err)
	}
	if !c.CachedInfo().Paused {
		t.Error("the update resumed the consumer")
	}
}

// Messages that the limits removed are no longer pending.
func TestJSParity_PendingAfterLimits(t *testing.T) {
	requireTier(t, "js-parity")
	js, ctx := newJS(t, connectNATS(t))
	for _, tc := range []struct {
		what      string
		cfg       jetstream.StreamConfig
		all, some uint64
	}{
		{"max msgs", jetstream.StreamConfig{MaxMsgs: 10}, 10, 10},
		{"max msgs per subject", jetstream.StreamConfig{MaxMsgsPerSubject: 1}, 2, 1},
	} {
		name := uniq("PPL")
		tc.cfg.Name, tc.cfg.Subjects = name, []string{name + ".*"}
		s := createStream(t, js, ctx, tc.cfg)
		all, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "all", AckPolicy: jetstream.AckExplicitPolicy})
		if err != nil {
			t.Fatal(err)
		}
		some, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "some", FilterSubject: name + ".a", AckPolicy: jetstream.AckExplicitPolicy})
		if err != nil {
			t.Fatal(err)
		}
		if _, err := js.Publish(ctx, name+".b", nil); err != nil {
			t.Fatal(err)
		}
		for i := 0; i < 50; i++ {
			if _, err := js.Publish(ctx, name+".a", nil); err != nil {
				t.Fatal(err)
			}
		}
		for _, c := range []struct {
			consumer jetstream.Consumer
			want     uint64
		}{{all, tc.all}, {some, tc.some}} {
			info, err := c.consumer.Info(ctx)
			if err != nil {
				t.Fatal(err)
			}
			if info.NumPending != c.want {
				t.Errorf("%s: consumer %s has %d pending, want %d", tc.what, info.Name, info.NumPending, c.want)
			}
			batch, err := c.consumer.FetchNoWait(100)
			if err != nil {
				t.Fatal(err)
			}
			last := uint64(99)
			for m := range batch.Messages() {
				meta, _ := m.Metadata()
				last = meta.NumPending
			}
			if last != 0 {
				t.Errorf("%s: %d pending after the last message of %s", tc.what, last, info.Name)
			}
		}
	}
}

// What the payload of an ack means, and an ack after the last delivery.
func TestJSParity_AckPayloads(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PAP")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, Retention: jetstream.WorkQueuePolicy})
	c, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy, AckWait: 30 * time.Second})
	if err != nil {
		t.Fatal(err)
	}
	for _, data := range []string{"1", "2"} {
		if _, err := js.Publish(ctx, name, []byte(data)); err != nil {
			t.Fatal(err)
		}
	}
	m, err := c.Next(jetstream.FetchMaxWait(2 * time.Second))
	if err != nil {
		t.Fatal(err)
	}
	ackPending := func() int {
		info, err := c.Info(ctx)
		if err != nil {
			t.Fatal(err)
		}
		return info.NumAckPending
	}
	for _, payload := range []string{"+ACKX", "bogus", `-NAK{"delay":20000000000}`, "-NAK 20s"} {
		if err := nc.Publish(m.Reply(), []byte(payload)); err != nil {
			t.Fatal(err)
		}
		nc.Flush()
		if n := ackPending(); n != 1 {
			t.Errorf("after %q: %d messages wait for an ack, want 1", payload, n)
		}
	}
	// The next message comes to where the reply would go.
	next, err := nc.Request(m.Reply(), []byte("+NXT"), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if string(next.Data) != "2" {
		t.Errorf("+NXT was answered with %q, want the second message", next.Data)
	}
	waitFor(t, "the first message to go", func() bool { return streamState(t, s).Msgs == 1 })
	if err := next.Respond(nil); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "the second message to go", func() bool { return streamState(t, s).Msgs == 0 })

	if err := s.DeleteConsumer(ctx, "c"); err != nil {
		t.Fatal(err)
	}
	c, err = s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "once", AckPolicy: jetstream.AckExplicitPolicy, AckWait: 300 * time.Millisecond, MaxDeliver: 1})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := js.Publish(ctx, name, []byte("3")); err != nil {
		t.Fatal(err)
	}
	m, err = c.Next(jetstream.FetchMaxWait(2 * time.Second))
	if err != nil {
		t.Fatal(err)
	}
	time.Sleep(600 * time.Millisecond)
	if _, err := c.Next(jetstream.FetchMaxWait(time.Second)); err == nil {
		t.Error("delivered more often than max_deliver")
	}
	if err := m.Ack(); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "a message acknowledged late to go", func() bool { return streamState(t, s).Msgs == 0 })
}

// What nats.go's older API sends for Fetch(n): it ends with the messages.
func TestJSParity_NoWaitWithExpiry(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PNW")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}})
	if _, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{Durable: "c", AckPolicy: jetstream.AckExplicitPolicy}); err != nil {
		t.Fatal(err)
	}
	if _, err := js.Publish(ctx, name, []byte("x")); err != nil {
		t.Fatal(err)
	}
	inbox := nats.NewInbox()
	sub, err := nc.SubscribeSync(inbox)
	if err != nil {
		t.Fatal(err)
	}
	request := `{"batch":10,"no_wait":true,"expires":8000000000}`
	if err := nc.PublishRequest("$JS.API.CONSUMER.MSG.NEXT."+name+".c", inbox, []byte(request)); err != nil {
		t.Fatal(err)
	}
	if m, err := sub.NextMsg(2 * time.Second); err != nil || string(m.Data) != "x" {
		t.Fatalf("the message: %v %v", m, err)
	}
	m, err := sub.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatalf("the request did not end with the messages: %v", err)
	}
	// 408 up to 2.12, 404 later
	if status := m.Header.Get("Status"); status != "408" && status != "404" {
		t.Errorf("status %q", status)
	}
}

// A stream that records requests must not answer them.
func TestJSParity_NoAckStream(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("PNA")
	s := createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name}, NoAck: true})
	if m, err := nc.Request(name, []byte("x"), 500*time.Millisecond); err == nil {
		t.Errorf("a reply from a stream without acks: %q", m.Data)
	}
	waitMsgs(t, s, 1, "without an ack")
	_, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: uniq("PNB"), Subjects: []string{">"}})
	expectErrCode(t, "a stream of everything with acks", err, 10052)
}

// Subjects that overlap although neither covers the other, and a sequence
// expected on other subjects than the one published to.
func TestJSParity_OverlapAndExpectedSequence(t *testing.T) {
	requireTier(t, "js-parity")
	nc := connectNATS(t)
	js, ctx := newJS(t, nc)
	name := uniq("POE")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: name, Subjects: []string{name + ".*.c"}})
	_, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: name + "2", Subjects: []string{name + ".b.*"}})
	expectErrCode(t, "overlapping subjects", err, 10065)

	other := uniq("PES")
	createStream(t, js, ctx, jetstream.StreamConfig{Name: other, Subjects: []string{other + ".>"}})
	for _, subject := range []string{".a.1", ".b"} {
		if _, err := js.Publish(ctx, other+subject, nil); err != nil {
			t.Fatal(err)
		}
	}
	publish := func(seq string) error {
		m := nats.NewMsg(other + ".b")
		m.Header.Set("Nats-Expected-Last-Subject-Sequence", seq)
		m.Header.Set("Nats-Expected-Last-Subject-Sequence-Subject", other+".a.*")
		_, err := js.PublishMsg(ctx, m)
		return err
	}
	expectErrCode(t, "the last sequence of another subject", publish("2"), 10071)
	if err := publish("1"); err != nil {
		t.Errorf("the expected sequence: %v", err)
	}
}
