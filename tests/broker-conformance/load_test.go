package conformance

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"net"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "load",
		Prefix:      "TestLoad_",
		Kinds:       NATSKinds,
		Description: "nothing is lost or reordered at full speed: fast and many publishers, mixed message sizes, long replays",
	})
}

// subscribeAll subscribes without a client-side pending limit, so that only
// the broker could lose messages, and records asynchronous errors such as
// a slow consumer disconnect.
func subscribeAll(t *testing.T, subject string, handler nats.MsgHandler) (*nats.Conn, *atomic.Value) {
	t.Helper()
	var asyncErr atomic.Value
	nc, err := nats.Connect(broker.NATSURL(), nats.MaxReconnects(0),
		nats.ErrorHandler(func(_ *nats.Conn, _ *nats.Subscription, err error) { asyncErr.Store(err) }),
		nats.DisconnectErrHandler(func(_ *nats.Conn, err error) {
			if err != nil {
				asyncErr.Store(err)
			}
		}))
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	t.Cleanup(nc.Close)
	sub, err := nc.Subscribe(subject, handler)
	if err != nil {
		t.Fatal(err)
	}
	if err := sub.SetPendingLimits(-1, -1); err != nil {
		t.Fatal(err)
	}
	if err := nc.Flush(); err != nil {
		t.Fatal(err)
	}
	return nc, &asyncErr
}

func waitDone(t *testing.T, done <-chan struct{}, timeout time.Duration, progress func() string) {
	t.Helper()
	select {
	case <-done:
	case <-time.After(timeout):
		t.Fatalf("timed out: %s", progress())
	}
}

// A publisher that never waits must not make the broker drop messages for
// a subscriber that keeps reading, nor reorder them: nats-server slows the
// publisher down instead.
func TestLoad_FastPublisherLosesNothing(t *testing.T) {
	requireTier(t, "load")
	const n = 300_000
	subject := uniq("load.fast.")
	var got atomic.Int64
	var outOfOrder atomic.Int64
	done := make(chan struct{})
	_, asyncErr := subscribeAll(t, subject, func(m *nats.Msg) {
		i := got.Add(1)
		if binary.BigEndian.Uint64(m.Data) != uint64(i) {
			outOfOrder.Add(1)
		}
		if i == n {
			close(done)
		}
	})
	pub := connectNATS(t)
	payload := make([]byte, 128)
	for i := 1; i <= n; i++ {
		binary.BigEndian.PutUint64(payload, uint64(i))
		if err := pub.Publish(subject, payload); err != nil {
			t.Fatalf("publish %d: %v", i, err)
		}
	}
	if err := pub.FlushTimeout(time.Minute); err != nil {
		t.Fatal(err)
	}
	waitDone(t, done, time.Minute, func() string {
		return fmt.Sprintf("received %d of %d messages (subscriber error: %v)", got.Load(), n, asyncErr.Load())
	})
	if o := outOfOrder.Load(); o > 0 {
		t.Errorf("%d messages arrived out of order", o)
	}
	if err := asyncErr.Load(); err != nil {
		t.Errorf("subscriber got an error: %v", err)
	}
}

