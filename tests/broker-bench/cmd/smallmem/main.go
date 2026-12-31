// smallmem gives a running broker more to queue than a small device has
// memory for, and checks that it stays responsive and serves the clients that
// are connected:
//
//	smallmem -mqtt 192.168.1.10:1883 -duration 30s
//
// Sessions of clients that are offline get far more than their queues may
// take, which the broker has to drop. Meanwhile
//
//   - a probe sends itself a message every 100 ms, and may not wait for one
//     longer than -max-wait;
//   - a connected client with a persistent session must get every message;
//   - publishers must get their acknowledgements.
//
// At the end the offline clients come back and must get what was kept.
// smallmem.sh runs a broker for it with little memory.
package main

import (
	"errors"
	"flag"
	"fmt"
	"net"
	"os"
	"sync/atomic"
	"time"

	"github.com/thin-edge/thin-edge.io/tests/broker-bench/mqttraw"
)

func main() {
	addr := flag.String("mqtt", "", "address of the broker's MQTT listener")
	duration := flag.Duration("duration", 30*time.Second, "how long to publish")
	offline := flag.Int("offline", 4, "persistent sessions whose clients are offline")
	size := flag.Int("size", 1024, "payload of the messages for them")
	pubs := flag.Int("publishers", 8, "connections that publish them")
	maxWait := flag.Duration("max-wait", 5*time.Second, "longest that the probe may wait for its message")
	flag.Parse()
	if err := run(*addr, *duration, *offline, *size, *pubs, *maxWait); err != nil {
		fmt.Fprintln(os.Stderr, "smallmem:", err)
		os.Exit(1)
	}
}

// connect opens a connection that fails rather than waits after `until`
func connect(addr, id string, clean bool, until time.Time) (*mqttraw.Conn, error) {
	c, err := mqttraw.Connect(addr, id, clean)
	if err != nil {
		return nil, fmt.Errorf("%s: %w", id, err)
	}
	return c, c.SetDeadline(until)
}

// subscriber opens a connection with one subscription, and counts what it gets
func subscriber(addr, id string, clean bool, filter string, until time.Time) (*mqttraw.Conn, *atomic.Int64, error) {
	c, err := connect(addr, id, clean, until)
	if err != nil {
		return nil, nil, err
	}
	if err := c.Subscribe(filter, 1); err != nil {
		return nil, nil, fmt.Errorf("%s: %w", id, err)
	}
	got := new(atomic.Int64)
	go func() { _ = c.Receive(got) }()
	return c, got, nil
}

func offlineID(i int) string { return fmt.Sprintf("smallmem-offline-%d", i) }

// end removes the session of a client
func end(addr, id string) {
	if c, err := mqttraw.Connect(addr, id, true); err == nil {
		c.Disconnect()
	}
}

func run(addr string, duration time.Duration, offline, size, pubs int, maxWait time.Duration) error {
	start := time.Now()
	stop := start.Add(duration)
	// Whoever has no answer by then does not get one
	until := stop.Add(maxWait + 10*time.Second)
	for i := range offline {
		c, _, err := subscriber(addr, offlineID(i), false, "small/offline/#", until)
		if err != nil {
			return err
		}
		c.Disconnect()
	}
	const liveID = "smallmem-live"
	live, liveGot, err := subscriber(addr, liveID, false, "small/live/#", until)
	if err != nil {
		return err
	}
	defer end(addr, liveID)
	defer live.Disconnect()

	var sent, liveSent atomic.Int64
	failed := make(chan error, pubs+3)
	publish := func(name, topic string, size, n int, count *atomic.Int64) {
		c, err := connect(addr, name, true, until)
		if err != nil {
			failed <- err
			return
		}
		defer c.Disconnect()
		for time.Now().Before(stop) {
			if err := c.Publish(topic, n, size, 1, 100); err != nil {
				failed <- fmt.Errorf("%s: %w", name, err)
				return
			}
			count.Add(int64(n))
		}
		failed <- nil
	}
	for i := range pubs {
		go publish(fmt.Sprintf("smallmem-pub-%d", i), fmt.Sprintf("small/offline/%d", i), size, 100, &sent)
	}
	go publish("smallmem-live-pub", "small/live/1", 128, 100, &liveSent)

	var worst time.Duration
	probes := 0
	go func() {
		failed <- func() error {
			_, got, err := subscriber(addr, "smallmem-probe-sub", true, "small/probe", until)
			if err != nil {
				return err
			}
			c, err := connect(addr, "smallmem-probe", true, until)
			if err != nil {
				return err
			}
			for time.Now().Before(stop) {
				at := time.Now()
				if err := c.Publish("small/probe", 1, 16, 1, 1); err != nil {
					return fmt.Errorf("probe: %w", err)
				}
				probes++
				for got.Load() < int64(probes) {
					if time.Since(at) > maxWait {
						return fmt.Errorf("a message was not delivered within %v", maxWait)
					}
					time.Sleep(time.Millisecond)
				}
				worst = max(worst, time.Since(at))
				time.Sleep(100 * time.Millisecond)
			}
			return nil
		}()
	}()
	var errs []error
	for range pubs + 2 {
		var timeout net.Error
		if err := <-failed; errors.As(err, &timeout) && timeout.Timeout() {
			errs = append(errs, fmt.Errorf("the broker stopped answering: %w", err))
		} else if err != nil {
			errs = append(errs, err)
		}
	}
	took := time.Since(start)
	fmt.Printf("published:   %d messages of %d bytes for %d offline clients, %.0f/s\n",
		sent.Load(), size, offline, float64(sent.Load())/took.Seconds())
	fmt.Printf("probe:       %d messages, the slowest took %v\n", probes, worst.Round(time.Millisecond))
	if worst > maxWait {
		errs = append(errs, fmt.Errorf("a message took %v, more than %v", worst, maxWait))
	}
	if err := errors.Join(errs...); err != nil {
		return err
	}
	quiet(liveGot)
	fmt.Printf("connected:   got %d of %d messages\n", liveGot.Load(), liveSent.Load())
	if liveGot.Load() < liveSent.Load() {
		return errors.New("a connected client missed messages")
	}
	for i := range offline {
		c, err := mqttraw.Connect(addr, offlineID(i), false)
		if err != nil {
			return err
		}
		got := new(atomic.Int64)
		go func() { _ = c.Receive(got) }()
		quiet(got)
		c.Disconnect()
		end(addr, offlineID(i))
		fmt.Printf("was offline: got %d messages\n", got.Load())
		if i == 0 && got.Load() == 0 {
			return errors.New("nothing was kept for an offline client")
		}
	}
	return nil
}

// quiet waits until nothing has come for three seconds
func quiet(got *atomic.Int64) {
	for seen, at := got.Load(), time.Now(); time.Since(at) < 3*time.Second; time.Sleep(10 * time.Millisecond) {
		if now := got.Load(); now != seen {
			seen, at = now, time.Now()
		}
	}
}
