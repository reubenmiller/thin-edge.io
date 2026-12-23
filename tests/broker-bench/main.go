// brokerbench measures the footprint and speed of tedge-broker next to
// nats-server and mosquitto, and writes a Markdown table.
//
//	go run . -broker tedge-broker=/path/to/tedge -broker nats=/path/to/nats-server \
//	    -broker mosquitto=/usr/sbin/mosquitto -broker tedge-run-all=/path/to/tedge -out results
//
// Every broker runs on free ports on 127.0.0.1 in a temporary directory.
// See README.md for what each row measures.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"

	"github.com/thin-edge/thin-edge.io/tests/broker-bench/mqttraw"
)

type brokerFlag []string

func (b *brokerFlag) String() string     { return strings.Join(*b, ",") }
func (b *brokerFlag) Set(v string) error { *b = append(*b, v); return nil }

type options struct {
	conns, subs                int
	natsMsgs, jsMsgs, mqttMsgs int
	qos1Msgs, requests, size   int
	rawMsgs, rawPubs           int
	runs                       int
	settle                     time.Duration
	only                       map[string]bool
	workDir                    string
}

// result is one broker's row values, keyed by metric
type result map[string]float64

func main() {
	var brokers brokerFlag
	flag.Var(&brokers, "broker", "kind=binary, repeatable; kinds: tedge-broker, tedge-run-all (the tedge binary for both), nats, mosquitto")
	out := flag.String("out", "results", "directory for results.md and results.json")
	label := flag.String("label", "", "text for the heading, such as the platform")
	var o options
	flag.IntVar(&o.conns, "conns", 500, "clients held for the per-client memory")
	flag.IntVar(&o.subs, "subs", 5, "subscriptions per held client")
	flag.IntVar(&o.natsMsgs, "nats-msgs", 1_000_000, "messages per core NATS run")
	flag.IntVar(&o.jsMsgs, "js-msgs", 100_000, "messages per JetStream run")
	flag.IntVar(&o.mqttMsgs, "mqtt-msgs", 200_000, "messages per MQTT QoS 0 run")
	flag.IntVar(&o.qos1Msgs, "qos1-msgs", 50_000, "messages per MQTT QoS 1 run")
	flag.IntVar(&o.rawMsgs, "raw-msgs", 1_000_000, "messages per raw MQTT run (mqttraw)")
	flag.IntVar(&o.rawPubs, "raw-pubs", 10, "publishers in the raw MQTT runs with many")
	flag.IntVar(&o.requests, "requests", 20_000, "request/reply round trips")
	flag.IntVar(&o.size, "size", 128, "payload size in bytes")
	flag.IntVar(&o.runs, "runs", 3, "runs per throughput figure; the median is reported")
	flag.DurationVar(&o.settle, "settle", 3*time.Second, "wait after start before measuring idle memory")
	only := flag.String("only", "", "comma-separated metric groups to run: idle, conns, nats, js, mqtt, raw (default all), or single throughput metrics such as nats_pubsub")
	flag.Parse()
	if len(brokers) == 0 {
		flag.Usage()
		os.Exit(2)
	}
	if *only != "" {
		o.only = map[string]bool{}
		for _, g := range strings.Split(*only, ",") {
			o.only[strings.TrimSpace(g)] = true
		}
	}
	var err error
	if o.workDir, err = os.MkdirTemp("", "broker-bench-"); err != nil {
		fail(err)
	}
	defer os.RemoveAll(o.workDir)

	var names []string
	results := map[string]result{}
	for _, b := range brokers {
		kind, bin, ok := strings.Cut(b, "=")
		if !ok {
			fail(fmt.Errorf("-broker %q: want kind=binary", b))
		}
		if bin, err = filepath.Abs(bin); err != nil {
			fail(err)
		}
		logf("== %s (%s)", kind, bin)
		r, err := measure(kind, bin, o)
		if err != nil {
			fail(fmt.Errorf("%s: %w", kind, err))
		}
		names = append(names, kind)
		results[kind] = r
	}
	if err := os.MkdirAll(*out, 0o755); err != nil {
		fail(err)
	}
	md := markdown(*label, names, results, o)
	fmt.Print(md)
	if err := os.WriteFile(filepath.Join(*out, "results.md"), []byte(md), 0o644); err != nil {
		fail(err)
	}
	js, _ := json.MarshalIndent(map[string]any{"label": *label, "os": runtime.GOOS, "arch": runtime.GOARCH,
		"cpus": runtime.NumCPU(), "size": o.size, "results": results}, "", "  ")
	if err := os.WriteFile(filepath.Join(*out, "results.json"), js, 0o644); err != nil {
		fail(err)
	}
}

func (o options) want(group string) bool { return o.only == nil || o.only[group] }

