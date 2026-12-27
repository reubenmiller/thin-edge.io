// soak runs a broker under the steady load of a busy thin-edge.io gateway for
// a long time, and fails if it loses messages or its resources keep growing.
//
//	soak -kind tedge-broker -bin /usr/bin/tedge -duration 60m -out results/soak
//	soak -kind mosquitto -bin /usr/sbin/mosquitto -duration 60m   # the reference (MQTT only)
//
// The load, all on 127.0.0.1 and free ports:
//
//   - devices (MQTT, persistent sessions, as child devices) publish
//     measurements at QoS 0, events at QoS 1, and retained twin data on a
//     bounded set of topics;
//   - a commander sends QoS 1 commands to every device;
//   - every few seconds some devices go offline for a while, so that commands
//     queue in their sessions, and come back;
//   - with NATS (tedge-broker): a JetStream stream keeps te.> with a size
//     limit, so its store rolls over all the time, and a durable consumer
//     reads it, as `tedge nats consumer` does.
//
// Checked at the end:
//
//   - every command reached its device, including those queued while the
//     device was offline;
//   - after the warm-up (the first fifth, by which the stream is full), the
//     broker's live heap (tedge-broker, read from TEDGE_HEAP_STATS_FILE), open
//     files, threads and store do not keep growing, and neither does the
//     process's anonymous memory. That one also depends on the allocator: a
//     musl build linked by zig 0.16 or later uses the malloc of zig, which
//     keeps most of the memory freed under this load, and fails here.
//
// It writes soak.md (the summary) and soak.csv (the samples) to -out.
package main

import (
	"context"
	"encoding/csv"
	"errors"
	"flag"
	"fmt"
	"math/rand"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
)

type options struct {
	kind, bin, out string
	duration       time.Duration
	devices        int
	churn          int
	offline        time.Duration
	measureEvery   time.Duration
	streamBytes    int64
	jetstream      string
}

func main() {
	var o options
	flag.StringVar(&o.kind, "kind", "tedge-broker", "tedge-broker or mosquitto")
	flag.StringVar(&o.bin, "bin", "", "the broker binary (tedge for tedge-broker)")
	flag.StringVar(&o.out, "out", "results/soak", "directory for soak.md and soak.csv")
	flag.DurationVar(&o.duration, "duration", 30*time.Minute, "how long to run the load")
	flag.IntVar(&o.devices, "devices", 50, "MQTT devices with persistent sessions")
	flag.IntVar(&o.churn, "churn", 5, "devices taken offline every 20 s")
	flag.DurationVar(&o.offline, "offline", 15*time.Second, "how long a device stays offline")
	flag.DurationVar(&o.measureEvery, "measure-every", 200*time.Millisecond, "measurement interval per device")
	flag.Int64Var(&o.streamBytes, "stream-bytes", 4<<20, "size limit of the stream (tedge-broker); small enough to fill during the warm-up")
	flag.StringVar(&o.jetstream, "jetstream", "consumer", "tedge-broker: a stream read by a durable consumer (consumer), the stream alone (stream), or neither (off)")
	flag.Parse()
	if o.bin == "" {
		flag.Usage()
		os.Exit(2)
	}
	if err := run(o); err != nil {
		fmt.Fprintln(os.Stderr, "soak:", err)
		os.Exit(1)
	}
}

func freePort() int {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port
}

type broker struct {
	cmd      *exec.Cmd
	mqttURL  string
	natsURL  string
	storeDir string
	// Messages that wait for their next sync, in RAM (tedge-broker)
	runDir string
	// tedge-broker writes its live heap size here
	heapFile string
}

