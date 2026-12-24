// powercut writes acknowledged messages to a broker and later checks that
// every acknowledged message survived a power cut. It drives the
// power-cut procedure in ../../powercut.sh; see ../../POWER-CUT.md.
//
//	powercut prepare -nats nats://127.0.0.1:14222 -mqtt tcp://127.0.0.1:11883
//	powercut write   -nats ... -mqtt ... -acked /safe/acked.log -duration 20s
//	powercut verify  -nats ... -mqtt ... -acked /safe/acked.log
//
// write publishes two kinds of message until it is stopped or the duration
// is over, and appends each one to the acked log (fsynced, on a disk that
// is not cut) only after the broker acknowledged it:
//
//	js <n>    a JetStream publish to the PC stream, after its publish ack
//	mqtt <n>  an MQTT QoS 1 publish to a persistent session, after its PUBACK
//
// verify reads the stream and the persistent session and fails if an
// acknowledged message is missing.
package main

import (
	"bufio"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

const (
	stream    = "PC"
	topic     = "pc/q"
	subClient = "powercut-sub"
	pubClient = "powercut-pub"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: powercut prepare|write|verify [flags]")
		os.Exit(2)
	}
	fs := flag.NewFlagSet(os.Args[1], flag.ExitOnError)
	natsURL := fs.String("nats", "", "NATS URL (empty: skip the JetStream check)")
	mqttURL := fs.String("mqtt", "", "MQTT URL (empty: skip the MQTT check)")
	acked := fs.String("acked", "acked.log", "log of acknowledged messages, on a disk that is not cut")
	duration := fs.Duration("duration", time.Minute, "write: how long to publish")
	from := fs.Int("from", 0, "write: number the messages from here on")
	seen := fs.String("seen", "", "verify: a log of the MQTT messages received, for several checks of one acked log")
	_ = fs.Parse(os.Args[2:])

	var err error
	switch os.Args[1] {
	case "prepare":
		err = prepare(*natsURL, *mqttURL)
	case "write":
		err = write(*natsURL, *mqttURL, *acked, *duration, *from)
	case "verify":
		err = verify(*natsURL, *mqttURL, *acked, *seen)
	default:
		err = fmt.Errorf("unknown command %q", os.Args[1])
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "powercut:", err)
		os.Exit(1)
	}
}

// prepare creates the stream and the persistent MQTT session
func prepare(natsURL, mqttURL string) error {
	if natsURL != "" {
		nc, err := nats.Connect(natsURL)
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
		_ = js.DeleteStream(ctx, stream)
		if _, err := js.CreateStream(ctx, jetstream.StreamConfig{
			Name: stream, Subjects: []string{"pc.js"}, Storage: jetstream.FileStorage,
		}); err != nil {
			return fmt.Errorf("create stream: %w", err)
		}
	}
	if mqttURL != "" {
		// Start from an empty session, then leave a persistent one behind
		for _, clean := range []bool{true, false} {
			c, err := mqttConnect(mqttURL, subClient, clean)
			if err != nil {
				return err
			}
			if !clean {
				if t := c.Subscribe(topic, 1, nil); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
					return fmt.Errorf("subscribe: %v", t.Error())
				}
			}
			c.Disconnect(100)
		}
	}
	return nil
}