func measure(kind, bin string, o options) (result, error) {
	r := result{}
	if o.want("idle") || o.want("conns") {
		b, err := startBroker(kind, bin, o.workDir)
		if err != nil {
			return nil, err
		}
		time.Sleep(o.settle)
		idle, err := readMemory(b.pid())
		if err != nil {
			b.stop()
			return nil, err
		}
		r["idle_rss_kib"] = float64(idle.rss)
		r["idle_anon_kib"] = float64(idle.anon)
		if t := threads(b.pid()); t > 0 {
			r["threads"] = float64(t)
		}
		logf("idle: RSS %d KiB, anonymous %d KiB", idle.rss, idle.anon)
		if o.want("conns") && kind != KindTedgeRunAll && hasNATS(kind) {
			if err := perClient(r, "nats_client_kib", b, idle, func() (func(), error) {
				return holdNATS(b.natsURL(), o.conns, o.subs)
			}, o); err != nil {
				b.stop()
				return nil, err
			}
		}
		b.stop()
		// MQTT clients on a fresh broker: memory the NATS clients freed
		// would otherwise be reused and hide part of the cost
		if o.want("conns") && kind != KindTedgeRunAll {
			b, err := startBroker(kind, bin, o.workDir)
			if err != nil {
				return nil, err
			}
			time.Sleep(o.settle)
			idle, err := readMemory(b.pid())
			if err == nil {
				err = perClient(r, "mqtt_client_kib", b, idle, func() (func(), error) {
					return holdMQTT(b.mqttURL(), o.conns, o.subs)
				}, o)
			}
			b.stop()
			if err != nil {
				return nil, err
			}
		}
	}
	if kind == KindTedgeRunAll {
		return r, nil
	}

	b, err := startBroker(kind, bin, o.workDir)
	if err != nil {
		return nil, err
	}
	defer b.stop()
	peak := samplePeak(b.pid())
	type run struct {
		group, key string
		fn         func() (float64, error)
		msgs       int // messages through the broker, for its CPU time per message
	}
	var runs []run
	if hasNATS(kind) {
		runs = append(runs,
			run{"nats", "nats_pub", func() (float64, error) { return natsPubSub(b.natsURL(), o.natsMsgs, o.size, 0) }, o.natsMsgs},
			run{"nats", "nats_pubsub", func() (float64, error) { return natsPubSub(b.natsURL(), o.natsMsgs, o.size, 1) }, o.natsMsgs},
			run{"nats", "nats_fanout4", func() (float64, error) { return natsPubSub(b.natsURL(), o.natsMsgs/4, o.size, 4) }, o.natsMsgs / 4},
			run{"nats", "nats_request", func() (float64, error) { return natsRequestReply(b.natsURL(), o.requests) }, 0},
		)
	}
	runs = append(runs,
		run{"mqtt", "mqtt_qos0", mqttRun(r, "mqtt_qos0", b.mqttURL(), o.mqttMsgs, o.size, 0, ""), o.mqttMsgs},
		run{"mqtt", "mqtt_qos1", mqttRun(r, "mqtt_qos1", b.mqttURL(), o.qos1Msgs, o.size, 1, ""), o.qos1Msgs},
	)
	raw := func(key string, qos byte, pubs int, persistent bool, capture string) run {
		return run{"raw", key, func() (float64, error) {
			release, err := captureMQTT(capture, "raw.>")
			if err != nil {
				return 0, err
			}
			defer release()
			addr := strings.TrimPrefix(b.mqttURL(), "tcp://")
			rate, lost, err := mqttraw.Run(addr, o.rawMsgs, o.size, qos, pubs, 1, 1000, persistent)
			if lost > 0 {
				r[key+"_lost"] += float64(lost)
				logf("%s: %d messages did not arrive", key, lost)
			}
			return rate, err
		}, o.rawMsgs}
	}
	runs = append(runs,
		raw("raw_qos0", 0, 1, false, ""), raw("raw_qos0_many", 0, o.rawPubs, false, ""),
		raw("raw_qos1", 1, 1, false, ""), raw("raw_qos1_many", 1, o.rawPubs, false, ""),
		raw("raw_qos1_persistent", 1, o.rawPubs, true, ""))
	if hasNATS(kind) {
		runs = append(runs, raw("raw_qos1_stored", 1, o.rawPubs, false, b.natsURL()),
			run{"mqtt", "mqtt_qos1_stored", mqttRun(r, "mqtt_qos1_stored", b.mqttURL(), o.qos1Msgs, o.size, 1, b.natsURL()), o.qos1Msgs})
	}
	for _, rn := range runs {
		if !o.want(rn.group) && !o.only[rn.key] {
			continue
		}
		var cpus []float64
		fn := func() (float64, error) {
			before, _ := cpuTime(b.pid())
			v, err := rn.fn()
			after, _ := cpuTime(b.pid())
			if rn.msgs > 0 {
				cpus = append(cpus, float64((after-before).Microseconds())/float64(rn.msgs))
			}
			return v, err
		}
		v, err := median(o.runs, fn)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", rn.key, err)
		}
		r[rn.key] = v
		if len(cpus) > 0 {
			r[rn.key+"_cpu"] = mid(cpus)
			logf("%s: %.0f msgs/s, broker CPU %.2f µs/msg", rn.key, v, r[rn.key+"_cpu"])
		} else {
			logf("%s: %.0f msgs/s", rn.key, v)
		}
	}
	if hasNATS(kind) && o.want("js") {
		var pubs, replays []float64
		for i := 0; i < o.runs; i++ {
			p, rp, err := jsPublishReplay(b.natsURL(), o.jsMsgs, o.size)
			if err != nil {
				return nil, fmt.Errorf("jetstream: %w", err)
			}
			pubs, replays = append(pubs, p), append(replays, rp)
		}
		r["js_publish"], r["js_replay"] = mid(pubs), mid(replays)
		logf("js: publish %.0f msgs/s, replay %.0f msgs/s", r["js_publish"], r["js_replay"])
	}
	r["peak_rss_kib"] = float64(peak.finish())
	return r, nil
}