func startBroker(o options, dir string) (*broker, error) {
	mqttPort, natsPort := freePort(), freePort()
	store := filepath.Join(dir, "store")
	if err := os.MkdirAll(store, 0o755); err != nil {
		return nil, err
	}
	b := &broker{mqttURL: fmt.Sprintf("tcp://127.0.0.1:%d", mqttPort), storeDir: store}
	log, err := os.Create(filepath.Join(dir, "broker.log"))
	if err != nil {
		return nil, err
	}
	switch o.kind {
	case "tedge-broker":
		conf := filepath.Join(dir, "broker.conf")
		extra := ""
		if runtime.GOOS == "linux" {
			// As on a device, where it is in /run
			run, err := os.MkdirTemp("/dev/shm", "soak.")
			if err != nil {
				return nil, err
			}
			b.runDir = run
			extra = fmt.Sprintf("  runtime_dir: %q\n", run)
		}
		text := fmt.Sprintf("server_name: soak\nlisten: 127.0.0.1:%d\njetstream {\n  store_dir: %q\n%s}\nmqtt {\n  listen: 127.0.0.1:%d\n}\n", natsPort, store, extra, mqttPort)
		if err := os.WriteFile(conf, []byte(text), 0o644); err != nil {
			return nil, err
		}
		bin, err := filepath.Abs(o.bin)
		if err != nil {
			return nil, err
		}
		link := filepath.Join(dir, "tedge-broker")
		if err := os.Symlink(bin, link); err != nil {
			return nil, err
		}
		b.cmd = exec.Command(link, "-c", conf, "--config-dir", dir)
		b.heapFile = filepath.Join(dir, "heap")
		b.cmd.Env = append(os.Environ(), "TEDGE_HEAP_STATS_FILE="+b.heapFile)
		b.natsURL = fmt.Sprintf("nats://127.0.0.1:%d", natsPort)
	case "mosquitto":
		conf := filepath.Join(dir, "mosquitto.conf")
		text := fmt.Sprintf("listener %d 127.0.0.1\nallow_anonymous true\npersistence true\npersistence_location %s/\n", mqttPort, store)
		if err := os.WriteFile(conf, []byte(text), 0o644); err != nil {
			return nil, err
		}
		b.cmd = exec.Command(o.bin, "-c", conf)
	default:
		return nil, fmt.Errorf("unknown kind %q", o.kind)
	}
	b.cmd.Stdout, b.cmd.Stderr = log, log
	if err := b.cmd.Start(); err != nil {
		return nil, err
	}
	for i := 0; i < 100; i++ {
		if c, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", mqttPort)); err == nil {
			c.Close()
			return b, nil
		}
		time.Sleep(100 * time.Millisecond)
	}
	b.cmd.Process.Kill()
	return nil, errors.New("the broker did not start; see broker.log")
}

// commands sent to and received by one device
type ledger struct {
	mu       sync.Mutex
	sent     map[int]bool
	received map[int]bool
}

type device struct {
	id     string
	topic  string
	ledger *ledger
	mu     sync.Mutex
	client mqtt.Client
}

func (d *device) connect(url string, first bool) error {
	o := mqtt.NewClientOptions().AddBroker(url).SetClientID(d.id).SetCleanSession(false).
		SetAutoReconnect(false).SetOrderMatters(false).SetKeepAlive(30 * time.Second).
		SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) {
			if n, err := strconv.Atoi(strings.TrimPrefix(string(m.Payload()), "cmd ")); err == nil {
				d.ledger.mu.Lock()
				d.ledger.received[n] = true
				d.ledger.mu.Unlock()
			}
		})
	c := mqtt.NewClient(o)
	if t := c.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		return fmt.Errorf("%s: connect: %v", d.id, t.Error())
	}
	if first {
		if t := c.Subscribe(d.topic, 1, nil); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
			return fmt.Errorf("%s: subscribe: %v", d.id, t.Error())
		}
	}
	d.mu.Lock()
	d.client = c
	d.mu.Unlock()
	return nil
}

func (d *device) current() mqtt.Client {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.client
}

func (d *device) disconnect() {
	d.mu.Lock()
	c := d.client
	d.client = nil
	d.mu.Unlock()
	if c != nil {
		c.Disconnect(250)
	}
}

type sample struct {
	at                         time.Duration
	rssKiB, anonKiB            int64
	fds, threads               int
	storeBytes, ramBytes       int64
	heapKiB                    int64
	mqttSent, jsRead, retained int64
}

