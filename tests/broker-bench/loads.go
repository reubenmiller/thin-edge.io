package main

import (
	"context"
	"fmt"
	"sync"
	"sync/atomic"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

// holdNATS connects n clients with subs subscriptions each and returns a
// function that disconnects them.
func holdNATS(url string, n, subs int) (func(), error) {
	conns := make([]*nats.Conn, 0, n)
	closeAll := func() {
		for _, nc := range conns {
			nc.Close()
		}
	}
	for i := 0; i < n; i++ {
		nc, err := nats.Connect(url, nats.Name(fmt.Sprintf("bench-%d", i)))
		if err != nil {
			closeAll()
			return nil, fmt.Errorf("connection %d: %w", i, err)
		}
		conns = append(conns, nc)
		for s := 0; s < subs; s++ {
			if _, err := nc.Subscribe(fmt.Sprintf("bench.%d.%d.>", i, s), func(*nats.Msg) {}); err != nil {
				closeAll()
				return nil, err
			}
		}
	}
	for _, nc := range conns {
		if err := nc.Flush(); err != nil {
			closeAll()
			return nil, err
		}
	}
	return closeAll, nil
}

// holdMQTT connects n MQTT clients (clean sessions) with subs subscriptions each
func holdMQTT(url string, n, subs int) (func(), error) {
	clients := make([]mqtt.Client, 0, n)
	closeAll := func() {
		for _, c := range clients {
			c.Disconnect(0)
		}
	}
	for i := 0; i < n; i++ {
		o := mqtt.NewClientOptions().AddBroker(url).SetClientID(fmt.Sprintf("bench-%d", i)).
			SetProtocolVersion(4).SetAutoReconnect(false).SetKeepAlive(5 * time.Minute)
		c := mqtt.NewClient(o)
		if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
			closeAll()
			return nil, fmt.Errorf("connection %d: %v", i, t.Error())
		}
		clients = append(clients, c)
		for s := 0; s < subs; s++ {
			if t := c.Subscribe(fmt.Sprintf("bench/%d/%d/#", i, s), 0, nil); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
				closeAll()
				return nil, fmt.Errorf("subscription %d: %v", i, t.Error())
			}
		}
	}
	return closeAll, nil
}

// natsPubSub publishes n messages from one connection to subscribers
// connections, each subscribed to the subject, and returns the rate at which
// the messages were received (all subscribers together). With no
// subscribers it returns the publish rate once the broker has read every
// message (a PING round trip after the last publish).
func natsPubSub(url string, n, size, subscribers int) (float64, error) {
	var got atomic.Int64
	want := int64(n * subscribers)
	done := make(chan struct{})
	var once sync.Once
	for i := 0; i < subscribers; i++ {
		sub, err := nats.Connect(url)
		if err != nil {
			return 0, err
		}
		defer sub.Close()
		s, err := sub.Subscribe("bench.pubsub", func(*nats.Msg) {
			if got.Add(1) == want {
				once.Do(func() { close(done) })
			}
		})
		if err != nil {
			return 0, err
		}
		// Never drop: the broker's speed is measured, not the client's buffer
		_ = s.SetPendingLimits(-1, -1)
		if err := sub.Flush(); err != nil {
			return 0, err
		}
	}
	pub, err := nats.Connect(url)
	if err != nil {
		return 0, err
	}
	defer pub.Close()
	payload := make([]byte, size)
	start := time.Now()
	for i := 0; i < n; i++ {
		if err := pub.Publish("bench.pubsub", payload); err != nil {
			return 0, err
		}
	}
	if err := pub.FlushTimeout(time.Minute); err != nil {
		return 0, err
	}
	if subscribers == 0 {
		return float64(n) / time.Since(start).Seconds(), nil
	}
	select {
	case <-done:
	case <-time.After(2 * time.Minute):
		return 0, fmt.Errorf("received %d of %d messages", got.Load(), want)
	}
	return float64(want) / time.Since(start).Seconds(), nil
}

// natsRequestReply measures request/reply round trips per second
func natsRequestReply(url string, n int) (float64, error) {
	svc, err := nats.Connect(url)
	if err != nil {
		return 0, err
	}
	defer svc.Close()
	if _, err := svc.Subscribe("bench.service", func(m *nats.Msg) { _ = m.Respond(m.Data) }); err != nil {
		return 0, err
	}
	if err := svc.Flush(); err != nil {
		return 0, err
	}
	nc, err := nats.Connect(url)
	if err != nil {
		return 0, err
	}
	defer nc.Close()
	payload := make([]byte, 16)
	start := time.Now()
	for i := 0; i < n; i++ {
		if _, err := nc.Request("bench.service", payload, 5*time.Second); err != nil {
			return 0, err
		}
	}
	return float64(n) / time.Since(start).Seconds(), nil
}