// mqttRun runs an MQTT load and records the messages the broker dropped, if any
func mqttRun(r result, key, url string, n, size int, qos byte, capture string) func() (float64, error) {
	return func() (float64, error) {
		rate, lost, err := mqttPubSub(url, n, size, qos, capture)
		if lost > 0 {
			r[key+"_lost"] += float64(lost)
			logf("%s: the broker dropped %d of %d messages", key, lost, n)
		}
		return rate, err
	}
}

// perClient holds the clients and records the memory each one costs
func perClient(r result, key string, b *broker, idle memory, hold func() (func(), error), o options) error {
	release, err := hold()
	if err != nil {
		return err
	}
	time.Sleep(time.Second)
	loaded, err := readMemory(b.pid())
	release()
	if err != nil {
		return err
	}
	r[key] = float64(loaded.anon-idle.anon) / float64(o.conns)
	logf("%s: %.1f KiB (%d clients, %d subscriptions each)", key, r[key], o.conns, o.subs)
	time.Sleep(time.Second)
	return nil
}

func median(n int, fn func() (float64, error)) (float64, error) {
	var vs []float64
	for i := 0; i < n; i++ {
		v, err := fn()
		if err != nil {
			return 0, err
		}
		vs = append(vs, v)
	}
	return mid(vs), nil
}

func mid(vs []float64) float64 {
	sort.Float64s(vs)
	return vs[len(vs)/2]
}