func run(o options) error {
	if err := os.MkdirAll(o.out, 0o755); err != nil {
		return err
	}
	dir, err := os.MkdirTemp("", "soak.")
	if err != nil {
		return err
	}
	b, err := startBroker(o, dir)
	if err != nil {
		return err
	}
	defer func() {
		b.cmd.Process.Kill()
		b.cmd.Wait()
		if b.runDir != "" {
			os.RemoveAll(b.runDir)
		}
	}()
	pid := b.cmd.Process.Pid
	fmt.Printf("broker %s pid %d, work directory %s\n", o.kind, pid, dir)

	ctx, cancel := context.WithTimeout(context.Background(), o.duration)
	defer cancel()
	var wg sync.WaitGroup
	var mqttSent, jsRead atomic.Int64
	failures := make(chan error, 100)
	fail := func(err error) {
		select {
		case failures <- err:
		default:
		}
	}

	// NATS: a size-limited stream on te.> and a durable consumer reading it
	if b.natsURL != "" && o.jetstream != "off" {
		nc, err := nats.Connect(b.natsURL, nats.MaxReconnects(-1))
		if err != nil {
			return err
		}
		defer nc.Close()
		js, err := jetstream.New(nc)
		if err != nil {
			return err
		}
		s, err := js.CreateOrUpdateStream(context.Background(), jetstream.StreamConfig{
			Name: "SOAK", Subjects: []string{"te.>"}, MaxBytes: o.streamBytes, Storage: jetstream.FileStorage,
		})
		if err != nil {
			return fmt.Errorf("stream: %w", err)
		}
		if o.jetstream == "consumer" {
			cons, err := s.CreateOrUpdateConsumer(context.Background(), jetstream.ConsumerConfig{
				Durable: "reader", AckPolicy: jetstream.AckExplicitPolicy,
			})
			if err != nil {
				return fmt.Errorf("consumer: %w", err)
			}
			wg.Add(1)
			go func() {
				defer wg.Done()
				for ctx.Err() == nil {
					batch, err := cons.Fetch(500, jetstream.FetchMaxWait(time.Second))
					if err != nil {
						continue
					}
					for m := range batch.Messages() {
						m.Ack()
						jsRead.Add(1)
					}
				}
			}()
		}
	}

	// The devices
	devices := make([]*device, o.devices)
	for i := range devices {
		d := &device{
			id:     fmt.Sprintf("soak-dev-%03d", i),
			topic:  fmt.Sprintf("te/device/dev%03d///cmd/soak/+", i),
			ledger: &ledger{sent: map[int]bool{}, received: map[int]bool{}},
		}
		if err := d.connect(b.mqttURL, true); err != nil {
			return err
		}
		devices[i] = d
		// a registration, retained
		d.current().Publish(fmt.Sprintf("te/device/dev%03d//", i), 1, true,
			fmt.Sprintf(`{"@type":"child-device","name":"dev%03d"}`, i)).Wait()
	}
	for i, d := range devices {
		wg.Add(1)
		go func(i int, d *device) {
			defer wg.Done()
			tick := time.NewTicker(o.measureEvery)
			defer tick.Stop()
			for n := 0; ; n++ {
				select {
				case <-ctx.Done():
					return
				case <-tick.C:
				}
				c := d.current()
				if c == nil {
					continue
				}
				c.Publish(fmt.Sprintf("te/device/dev%03d///m/env", i), 0, false, fmt.Sprintf(`{"temperature":%d}`, n%40))
				mqttSent.Add(1)
				if n%10 == 0 {
					c.Publish(fmt.Sprintf("te/device/dev%03d///e/tick", i), 1, false, fmt.Sprintf(`{"text":"tick %d"}`, n))
					mqttSent.Add(1)
				}
				if n%50 == 0 {
					c.Publish(fmt.Sprintf("te/device/dev%03d///twin/t%d", i, (n/50)%5), 1, true, fmt.Sprintf(`{"value":%d}`, n))
					mqttSent.Add(1)
				}
			}
		}(i, d)
	}

	// The commander: QoS 1 commands to every device, online or not
	commander := mqtt.NewClient(mqtt.NewClientOptions().AddBroker(b.mqttURL).SetClientID("soak-commander").SetCleanSession(true))
	if t := commander.Connect(); !t.WaitTimeout(10*time.Second) || t.Error() != nil {
		return fmt.Errorf("commander: %v", t.Error())
	}
	commandsDone := make(chan struct{})
	go func() {
		defer close(commandsDone)
		tick := time.NewTicker(2 * time.Second)
		defer tick.Stop()
		for n := 0; ; n++ {
			select {
			case <-ctx.Done():
				return
			case <-tick.C:
			}
			for i, d := range devices {
				t := commander.Publish(fmt.Sprintf("te/device/dev%03d///cmd/soak/c%d", i, n), 1, false, fmt.Sprintf("cmd %d", n))
				if !t.WaitTimeout(10*time.Second) || t.Error() != nil {
					fail(fmt.Errorf("command %d to %s not acknowledged: %v", n, d.id, t.Error()))
					continue
				}
				d.ledger.mu.Lock()
				d.ledger.sent[n] = true
				d.ledger.mu.Unlock()
			}
		}
	}()

	// Churn: devices go offline, so commands queue in their sessions
	wg.Add(1)
	go func() {
		defer wg.Done()
		rng := rand.New(rand.NewSource(1))
		tick := time.NewTicker(20 * time.Second)
		defer tick.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-tick.C:
			}
			for _, k := range rng.Perm(len(devices))[:o.churn] {
				d := devices[k]
				if d.current() == nil {
					continue
				}
				d.disconnect()
				wg.Add(1)
				go func() {
					defer wg.Done()
					time.Sleep(o.offline)
					if err := d.connect(b.mqttURL, false); err != nil {
						fail(err)
					}
				}()
			}
		}
	}()

	// Samples
	var samples []sample
	start := time.Now()
	sampleTick := time.NewTicker(10 * time.Second)
	defer sampleTick.Stop()
	for ctx.Err() == nil {
		select {
		case <-ctx.Done():
		case <-sampleTick.C:
			s := sample{at: time.Since(start), mqttSent: mqttSent.Load(), jsRead: jsRead.Load()}
			s.rssKiB, s.anonKiB, s.threads = procStatus(pid)
			s.fds = openFiles(pid)
			s.storeBytes = dirSize(b.storeDir)
			if b.runDir != "" {
				s.ramBytes = dirSize(b.runDir)
			}
			s.retained = countRetained(b.mqttURL)
			s.heapKiB = -1
			if b.heapFile != "" {
				if text, err := os.ReadFile(b.heapFile); err == nil {
					if n, err := strconv.ParseInt(strings.TrimSpace(string(text)), 10, 64); err == nil {
						s.heapKiB = n >> 10
					}
				}
			}
			samples = append(samples, s)
			fmt.Printf("%6s rss %6d KiB anon %6d KiB fds %4d threads %3d store %6d KiB ram %5d KiB sent %d js read %d retained %d\n",
				s.at.Truncate(time.Second), s.rssKiB, s.anonKiB, s.fds, s.threads, s.storeBytes>>10, s.ramBytes>>10, s.mqttSent, s.jsRead, s.retained)
			if b.cmd.ProcessState != nil {
				return errors.New("the broker exited; see broker.log")
			}
		}
	}

	// Drain: everyone back online, then every command must have arrived
	<-commandsDone
	time.Sleep(o.offline + 5*time.Second)
	for _, d := range devices {
		if d.current() == nil {
			if err := d.connect(b.mqttURL, false); err != nil {
				fail(err)
			}
		}
	}
	time.Sleep(10 * time.Second)
	var sent, missing int
	var missingBy []string
	for _, d := range devices {
		d.ledger.mu.Lock()
		m := 0
		for n := range d.ledger.sent {
			sent++
			if !d.ledger.received[n] {
				m++
			}
		}
		d.ledger.mu.Unlock()
		if m > 0 {
			missingBy = append(missingBy, fmt.Sprintf("%s: %d", d.id, m))
		}
		missing += m
	}
	for _, d := range devices {
		d.disconnect()
	}
	commander.Disconnect(250)
	cancel()

	var problems []string
	if missing > 0 {
		problems = append(problems, fmt.Sprintf("%d of %d acknowledged commands never reached their device (%s)", missing, sent, strings.Join(missingBy, ", ")))
	}
	close(failures)
	for err := range failures {
		problems = append(problems, err.Error())
	}
	problems = append(problems, growth(samples, o)...)

	if err := writeResults(o, samples, sent, missing, problems); err != nil {
		return err
	}
	if len(problems) > 0 {
		return fmt.Errorf("%d problems:\n  %s", len(problems), strings.Join(problems, "\n  "))
	}
	fmt.Println("soak passed")
	return nil
}