func write(natsURL, mqttURL, ackedPath string, duration time.Duration, from int) error {
	f, err := os.OpenFile(ackedPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	defer f.Close()
	var mu sync.Mutex
	record := func(kind string, n int) {
		mu.Lock()
		defer mu.Unlock()
		// The acknowledgement is only counted once it is on the safe disk
		fmt.Fprintf(f, "%s %d\n", kind, n)
		_ = f.Sync()
	}
	ctx, cancel := context.WithTimeout(context.Background(), duration)
	defer cancel()
	ctx, stop := signal.NotifyContext(ctx, os.Interrupt, syscall.SIGTERM)
	defer stop()

	var wg sync.WaitGroup
	errs := make(chan error, 2)
	if natsURL != "" {
		wg.Add(1)
		go func() {
			defer wg.Done()
			errs <- writeJetStream(ctx, natsURL, from, record)
		}()
	}
	if mqttURL != "" {
		wg.Add(1)
		go func() {
			defer wg.Done()
			errs <- writeMQTT(ctx, mqttURL, from, record)
		}()
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		// The broker going away is the point of the test
		if err != nil && ctx.Err() == nil {
			fmt.Fprintln(os.Stderr, "powercut: publisher stopped:", err)
		}
	}
	return nil
}

func writeJetStream(ctx context.Context, url string, from int, record func(string, int)) error {
	nc, err := nats.Connect(url, nats.MaxReconnects(0))
	if err != nil {
		return err
	}
	defer nc.Close()
	js, err := jetstream.New(nc)
	if err != nil {
		return err
	}
	for n := from + 1; ctx.Err() == nil; n++ {
		pctx, cancel := context.WithTimeout(ctx, 5*time.Second)
		_, err := js.Publish(pctx, "pc.js", []byte(strconv.Itoa(n)))
		cancel()
		if err != nil {
			return err
		}
		record("js", n)
	}
	return nil
}

func writeMQTT(ctx context.Context, url string, from int, record func(string, int)) error {
	c, err := mqttConnect(url, pubClient, true)
	if err != nil {
		return err
	}
	defer c.Disconnect(0)
	for n := from + 1; ctx.Err() == nil; n++ {
		t := c.Publish(topic, 1, false, strconv.Itoa(n))
		if !t.WaitTimeout(5 * time.Second) {
			return errors.New("no PUBACK within 5s")
		}
		if t.Error() != nil {
			return t.Error()
		}
		record("mqtt", n)
	}
	return nil
}

func verify(natsURL, mqttURL, ackedPath, seenPath string) error {
	acked, err := readAcked(ackedPath)
	if err != nil {
		return err
	}
	missing := 0
	if natsURL != "" {
		got, err := readStream(natsURL)
		if err != nil {
			return err
		}
		missing += report("JetStream", acked["js"], got)
	}
	if mqttURL != "" {
		got, err := readSession(mqttURL, seenPath, len(acked["mqtt"]))
		if err != nil {
			return err
		}
		missing += report("MQTT QoS 1", acked["mqtt"], got)
	}
	if missing > 0 {
		return fmt.Errorf("%d acknowledged messages were lost", missing)
	}
	return nil
}

func report(what string, acked []int, got map[int]bool) int {
	missing := 0
	for _, n := range acked {
		if !got[n] {
			if missing < 10 {
				fmt.Printf("%s: acknowledged message %d is missing\n", what, n)
			}
			missing++
		}
	}
	fmt.Printf("%s: %d acknowledged, %d stored, %d missing\n", what, len(acked), len(got), missing)
	return missing
}

func readAcked(path string) (map[string][]int, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	out := map[string][]int{}
	s := bufio.NewScanner(f)
	for s.Scan() {
		kind, num, ok := strings.Cut(s.Text(), " ")
		n, err := strconv.Atoi(num)
		if !ok || err != nil {
			continue // a line cut short when the writer was stopped
		}
		out[kind] = append(out[kind], n)
	}
	return out, s.Err()
}

func readStream(url string) (map[int]bool, error) {
	nc, err := nats.Connect(url)
	if err != nil {
		return nil, err
	}
	defer nc.Close()
	js, err := jetstream.New(nc)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	s, err := js.Stream(ctx, stream)
	if err != nil {
		return nil, fmt.Errorf("stream %s: %w", stream, err)
	}
	info, err := s.Info(ctx)
	if err != nil {
		return nil, err
	}
	got := map[int]bool{}
	c, err := s.OrderedConsumer(ctx, jetstream.OrderedConsumerConfig{})
	if err != nil {
		return nil, err
	}
	for uint64(len(got)) < info.State.Msgs {
		batch, err := c.Fetch(1000, jetstream.FetchMaxWait(2*time.Second))
		if err != nil {
			return nil, err
		}
		n := 0
		for m := range batch.Messages() {
			v, _ := strconv.Atoi(string(m.Data()))
			got[v] = true
			n++
		}
		if n == 0 {
			break
		}
	}
	return got, nil
}

// readSession resumes the persistent session and collects what it was owed
func readSession(url, seenPath string, want int) (map[int]bool, error) {
	var mu sync.Mutex
	got := map[int]bool{}
	seen := io.Discard
	if seenPath != "" {
		// Received by an earlier check: no longer owed to the session
		earlier, err := readAcked(seenPath)
		if err != nil && !os.IsNotExist(err) {
			return nil, err
		}
		for _, n := range earlier["mqtt"] {
			got[n] = true
		}
		f, err := os.OpenFile(seenPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
		if err != nil {
			return nil, err
		}
		defer f.Close()
		seen = f
	}
	o := mqtt.NewClientOptions().AddBroker(url).SetClientID(subClient).SetCleanSession(false).
		SetProtocolVersion(4).SetAutoReconnect(false).
		SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) {
			v, _ := strconv.Atoi(string(m.Payload()))
			mu.Lock()
			got[v] = true
			fmt.Fprintf(seen, "mqtt %d\n", v)
			mu.Unlock()
		})
	c := mqtt.NewClient(o)
	if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		return nil, fmt.Errorf("connect: %v", t.Error())
	}
	defer c.Disconnect(100)
	// Wait until nothing new arrives for 2 seconds
	last, deadline := -1, time.Now().Add(2*time.Minute)
	for time.Now().Before(deadline) {
		time.Sleep(2 * time.Second)
		mu.Lock()
		n := len(got)
		mu.Unlock()
		if n == last || n >= want {
			break
		}
		last = n
	}
	mu.Lock()
	defer mu.Unlock()
	return got, nil
}

func mqttConnect(url, id string, clean bool) (mqtt.Client, error) {
	o := mqtt.NewClientOptions().AddBroker(url).SetClientID(id).SetCleanSession(clean).
		SetProtocolVersion(4).SetAutoReconnect(false)
	c := mqtt.NewClient(o)
	if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		return nil, fmt.Errorf("connect %s: %v", id, t.Error())
	}
	return c, nil
}