var rows = []struct{ key, title, unit string }{
	{"idle_rss_kib", "Idle RSS", "MiB"},
	{"idle_anon_kib", "Idle anonymous memory (heap, stacks)", "MiB"},
	{"threads", "Threads at idle", ""},
	{"nats_client_kib", "Memory per NATS client (5 subscriptions)", "KiB"},
	{"mqtt_client_kib", "Memory per MQTT client (5 subscriptions)", "KiB"},
	{"nats_pub", "NATS publish, no subscriber", "msgs/s"},
	{"nats_pubsub", "NATS 1 publisher, 1 subscriber", "msgs/s"},
	{"nats_fanout4", "NATS 1 publisher, 4 subscribers (received)", "msgs/s"},
	{"nats_request", "NATS request/reply round trips", "/s"},
	{"js_publish", "JetStream async publish, file storage", "msgs/s"},
	{"js_replay", "JetStream replay (ordered consumer)", "msgs/s"},
	{"mqtt_qos0", "MQTT QoS 0, 1 publisher, 1 subscriber", "msgs/s"},
	{"mqtt_qos1", "MQTT QoS 1, 1 publisher, 1 subscriber", "msgs/s"},
	{"mqtt_qos1_stored", "MQTT QoS 1, stored in a stream", "msgs/s"},
	{"raw_qos0", "MQTT QoS 0, raw client, 1 publisher, 1 subscriber", "msgs/s"},
	{"raw_qos0_many", "MQTT QoS 0, raw client, 10 publishers, 1 subscriber", "msgs/s"},
	{"raw_qos1", "MQTT QoS 1, raw client, 1 publisher, 1 subscriber", "msgs/s"},
	{"raw_qos1_many", "MQTT QoS 1, raw client, 10 publishers, 1 subscriber", "msgs/s"},
	{"raw_qos1_persistent", "MQTT QoS 1, raw client, 10 publishers, persistent session", "msgs/s"},
	{"raw_qos1_stored", "MQTT QoS 1, raw client, 10 publishers, stored in a stream", "msgs/s"},
	{"raw_qos0_lost", "MQTT QoS 0, raw client, 1 publisher: messages dropped (all runs)", ""},
	{"raw_qos0_many_lost", "MQTT QoS 0, raw client, 10 publishers: messages dropped (all runs)", ""},
	{"raw_qos1_lost", "MQTT QoS 1, raw client, 1 publisher: messages dropped (all runs)", ""},
	{"raw_qos1_many_lost", "MQTT QoS 1, raw client, 10 publishers: messages dropped (all runs)", ""},
	{"raw_qos1_persistent_lost", "MQTT QoS 1, raw client, persistent session: messages dropped (all runs)", ""},
	{"raw_qos1_stored_lost", "MQTT QoS 1, raw client, stored: messages dropped (all runs)", ""},
	{"mqtt_qos0_lost", "MQTT QoS 0 messages dropped by the broker (all runs)", ""},
	{"mqtt_qos1_lost", "MQTT QoS 1 messages dropped by the broker (all runs)", ""},
	{"nats_pub_cpu", "Broker CPU per message: NATS publish, no subscriber", "µs"},
	{"nats_pubsub_cpu", "Broker CPU per message: NATS 1 to 1", "µs"},
	{"nats_fanout4_cpu", "Broker CPU per published message: NATS 1 to 4", "µs"},
	{"mqtt_qos0_cpu", "Broker CPU per message: MQTT QoS 0", "µs"},
	{"mqtt_qos1_cpu", "Broker CPU per message: MQTT QoS 1", "µs"},
	{"mqtt_qos1_stored_cpu", "Broker CPU per message: MQTT QoS 1, stored", "µs"},
	{"raw_qos0_cpu", "Broker CPU per message: MQTT QoS 0, raw client", "µs"},
	{"raw_qos0_many_cpu", "Broker CPU per message: MQTT QoS 0, raw client, 10 publishers", "µs"},
	{"raw_qos1_cpu", "Broker CPU per message: MQTT QoS 1, raw client", "µs"},
	{"raw_qos1_many_cpu", "Broker CPU per message: MQTT QoS 1, raw client, 10 publishers", "µs"},
	{"raw_qos1_persistent_cpu", "Broker CPU per message: MQTT QoS 1, raw client, persistent session", "µs"},
	{"raw_qos1_stored_cpu", "Broker CPU per message: MQTT QoS 1, raw client, stored", "µs"},
	{"peak_rss_kib", "Peak RSS during the throughput runs", "MiB"},
}

func markdown(label string, names []string, results map[string]result, o options) string {
	var s strings.Builder
	title := "Broker benchmark"
	if label != "" {
		title += ": " + label
	}
	fmt.Fprintf(&s, "## %s\n\n", title)
	fmt.Fprintf(&s, "%s/%s, %d CPUs, %s. Payload %d bytes; throughput is the median of %d runs. "+
		"Memory per client is the growth of anonymous memory (RSS on macOS) with %d clients.\n\n",
		runtime.GOOS, runtime.GOARCH, runtime.NumCPU(), time.Now().UTC().Format("2006-01-02"), o.size, o.runs, o.conns)
	fmt.Fprintf(&s, "| Metric | %s |\n|---|%s\n", strings.Join(names, " | "), strings.Repeat("---:|", len(names)))
	for _, row := range rows {
		var cells []string
		any := false
		for _, n := range names {
			v, ok := results[n][row.key]
			if !ok {
				cells = append(cells, "")
				continue
			}
			any = true
			cells = append(cells, format(v, row.unit))
		}
		if !any {
			continue
		}
		title := row.title
		if row.unit != "" {
			title += " (" + row.unit + ")"
		}
		fmt.Fprintf(&s, "| %s | %s |\n", title, strings.Join(cells, " | "))
	}
	return s.String()
}

func format(v float64, unit string) string {
	switch unit {
	case "MiB":
		return fmt.Sprintf("%.1f", v/1024)
	case "KiB":
		return fmt.Sprintf("%.1f", v)
	case "µs":
		return fmt.Sprintf("%.2f", v)
	case "":
		return fmt.Sprintf("%.0f", v)
	}
	switch {
	case v >= 1e6:
		return fmt.Sprintf("%.2fM", v/1e6)
	case v >= 1e3:
		return fmt.Sprintf("%.0fk", v/1e3)
	}
	return fmt.Sprintf("%.0f", v)
}

func logf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, time.Now().Format("15:04:05 ")+format+"\n", args...)
}

func fail(err error) {
	fmt.Fprintln(os.Stderr, "brokerbench:", err)
	os.Exit(1)
}
