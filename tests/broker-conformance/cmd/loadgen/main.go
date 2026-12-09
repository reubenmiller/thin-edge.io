// loadgen puts a broker into a known state so its footprint can be measured.
//
//	loadgen -mode nats-conns -url nats://127.0.0.1:4222 -n 500 -subs 5
//	loadgen -mode mqtt-conns -url tcp://127.0.0.1:1883 -n 500 -subs 5
//	loadgen -mode js-fill    -url nats://... -n 100000 -size 128
//	loadgen -mode throughput -url nats://... -n 200000 -size 128
//	loadgen -mode throughput -url tcp://...  -n 50000  -size 128   (MQTT QoS 0)
//	loadgen -mode throughput -url tcp://...  -n 50000 -qos 1 -persistent -capture nats://...
//	  (MQTT QoS 1 to a persistent session, with a stream storing the topic)
//
// The conns modes print READY once every client is connected and subscribed,
// then hold the connections until stdin closes or the process is signalled.
// js-fill and throughput print one JSON object with results, then exit.
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

func main() {
	mode := flag.String("mode", "", "nats-conns | mqtt-conns | js-fill | throughput")
	url := flag.String("url", "", "broker URL (nats://host:port or tcp://host:port for MQTT)")
	n := flag.Int("n", 100, "connections (conns modes) or messages")
	subs := flag.Int("subs", 1, "subscriptions per connection")
	size := flag.Int("size", 128, "payload size in bytes")
	stream := flag.String("stream", "FILL", "stream name for js-fill")
	qos := flag.Int("qos", 0, "MQTT throughput: QoS to publish and subscribe with")
	persistent := flag.Bool("persistent", false, "MQTT throughput: the subscriber keeps a persistent session (clean session off)")
	capture := flag.String("capture", "", "MQTT throughput: NATS URL; a stream on that server stores the topic")
	retain := flag.Bool("retain", false, "MQTT throughput: publish retained messages")
	flag.Parse()

	var err error
	switch *mode {
	case "nats-conns":
		err = natsConns(*url, *n, *subs)
	case "mqtt-conns":
		err = mqttConns(*url, *n, *subs)
	case "js-fill":
		err = jsFill(*url, *stream, *n, *size)
	case "throughput":
		if strings.HasPrefix(*url, "nats://") {
			err = natsThroughput(*url, *n, *size)
		} else {
			err = mqttThroughput(*url, *n, *size, byte(*qos), *persistent, *capture, *retain)
		}
	default:
		err = fmt.Errorf("unknown -mode %q", *mode)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "loadgen:", err)
		os.Exit(1)
	}
}

func hold() {
	fmt.Println("READY")
	_, _ = io.Copy(io.Discard, os.Stdin)
}

func natsConns(url string, n, subs int) error {
	conns := make([]*nats.Conn, 0, n)
	for i := 0; i < n; i++ {
		nc, err := nats.Connect(url, nats.Name(fmt.Sprintf("load-%d", i)))
		if err != nil {
			return fmt.Errorf("conn %d: %w", i, err)
		}
		for s := 0; s < subs; s++ {
			if _, err := nc.Subscribe(fmt.Sprintf("load.%d.%d.>", i, s), func(*nats.Msg) {}); err != nil {
				return err
			}
		}
		conns = append(conns, nc)
	}
	for _, nc := range conns {
		if err := nc.Flush(); err != nil {
			return err
		}
	}
	hold()
	return nil
}

func mqttConns(url string, n, subs int) error {
	for i := 0; i < n; i++ {
		o := mqtt.NewClientOptions().AddBroker(url).SetClientID(fmt.Sprintf("load-%d", i)).
			SetProtocolVersion(4).SetAutoReconnect(false).SetKeepAlive(5 * time.Minute)
		c := mqtt.NewClient(o)
		if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
			return fmt.Errorf("conn %d: %v", i, t.Error())
		}
		for s := 0; s < subs; s++ {
			if t := c.Subscribe(fmt.Sprintf("load/%d/%d/#", i, s), 0, nil); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
				return fmt.Errorf("sub %d: %v", i, t.Error())
			}
		}
	}
	hold()
	return nil
}

func emit(v any) {
	_ = json.NewEncoder(os.Stdout).Encode(v)
}