// jsPublishReplay publishes n messages to a file stream (asynchronously,
// up to 1,024 unacknowledged), then reads them all back with an ordered
// consumer, as `tedge nats replay` and a reconnecting reader do.
func jsPublishReplay(url string, n, size int) (pub, replay float64, err error) {
	nc, err := nats.Connect(url)
	if err != nil {
		return 0, 0, err
	}
	defer nc.Close()
	js, err := jetstream.New(nc, jetstream.WithPublishAsyncMaxPending(1024))
	if err != nil {
		return 0, 0, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute)
	defer cancel()
	_ = js.DeleteStream(ctx, "BENCH")
	s, err := js.CreateStream(ctx, jetstream.StreamConfig{
		Name: "BENCH", Subjects: []string{"bench.js.>"}, Storage: jetstream.FileStorage,
	})
	if err != nil {
		return 0, 0, err
	}
	defer func() { _ = js.DeleteStream(context.Background(), "BENCH") }()
	payload := make([]byte, size)
	start := time.Now()
	for i := 0; i < n; i++ {
		if _, err := js.PublishAsync(fmt.Sprintf("bench.js.dev%d.temp", i%100), payload, jetstream.WithStallWait(10*time.Second)); err != nil {
			return 0, 0, err
		}
	}
	select {
	case <-js.PublishAsyncComplete():
	case <-ctx.Done():
		return 0, 0, ctx.Err()
	}
	pub = float64(n) / time.Since(start).Seconds()

	c, err := s.OrderedConsumer(ctx, jetstream.OrderedConsumerConfig{})
	if err != nil {
		return 0, 0, err
	}
	start = time.Now()
	got := 0
	for got < n {
		batch, err := c.Fetch(1000, jetstream.FetchMaxWait(5*time.Second))
		if err != nil {
			return 0, 0, err
		}
		for range batch.Messages() {
			got++
		}
		if err := batch.Error(); err != nil {
			return 0, 0, err
		}
	}
	return pub, float64(n) / time.Since(start).Seconds(), nil
}

// captureMQTT stores what is published on subject in a stream, until the
// returned function is called. It does nothing without a NATS URL.
func captureMQTT(url, subject string) (func(), error) {
	if url == "" {
		return func() {}, nil
	}
	nc, err := nats.Connect(url)
	if err != nil {
		return nil, err
	}
	js, err := jetstream.New(nc)
	if err != nil {
		nc.Close()
		return nil, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_ = js.DeleteStream(ctx, "BENCHMQTT")
	if _, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: "BENCHMQTT", Subjects: []string{subject}}); err != nil {
		nc.Close()
		return nil, fmt.Errorf("create stream: %w", err)
	}
	return func() {
		_ = js.DeleteStream(context.Background(), "BENCHMQTT")
		nc.Close()
	}, nil
}

// mqttPubSub publishes n messages at qos from one MQTT client to another and
// returns the receive rate. With capture set (a NATS URL), a stream stores
// the topic, so every QoS 1 PUBACK waits for the store.
// It also returns how many messages the broker dropped.
func mqttPubSub(url string, n, size int, qos byte, capture string) (float64, int64, error) {
	release, err := captureMQTT(capture, "bench.mqtt")
	if err != nil {
		return 0, 0, err
	}
	defer release()
	connect := func(id string) (mqtt.Client, error) {
		o := mqtt.NewClientOptions().AddBroker(url).SetClientID(id).SetProtocolVersion(4).
			SetAutoReconnect(false).SetMaxResumePubInFlight(0)
		c := mqtt.NewClient(o)
		if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
			return nil, fmt.Errorf("connect: %v", t.Error())
		}
		return c, nil
	}
	sub, err := connect("bench-sub")
	if err != nil {
		return 0, 0, err
	}
	defer sub.Disconnect(0)
	pub, err := connect("bench-pub")
	if err != nil {
		return 0, 0, err
	}
	defer pub.Disconnect(0)
	var got atomic.Int64
	done := make(chan struct{})
	var once sync.Once
	if t := sub.Subscribe("bench/mqtt", qos, func(mqtt.Client, mqtt.Message) {
		if got.Add(1) == int64(n) {
			once.Do(func() { close(done) })
		}
	}); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		return 0, 0, fmt.Errorf("subscribe: %v", t.Error())
	}
	payload := make([]byte, size)
	start := time.Now()
	var last mqtt.Token
	for i := 0; i < n; i++ {
		last = pub.Publish("bench/mqtt", qos, false, payload)
	}
	last.WaitTimeout(2 * time.Minute)
	// A broker may drop messages for a busy subscriber (mosquitto's
	// max_queued_messages): stop once nothing has arrived for 3 seconds.
	end, seen := time.Now(), got.Load()
	for {
		select {
		case <-done:
			return float64(n) / time.Since(start).Seconds(), 0, nil
		case <-time.After(3 * time.Second):
		}
		if now := got.Load(); now != seen {
			end, seen = time.Now(), now
			continue
		}
		if seen == 0 {
			return 0, 0, fmt.Errorf("received none of %d messages", n)
		}
		return float64(seen) / end.Sub(start).Seconds(), int64(n) - seen, nil
	}
}
