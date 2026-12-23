// flashwear publishes at a steady rate, like the devices of a gateway, and
// reports how much the broker makes the disk write.
//
//	flashwear -mqtt 127.0.0.1:1884 -device loop3 -devices 10 -rate 1 -duration 60s
//
// Each device publishes measurements with QoS 1 to a topic of its own. A
// "mapper" with a persistent session receives them and publishes one message
// for each to a "bridge", another persistent session: what thin-edge.io does
// with every measurement. -device is the block device of the broker's state
// directory, which nothing else should write to: its counters in /sys/block
// include the file system's own writes (journal, inodes).
package main

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"time"

	"github.com/eclipse/paho.mqtt.golang"
)

type counters struct{ writes, sectors, flushes int64 }

func read(device string) (counters, error) {
	data, err := os.ReadFile(filepath.Join("/sys/block", device, "stat"))
	if err != nil {
		return counters{}, err
	}
	f := strings.Fields(string(data))
	var v [17]int64
	for i := range min(len(f), len(v)) {
		fmt.Sscan(f[i], &v[i])
	}
	return counters{writes: v[4], sectors: v[6], flushes: v[15]}, nil
}

func main() {
	addr := flag.String("mqtt", "127.0.0.1:1884", "MQTT address of the broker")
	device := flag.String("device", "", "block device of the broker's state, such as loop3")
	devices := flag.Int("devices", 10, "publishing devices")
	rate := flag.Float64("rate", 1, "messages per second and device; 0 for connected but idle clients")
	size := flag.Int("size", 200, "payload bytes")
	duration := flag.Duration("duration", time.Minute, "how long to publish")
	label := flag.String("label", "", "name for the result line")
	flag.Parse()

	connect := func(id string, clean bool, handler mqtt.MessageHandler) mqtt.Client {
		o := mqtt.NewClientOptions().AddBroker("tcp://" + *addr).SetClientID(id).SetCleanSession(clean).
			SetProtocolVersion(4).SetOrderMatters(false).SetDefaultPublishHandler(handler)
		c := mqtt.NewClient(o)
		wait(c.Connect())
		return c
	}
	var received atomic.Int64
	bridge := connect("fw-bridge", false, func(mqtt.Client, mqtt.Message) { received.Add(1) })
	wait(bridge.Subscribe("c8y/#", 1, nil))
	mapper := connect("fw-mapper", false, func(c mqtt.Client, m mqtt.Message) {
		c.Publish("c8y/measurement/measurements/create", 1, false, m.Payload())
	})
	wait(mapper.Subscribe("te/#", 1, nil))
	payload := []byte(fmt.Sprintf("{\"temperature\":%*d}", *size-16, 23))
	var clients []mqtt.Client
	for i := range *devices {
		clients = append(clients, connect(fmt.Sprintf("fw-dev-%d", i), true, nil))
	}
	time.Sleep(2 * time.Second)

	before, err := read(*device)
	if err != nil {
		fmt.Fprintln(os.Stderr, "flashwear:", err)
		os.Exit(1)
	}
	start, sent := time.Now(), 0
	if *rate > 0 {
		tick := time.NewTicker(time.Duration(float64(time.Second) / *rate / float64(*devices)))
		for time.Since(start) < *duration {
			<-tick.C
			i := sent % *devices
			clients[i].Publish(fmt.Sprintf("te/device/child%d///m/environment", i), 1, false, payload)
			sent++
		}
	} else {
		time.Sleep(*duration)
	}
	took := time.Since(start)
	after, _ := read(*device)
	bytes := float64(after.sectors-before.sectors) * 512
	time.Sleep(500 * time.Millisecond)
	fmt.Printf("| %s | %d | %d | %.0f | %.0f | %.1f | %.2f |\n", *label, sent, received.Load(),
		float64(after.writes-before.writes)/took.Minutes(), float64(after.flushes-before.flushes)/took.Minutes(),
		bytes/1024/took.Minutes(), bytes/took.Hours()*24/(1<<30))
	for _, c := range append(clients, mapper, bridge) {
		c.Disconnect(100)
	}
}

func wait(t mqtt.Token) {
	if !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		fmt.Fprintln(os.Stderr, "flashwear:", t.Error())
		os.Exit(1)
	}
}