func jsFill(url, stream string, n, size int) error {
	nc, err := nats.Connect(url)
	if err != nil {
		return err
	}
	defer nc.Close()
	js, _ := jetstream.New(nc, jetstream.WithPublishAsyncMaxPending(1024))
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute)
	defer cancel()
	_ = js.DeleteStream(ctx, stream)
	if _, err := js.CreateStream(ctx, jetstream.StreamConfig{
		Name: stream, Subjects: []string{"fill.>"}, Storage: jetstream.FileStorage,
	}); err != nil {
		return err
	}
	payload := make([]byte, size)
	start := time.Now()
	for i := 0; i < n; i++ {
		// A generous stall wait so a slow fsync (sync_interval: always) or a
		// profiler pausing the broker reports a rate instead of failing.
		if _, err := js.PublishAsync(fmt.Sprintf("fill.dev%d.temp", i%100), payload, jetstream.WithStallWait(5*time.Second)); err != nil {
			return err
		}
	}
	select {
	case <-js.PublishAsyncComplete():
	case <-ctx.Done():
		return ctx.Err()
	}
	pubDur := time.Since(start)

	// Replay everything from the start, as a reconnecting consumer would.
	s, _ := js.Stream(ctx, stream)
	c, err := s.OrderedConsumer(ctx, jetstream.OrderedConsumerConfig{})
	if err != nil {
		return err
	}
	start = time.Now()
	got := 0
	for got < n {
		b, err := c.FetchNoWait(1000)
		if err != nil {
			return err
		}
		for range b.Messages() {
			got++
		}
		if b.Error() != nil {
			return b.Error()
		}
	}
	emit(map[string]any{
		"mode": "js-fill", "msgs": n, "size": size,
		"publish_msgs_per_sec": float64(n) / pubDur.Seconds(),
		"replay_msgs_per_sec":  float64(n) / time.Since(start).Seconds(),
	})
	return nil
}

func natsThroughput(url string, n, size int) error {
	sub, err := nats.Connect(url)
	if err != nil {
		return err
	}
	defer sub.Close()
	pub, err := nats.Connect(url)
	if err != nil {
		return err
	}
	defer pub.Close()
	var got atomic.Int64
	done := make(chan struct{})
	sub.Subscribe("tp.x", func(*nats.Msg) {
		if got.Add(1) == int64(n) {
			close(done)
		}
	})
	sub.Flush()
	payload := make([]byte, size)
	start := time.Now()
	for i := 0; i < n; i++ {
		pub.Publish("tp.x", payload)
	}
	pub.Flush()
	select {
	case <-done:
	case <-time.After(60 * time.Second):
	}
	d := time.Since(start)
	emit(map[string]any{"mode": "throughput", "proto": "nats", "sent": n, "received": got.Load(), "size": size, "msgs_per_sec": float64(got.Load()) / d.Seconds()})
	return nil
}

func mqttThroughput(url string, n, size int, qos byte, persistent bool, capture string, retain bool) error {
	if capture != "" {
		nc, err := nats.Connect(capture)
		if err != nil {
			return err
		}
		defer nc.Close()
		js, err := jetstream.New(nc)
		if err != nil {
			return err
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		_ = js.DeleteStream(ctx, "TP")
		if _, err := js.CreateStream(ctx, jetstream.StreamConfig{Name: "TP", Subjects: []string{"tp.x"}}); err != nil {
			return fmt.Errorf("create stream: %w", err)
		}
		defer js.DeleteStream(context.Background(), "TP")
	}
	mk := func(id string) (mqtt.Client, error) {
		o := mqtt.NewClientOptions().AddBroker(url).SetClientID(id).SetProtocolVersion(4).SetAutoReconnect(false)
		if id == "tp-sub" && persistent {
			o.SetCleanSession(false)
		}
		c := mqtt.NewClient(o)
		t := c.Connect()
		if !t.WaitTimeout(10*time.Second) || t.Error() != nil {
			return nil, fmt.Errorf("connect: %v", t.Error())
		}
		return c, nil
	}
	sub, err := mk("tp-sub")
	if err != nil {
		return err
	}
	pub, err := mk("tp-pub")
	if err != nil {
		return err
	}
	var got atomic.Int64
	var once sync.Once
	done := make(chan struct{})
	sub.Subscribe("tp/x", qos, func(mqtt.Client, mqtt.Message) {
		if got.Add(1) == int64(n) {
			once.Do(func() { close(done) })
		}
	}).Wait()
	payload := make([]byte, size)
	start := time.Now()
	var last mqtt.Token
	for i := 0; i < n; i++ {
		last = pub.Publish("tp/x", qos, retain, payload)
	}
	// PUBACKs come in order, so the last one means every publish was acknowledged.
	last.WaitTimeout(60 * time.Second)
	acked := time.Since(start)
	select {
	case <-done:
	case <-time.After(60 * time.Second):
	}
	d := time.Since(start)
	sub.Disconnect(100)
	if retain {
		pub.Publish("tp/x", 1, true, "").WaitTimeout(10 * time.Second)
	}
	if persistent {
		// Leave no session behind
		c := mqtt.NewClient(mqtt.NewClientOptions().AddBroker(url).SetClientID("tp-sub").SetCleanSession(true))
		if t := c.Connect(); t.WaitTimeout(10*time.Second) && t.Error() == nil {
			c.Disconnect(100)
		}
	}
	emit(map[string]any{"mode": "throughput", "proto": "mqtt", "qos": qos, "persistent": persistent, "captured": capture != "", "sent": n, "received": got.Load(), "size": size,
		"msgs_per_sec": float64(got.Load()) / d.Seconds(), "acked_per_sec": float64(n) / acked.Seconds()})
	return nil
}