// Many publishers into one subscriber (fan-in): every message arrives, and
// each publisher's messages in the order it sent them.
func TestLoad_FanInKeepsEachPublishersOrder(t *testing.T) {
	requireTier(t, "load")
	const publishers, each = 8, 25_000
	subject := uniq("load.fanin.")
	var mu sync.Mutex
	next := make([]uint64, publishers)
	var got, outOfOrder atomic.Int64
	done := make(chan struct{})
	_, asyncErr := subscribeAll(t, subject, func(m *nats.Msg) {
		p, seq := binary.BigEndian.Uint64(m.Data), binary.BigEndian.Uint64(m.Data[8:])
		mu.Lock()
		if seq != next[p] {
			outOfOrder.Add(1)
		}
		next[p] = seq + 1
		mu.Unlock()
		if got.Add(1) == publishers*each {
			close(done)
		}
	})
	var wg sync.WaitGroup
	errs := make(chan error, publishers)
	for p := 0; p < publishers; p++ {
		nc := connectNATS(t)
		wg.Add(1)
		go func(p int) {
			defer wg.Done()
			payload := make([]byte, 64)
			binary.BigEndian.PutUint64(payload, uint64(p))
			for i := 0; i < each; i++ {
				binary.BigEndian.PutUint64(payload[8:], uint64(i))
				if err := nc.Publish(subject, payload); err != nil {
					errs <- err
					return
				}
			}
			errs <- nc.FlushTimeout(time.Minute)
		}(p)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatal(err)
		}
	}
	waitDone(t, done, time.Minute, func() string {
		return fmt.Sprintf("received %d of %d messages (subscriber error: %v)", got.Load(), publishers*each, asyncErr.Load())
	})
	if o := outOfOrder.Load(); o > 0 {
		t.Errorf("%d messages arrived out of their publisher's order", o)
	}
}

// Messages of every size from 0 bytes to well beyond one read of the
// broker, mixed with headers and reply subjects, arrive intact: the broker
// reads them in batches that end anywhere, including inside a message.
func TestLoad_MixedSizesArriveIntact(t *testing.T) {
	requireTier(t, "load")
	sizes := []int{0, 1, 2, 7, 100, 255, 256, 511, 512, 513, 1000, 4095, 4096, 4097, 16 * 1024, 32*1024 + 3, 64*1024 - 1, 64 * 1024, 64*1024 + 1, 100_000, 300_000}
	const rounds = 30
	subject := uniq("load.sizes.")
	type rec struct {
		data    []byte
		reply   string
		headers nats.Header
	}
	ch := make(chan rec, len(sizes)*rounds)
	_, asyncErr := subscribeAll(t, subject, func(m *nats.Msg) {
		ch <- rec{data: append([]byte(nil), m.Data...), reply: m.Reply, headers: m.Header}
	})
	pub := connectNATS(t)
	expect := func(r, i int) (payload []byte, reply string, withHeaders bool) {
		payload = bytes.Repeat([]byte{byte(r*31 + i)}, sizes[i])
		if len(payload) > 3 {
			copy(payload, fmt.Sprintf("%03d", i))
		}
		return payload, fmt.Sprintf("reply.%d.%d", r, i), (r+i)%3 == 0
	}
	for r := 0; r < rounds; r++ {
		for i := range sizes {
			payload, reply, withHeaders := expect(r, i)
			m := &nats.Msg{Subject: subject, Data: payload}
			if (r+i)%2 == 0 {
				m.Reply = reply
			}
			if withHeaders {
				m.Header = nats.Header{"Round": []string{fmt.Sprint(r)}}
			}
			if err := pub.PublishMsg(m); err != nil {
				t.Fatalf("publish round %d size %d: %v", r, sizes[i], err)
			}
		}
	}
	if err := pub.FlushTimeout(time.Minute); err != nil {
		t.Fatal(err)
	}
	for r := 0; r < rounds; r++ {
		for i := range sizes {
			var got rec
			select {
			case got = <-ch:
			case <-time.After(30 * time.Second):
				t.Fatalf("round %d: message of %d bytes did not arrive (subscriber error: %v)", r, sizes[i], asyncErr.Load())
			}
			payload, reply, withHeaders := expect(r, i)
			if !bytes.Equal(got.data, payload) {
				t.Fatalf("round %d: message of %d bytes arrived as %d bytes, or with other content", r, sizes[i], len(got.data))
			}
			if (r+i)%2 == 0 && got.reply != reply {
				t.Errorf("round %d size %d: reply %q, want %q", r, sizes[i], got.reply, reply)
			}
			if withHeaders && got.headers.Get("Round") != fmt.Sprint(r) {
				t.Errorf("round %d size %d: headers %v", r, sizes[i], got.headers)
			}
		}
	}
}