// growth compares the samples after the warm-up: the median of the second
// fifth with the median of the last fifth
func growth(samples []sample, o options) []string {
	if len(samples) < 10 {
		return []string{fmt.Sprintf("only %d samples: run longer to judge growth", len(samples))}
	}
	f := len(samples) / 5
	early, late := samples[f:2*f], samples[len(samples)-f:]
	med := func(s []sample, get func(sample) int64) int64 {
		v := make([]int64, len(s))
		for i := range s {
			v[i] = get(s[i])
		}
		sort.Slice(v, func(a, b int) bool { return v[a] < v[b] })
		return v[len(v)/2]
	}
	var problems []string
	check := func(name string, get func(sample) int64, slack int64) {
		a, b := med(early, get), med(late, get)
		if b > a+slack {
			problems = append(problems, fmt.Sprintf("%s grew from %d to %d after the warm-up (allowed: +%d)", name, a, b, slack))
		}
	}
	if med(early, func(s sample) int64 { return s.heapKiB }) >= 0 {
		heap := med(early, func(s sample) int64 { return s.heapKiB })
		check("live heap (KiB)", func(s sample) int64 { return s.heapKiB }, max(heap/4, 1024))
		// The allocator may keep some freed memory, but not ever more
		anon := med(early, func(s sample) int64 { return s.anonKiB })
		check("anonymous memory (KiB)", func(s sample) int64 { return s.anonKiB }, max(anon/4, 4096))
	} else {
		anon := med(early, func(s sample) int64 { return s.anonKiB })
		check("anonymous memory (KiB)", func(s sample) int64 { return s.anonKiB }, max(anon/10, 2048))
	}
	check("open files", func(s sample) int64 { return int64(s.fds) }, 5)
	check("threads", func(s sample) int64 { return int64(s.threads) }, 2)
	// The store: the stream's limit plus sessions, retained messages and a
	// segment or two
	for _, s := range late {
		if limit := o.streamBytes + o.streamBytes/4 + 16<<20; s.storeBytes > limit {
			problems = append(problems, fmt.Sprintf("the store reached %d bytes, over %d", s.storeBytes, limit))
			break
		}
	}
	return problems
}