// A long replay through a pull consumer hands out every message once and
// in order, also while other clients subscribe and unsubscribe meanwhile.
func TestLoad_ReplayDeliversEveryMessageInOrder(t *testing.T) {
	requireTier(t, "load")
	const n = 20_000
	nc := connectNATS(t)
	js, err := jetstream.New(nc, jetstream.WithPublishAsyncMaxPending(512))
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	name := uniq("LOADREPLAY")
	prefix := uniq("loadreplay.")
	s, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: name, Subjects: []string{prefix + ".>"}})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = js.DeleteStream(context.Background(), name) })
	for i := 0; i < n; i++ {
		if _, err := js.PublishAsync(fmt.Sprintf("%s.dev%d", prefix, i%7), []byte(fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
	select {
	case <-js.PublishAsyncComplete():
	case <-ctx.Done():
		t.Fatal("publish acks did not arrive")
	}

	// Subscriptions coming and going while the consumer delivers
	churn := connectNATS(t)
	stop := make(chan struct{})
	var churned sync.WaitGroup
	churned.Add(1)
	go func() {
		defer churned.Done()
		for i := 0; ; i++ {
			select {
			case <-stop:
				return
			default:
			}
			if sub, err := churn.SubscribeSync(fmt.Sprintf("churn.%d", i)); err == nil {
				_ = sub.Unsubscribe()
			}
		}
	}()
	defer func() { close(stop); churned.Wait() }()

	c, err := s.CreateConsumer(ctx, jetstream.ConsumerConfig{AckPolicy: jetstream.AckAllPolicy})
	if err != nil {
		t.Fatal(err)
	}
	want := 0
	for want < n {
		batch, err := c.Fetch(1000, jetstream.FetchMaxWait(5*time.Second))
		if err != nil {
			t.Fatal(err)
		}
		var last jetstream.Msg
		count := 0
		for m := range batch.Messages() {
			if string(m.Data()) != fmt.Sprint(want) {
				t.Fatalf("message %d is %q", want, m.Data())
			}
			want++
			count++
			last = m
		}
		if err := batch.Error(); err != nil {
			t.Fatal(err)
		}
		if count == 0 {
			t.Fatalf("replay stopped after %d of %d messages", want, n)
		}
		if err := last.Ack(); err != nil {
			t.Fatal(err)
		}
	}
	info, err := c.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if info.NumPending != 0 || info.Delivered.Consumer != n {
		t.Errorf("after the replay: %d pending, %d delivered; want 0 and %d", info.NumPending, info.Delivered.Consumer, n)
	}
}

// slowSubscribers connects k NATS subscribers to subject that read nothing
// after subscribing, so their queues in the broker fill up.
func slowSubscribers(t *testing.T, subject string, k int) {
	t.Helper()
	addr := strings.TrimPrefix(broker.NATSURL(), "nats://")
	for i := 0; i < k; i++ {
		conn, err := net.Dial("tcp", addr)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		r := bufio.NewReader(conn)
		if _, err := r.ReadString('\n'); err != nil {
			t.Fatalf("read INFO: %v", err)
		}
		if _, err := fmt.Fprintf(conn, "CONNECT {\"verbose\":false,\"pedantic\":false}\r\nSUB %s 1\r\nPING\r\n", subject); err != nil {
			t.Fatal(err)
		}
		if line, err := r.ReadString('\n'); err != nil || line != "PONG\r\n" {
			t.Fatalf("want PONG, got %q (%v)", line, err)
		}
	}
}

// slowLimit is far more than publishing takes, and far less than 10 ms per
// read for each of the slow subscribers
const slowLimit = 5 * time.Second

// Subscribers that fall behind may slow a publisher down only briefly per
// read, all of them together: nats-server stops stalling a producer once
// its stalls in one read add up to 10 ms. Twenty subscribers that never
// read must not make the publisher wait 10 ms for each of them.
func TestLoad_ManySlowSubscribersDoNotThrottleAPublisher(t *testing.T) {
	requireTier(t, "load")
	const slow = 20
	const n = 50_000
	subject := uniq("load.slow.")
	slowSubscribers(t, subject, slow)

	pub := connectNATS(t)
	payload := make([]byte, 64)
	started := time.Now()
	for i := 0; i < n; i++ {
		if err := pub.Publish(subject, payload); err != nil {
			t.Fatalf("publish %d: %v", i, err)
		}
	}
	if err := pub.FlushTimeout(time.Minute); err != nil {
		t.Fatal(err)
	}
	elapsed := time.Since(started)
	t.Logf("published %d messages to %d slow subscribers in %v", n, slow, elapsed)
	if elapsed > slowLimit {
		t.Errorf("the publisher took %v: slow subscribers throttled it", elapsed)
	}
}

// The same for an MQTT publisher, such as thin-edge's mapper or agent,
// whose messages reach slow NATS subscribers
func TestLoad_ManySlowSubscribersDoNotThrottleAnMQTTPublisher(t *testing.T) {
	requireTier(t, "load")
	const slow = 20
	const n = 50_000
	subject := uniq("load.slow.mqtt.")
	slowSubscribers(t, subject, slow)

	pub := connectMQTT(t, uniq("slow-pub-"))
	topic := strings.ReplaceAll(subject, ".", "/")
	payload := make([]byte, 64)
	started := time.Now()
	for i := 0; i < n; i++ {
		pub.Publish(topic, 0, false, payload)
	}
	// Acknowledged once the broker has read everything before it
	tok := pub.Publish(topic, 1, false, payload)
	if !tok.WaitTimeout(time.Minute) || tok.Error() != nil {
		t.Fatalf("QoS 1 publish: %v", tok.Error())
	}
	elapsed := time.Since(started)
	t.Logf("published %d messages to %d slow subscribers in %v", n, slow, elapsed)
	if elapsed > slowLimit {
		t.Errorf("the publisher took %v: slow subscribers throttled it", elapsed)
	}
}

// A subscriber that stops reading altogether is disconnected as a slow
// consumer once a write to it has blocked for nats-server's write deadline
// (10 s), even though its pending messages are far below the limit, so it
// cannot hold its connection (and slow publishers down) until TCP gives up.
func TestLoad_ASubscriberThatStopsReadingIsDisconnected(t *testing.T) {
	requireTier(t, "load")
	const n = 20_000
	subject := uniq("load.stuck.")
	conn, err := net.Dial("tcp", strings.TrimPrefix(broker.NATSURL(), "nats://"))
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	r := bufio.NewReader(conn)
	if _, err := r.ReadString('\n'); err != nil {
		t.Fatalf("read INFO: %v", err)
	}
	if _, err := fmt.Fprintf(conn, "CONNECT {\"verbose\":false,\"pedantic\":false}\r\nSUB %s 1\r\nPING\r\n", subject); err != nil {
		t.Fatal(err)
	}
	if line, err := r.ReadString('\n'); err != nil || line != "PONG\r\n" {
		t.Fatalf("want PONG, got %q (%v)", line, err)
	}

	// 20 MB: far more than the sockets buffer, far less than the 64 MB
	// (or 65,536 messages) after which the subscriber is cut off at once
	started := time.Now()
	pub := connectNATS(t)
	payload := make([]byte, 1024)
	for i := 0; i < n; i++ {
		if err := pub.Publish(subject, payload); err != nil {
			t.Fatalf("publish %d: %v", i, err)
		}
	}
	if err := pub.FlushTimeout(time.Minute); err != nil {
		t.Fatal(err)
	}

	// Reading now would let the broker write again
	time.Sleep(time.Until(started.Add(13 * time.Second)))
	// Drain what the sockets hold: a closed connection ends in EOF (or a
	// reset), an open one goes quiet
	buf := make([]byte, 64*1024)
	for {
		conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		if _, err := r.Read(buf); err != nil {
			var ne net.Error
			if errors.As(err, &ne) && ne.Timeout() {
				t.Fatalf("the subscriber was not disconnected %v after it stopped reading", time.Since(started).Round(time.Second))
			}
			break
		}
	}
	// The publisher is unaffected
	if err := pub.Flush(); err != nil {
		t.Fatalf("publisher: %v", err)
	}
}