func writeResults(o options, samples []sample, sent, missing int, problems []string) error {
	f, err := os.Create(filepath.Join(o.out, "soak.csv"))
	if err != nil {
		return err
	}
	w := csv.NewWriter(f)
	w.Write([]string{"seconds", "rss_kib", "anon_kib", "heap_kib", "fds", "threads", "store_bytes", "mqtt_sent", "js_read", "retained", "ram_bytes"})
	for _, s := range samples {
		w.Write([]string{
			strconv.Itoa(int(s.at.Seconds())), strconv.FormatInt(s.rssKiB, 10), strconv.FormatInt(s.anonKiB, 10), strconv.FormatInt(s.heapKiB, 10),
			strconv.Itoa(s.fds), strconv.Itoa(s.threads), strconv.FormatInt(s.storeBytes, 10),
			strconv.FormatInt(s.mqttSent, 10), strconv.FormatInt(s.jsRead, 10), strconv.FormatInt(s.retained, 10),
			strconv.FormatInt(s.ramBytes, 10),
		})
	}
	w.Flush()
	f.Close()

	var md strings.Builder
	fmt.Fprintf(&md, "## Soak: %s, %s, %s/%s\n\n", o.kind, o.duration, runtime.GOOS, runtime.GOARCH)
	fmt.Fprintf(&md, "%d devices with persistent sessions, %d offline for %s every 20 s; measurements every %s per device\n\n",
		o.devices, o.churn, o.offline, o.measureEvery)
	if len(samples) > 0 {
		first, last := samples[0], samples[len(samples)-1]
		peak := first
		for _, s := range samples {
			if s.anonKiB > peak.anonKiB {
				peak = s
			}
		}
		fmt.Fprintln(&md, "| | First sample | Last sample | Peak |")
		fmt.Fprintln(&md, "|---|---|---|---|")
		fmt.Fprintf(&md, "| RSS (KiB) | %d | %d | |\n", first.rssKiB, last.rssKiB)
		fmt.Fprintf(&md, "| Anonymous memory (KiB) | %d | %d | %d |\n", first.anonKiB, last.anonKiB, peak.anonKiB)
		if last.heapKiB >= 0 {
			peakHeap := int64(0)
			for _, s := range samples {
				peakHeap = max(peakHeap, s.heapKiB)
			}
			fmt.Fprintf(&md, "| Live heap (KiB) | %d | %d | %d |\n", first.heapKiB, last.heapKiB, peakHeap)
		}
		fmt.Fprintf(&md, "| Open files | %d | %d | |\n", first.fds, last.fds)
		fmt.Fprintf(&md, "| Threads | %d | %d | |\n", first.threads, last.threads)
		fmt.Fprintf(&md, "| Store (KiB) | %d | %d | |\n", first.storeBytes>>10, last.storeBytes>>10)
		if last.ramBytes > 0 {
			var peakRAM int64
			for _, s := range samples {
				peakRAM = max(peakRAM, s.ramBytes)
			}
			fmt.Fprintf(&md, "| Files in RAM (KiB) | %d | %d | %d |\n", first.ramBytes>>10, last.ramBytes>>10, peakRAM>>10)
		}
		fmt.Fprintf(&md, "| Retained messages | %d | %d | |\n", first.retained, last.retained)
		fmt.Fprintf(&md, "\nMQTT messages published: %d; read from the stream: %d\n", last.mqttSent, last.jsRead)
	}
	fmt.Fprintf(&md, "\nCommands acknowledged: %d; missing at their device: %d\n\n", sent, missing)
	if len(problems) == 0 {
		fmt.Fprintln(&md, "**Result: pass**")
	} else {
		fmt.Fprintln(&md, "**Result: fail**")
		for _, p := range problems {
			fmt.Fprintf(&md, "- %s\n", p)
		}
	}
	return os.WriteFile(filepath.Join(o.out, "soak.md"), []byte(md.String()), 0o644)
}

// countRetained counts the retained messages, as a new subscriber to # sees them
func countRetained(url string) int64 {
	var n atomic.Int64
	c := mqtt.NewClient(mqtt.NewClientOptions().AddBroker(url).SetClientID(fmt.Sprintf("soak-retained-%d", time.Now().UnixNano())).SetCleanSession(true))
	if t := c.Connect(); !t.WaitTimeout(5*time.Second) || t.Error() != nil {
		return -1
	}
	defer c.Disconnect(100)
	last := atomic.Int64{}
	last.Store(time.Now().UnixNano())
	c.Subscribe("#", 0, func(_ mqtt.Client, m mqtt.Message) {
		if m.Retained() {
			n.Add(1)
			last.Store(time.Now().UnixNano())
		}
	}).WaitTimeout(5 * time.Second)
	for time.Since(time.Unix(0, last.Load())) < time.Second {
		time.Sleep(100 * time.Millisecond)
	}
	return n.Load()
}

// procStatus reads VmRSS, RssAnon and Threads (Linux); elsewhere only the RSS, from ps
func procStatus(pid int) (rss, anon int64, threads int) {
	data, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", pid))
	if err != nil {
		out, err := exec.Command("ps", "-o", "rss=", "-p", strconv.Itoa(pid)).Output()
		if err == nil {
			rss, _ = strconv.ParseInt(strings.TrimSpace(string(out)), 10, 64)
		}
		return rss, rss, 0
	}
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) < 2 {
			continue
		}
		v, _ := strconv.ParseInt(fields[1], 10, 64)
		switch fields[0] {
		case "VmRSS:":
			rss = v
		case "RssAnon:":
			anon = v
		case "Threads:":
			threads = int(v)
		}
	}
	return rss, anon, threads
}

func openFiles(pid int) int {
	entries, err := os.ReadDir(fmt.Sprintf("/proc/%d/fd", pid))
	if err != nil {
		return 0
	}
	return len(entries)
}

func dirSize(dir string) int64 {
	var total int64
	filepath.Walk(dir, func(_ string, info os.FileInfo, err error) error {
		if err == nil && !info.IsDir() {
			total += info.Size()
		}
		return nil
	})
	return total
}
