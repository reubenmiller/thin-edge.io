package conformance

// leaf: the broker under test as a leaf node of a nats-server hub. The leaf
// dials the hub (leafnodes { remotes: [...] }); subjects that clients on one
// side subscribe to receive what clients on the other side publish, queue
// groups span both sides, and a hub client reaches the leaf's JetStream through
// its domain ($JS.<domain>.API). The hub is always nats-server: the broker
// under test when its kind is nats, BROKER_NATS_BIN (or nats-server from PATH)
// otherwise.

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/jwt/v2"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nats.go/jetstream"
	"github.com/nats-io/nkeys"
)

func init() {
	RegisterTier(Tier{
		Name:        "leaf",
		Prefix:      "TestLeaf_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "leaf node of a nats-server hub: interest in both directions, queue groups, deny lists, hub permissions, a stalled hub, reconnect, TLS, credentials, JetStream domain",
	})
}

// hubServer is a nats-server started as the hub, with a leafnode listener.
type hubServer struct {
	bin, dir       string
	port, leafPort int
	conf           string
	cmd            *exec.Cmd
	log            *os.File
}

// hubBin finds the nats-server binary for the hub, or skips the test.
func hubBin(t *testing.T) string {
	t.Helper()
	if broker.Kind == KindNATS {
		return broker.Bin
	}
	if bin := env("BROKER_NATS_BIN"); bin != "" {
		return bin
	}
	if bin, err := exec.LookPath("nats-server"); err == nil {
		return bin
	}
	// In CI a missing hub is a mistake in the workflow, not a reason to pass.
	if env("CI") == "true" {
		t.Fatal("the leaf tier needs nats-server as the hub: set BROKER_NATS_BIN")
	}
	t.Skip("the leaf tier needs nats-server as the hub: set BROKER_NATS_BIN")
	return ""
}

// startHub starts a nats-server hub; leafnodes holds extra settings of its
// leafnodes block, top extra top-level settings. Without top, the hub has
// JetStream in domain "hub".
func startHub(t *testing.T, leafnodes, top string) *hubServer {
	t.Helper()
	h := &hubServer{bin: hubBin(t), dir: t.TempDir()}
	var err error
	if h.port, err = freePort(); err != nil {
		t.Fatal(err)
	}
	if h.leafPort, err = freePort(); err != nil {
		t.Fatal(err)
	}
	if top == "" {
		top = fmt.Sprintf("jetstream { store_dir: %q, domain: hub }\n", filepath.Join(h.dir, "store"))
	}
	h.conf = fmt.Sprintf("server_name: hub\nlisten: 127.0.0.1:%d\n%sleafnodes {\n  listen: 127.0.0.1:%d\n%s}\n",
		h.port, top, h.leafPort, leafnodes)
	h.start(t)
	t.Cleanup(func() {
		h.stop()
		if t.Failed() {
			if log, err := os.ReadFile(filepath.Join(h.dir, "hub.log")); err == nil {
				t.Logf("hub log:\n%s", log)
			}
		}
	})
	return h
}

func (h *hubServer) start(t *testing.T) {
	t.Helper()
	path := filepath.Join(h.dir, "hub.conf")
	if err := os.WriteFile(path, []byte(h.conf), 0o600); err != nil {
		t.Fatal(err)
	}
	var err error
	if h.log, err = os.OpenFile(filepath.Join(h.dir, "hub.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644); err != nil {
		t.Fatal(err)
	}
	h.cmd = exec.Command(h.bin, "-c", path)
	h.cmd.Stdout, h.cmd.Stderr = h.log, h.log
	if err := h.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	for _, p := range []int{h.port, h.leafPort} {
		if err := waitPort(p, 15*time.Second); err != nil {
			h.stop()
			t.Fatalf("hub did not open port %d: %v", p, err)
		}
	}
}

func (h *hubServer) stop() {
	if h.cmd == nil {
		return
	}
	_ = h.cmd.Process.Signal(os.Interrupt)
	done := make(chan struct{})
	go func() { _ = h.cmd.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		_ = h.cmd.Process.Kill()
		<-done
	}
	h.cmd = nil
	h.log.Close()
}

func (h *hubServer) url() string     { return fmt.Sprintf("nats://127.0.0.1:%d", h.port) }
func (h *hubServer) leafURL() string { return fmt.Sprintf("nats://127.0.0.1:%d", h.leafPort) }

func (h *hubServer) connect(t *testing.T, opts ...nats.Option) *nats.Conn {
	t.Helper()
	opts = append(opts, nats.Timeout(5*time.Second), nats.MaxReconnects(-1), nats.ReconnectWait(100*time.Millisecond))
	nc, err := nats.Connect(h.url(), opts...)
	if err != nil {
		t.Fatalf("connect to the hub: %v", err)
	}
	t.Cleanup(nc.Close)
	return nc
}

// startLeaf starts the broker under test with a leafnodes block holding one
// remote; remote is the inside of the remote's map, extra more top-level
// settings.
func startLeaf(t *testing.T, remote, extra string) *Broker {
	t.Helper()
	return startBroker(t, fmt.Sprintf("leafnodes {\n  reconnect: \"1s\"\n  remotes: [ { %s } ]\n}\n%s", remote, extra), "")
}

// waitFlow waits until a message published on one connection reaches a
// subscriber on the other, in both directions, which shows the leaf
// connection is up and has exchanged interest.
func waitFlow(t *testing.T, leaf, hub *nats.Conn) {
	t.Helper()
	waitOneWay(t, hub, leaf, "to the hub")
	waitOneWay(t, leaf, hub, "to the leaf")
}

func waitOneWay(t *testing.T, from, to *nats.Conn, what string) {
	t.Helper()
	subject := uniq("flow.")
	sub, err := to.SubscribeSync(subject)
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Unsubscribe()
	if err := to.Flush(); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(deadline) {
		if err := from.Publish(subject, []byte("ping")); err != nil {
			t.Fatal(err)
		}
		if _, err := sub.NextMsg(200 * time.Millisecond); err == nil {
			return
		}
	}
	t.Fatalf("no message got through %s within 15s", what)
}

// expectNone checks that sub gets nothing for a while.
func expectNone(t *testing.T, sub *nats.Subscription, wait time.Duration) {
	t.Helper()
	if msg, err := sub.NextMsg(wait); err == nil {
		t.Fatalf("unexpected message on %s: %q", msg.Subject, msg.Data)
	}
}

func TestLeaf_MessagesFlowBothWays(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)

	// hub to leaf, through a wildcard, with headers and a reply subject
	lsub, _ := lnc.SubscribeSync("down.*.cmd")
	lnc.Flush()
	waitOneWay(t, hnc, lnc, "to the leaf after a new subscription")
	msg := nats.NewMsg("down.dev1.cmd")
	msg.Header.Set("X-Test", "hub")
	msg.Reply = "answer.here"
	msg.Data = []byte("restart")
	if err := hnc.PublishMsg(msg); err != nil {
		t.Fatal(err)
	}
	got, err := lsub.NextMsg(5 * time.Second)
	if err != nil {
		t.Fatalf("leaf did not get the hub's message: %v", err)
	}
	if got.Subject != "down.dev1.cmd" || string(got.Data) != "restart" || got.Reply != "answer.here" || got.Header.Get("X-Test") != "hub" {
		t.Fatalf("leaf got subject %q reply %q header %q data %q", got.Subject, got.Reply, got.Header.Get("X-Test"), got.Data)
	}

	// leaf to hub, without headers, many messages in order
	hsub, _ := hnc.SubscribeSync("up.>")
	hnc.Flush()
	waitOneWay(t, lnc, hnc, "to the hub after a new subscription")
	for i := 0; i < 100; i++ {
		lnc.Publish(fmt.Sprintf("up.dev1.m.%d", i), []byte(fmt.Sprint(i)))
	}
	for i := 0; i < 100; i++ {
		got, err := hsub.NextMsg(5 * time.Second)
		if err != nil {
			t.Fatalf("hub got %d of 100 messages: %v", i, err)
		}
		if got.Subject != fmt.Sprintf("up.dev1.m.%d", i) || string(got.Data) != fmt.Sprint(i) || len(got.Header) != 0 {
			t.Fatalf("message %d: subject %q data %q header %v", i, got.Subject, got.Data, got.Header)
		}
	}
	// messages from the hub are not sent back to it
	expectNone(t, hsub, 300*time.Millisecond)
}

func TestLeaf_MQTTClientsOnTheLeaf(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)

	o := mqtt.NewClientOptions().AddBroker(leaf.MQTTURL()).SetClientID("leaf-mqtt").
		SetProtocolVersion(4).SetAutoReconnect(false).SetConnectTimeout(5 * time.Second)
	c := mqtt.NewClient(o)
	if tok := c.Connect(); !tok.WaitTimeout(10*time.Second) || tok.Error() != nil {
		t.Fatalf("mqtt connect to the leaf: %v", tok.Error())
	}
	defer c.Disconnect(100)
	got := make(chan mqtt.Message, 10)
	if tok := c.Subscribe("te/device/+/cmd/#", 1, func(_ mqtt.Client, m mqtt.Message) { got <- m }); !tok.WaitTimeout(5*time.Second) || tok.Error() != nil {
		t.Fatalf("mqtt subscribe: %v", tok.Error())
	}

	// A command published by a NATS client of the hub reaches the MQTT subscriber.
	deadline := time.Now().Add(10 * time.Second)
	var m mqtt.Message
	for m == nil && time.Now().Before(deadline) {
		hnc.Publish("te.device.child1.cmd.restart", []byte("go"))
		select {
		case m = <-got:
		case <-time.After(200 * time.Millisecond):
		}
	}
	if m == nil {
		t.Fatal("the MQTT subscriber on the leaf got nothing from the hub")
	}
	if m.Topic() != "te/device/child1/cmd/restart" || string(m.Payload()) != "go" {
		t.Fatalf("MQTT subscriber got %q %q", m.Topic(), m.Payload())
	}

	// What an MQTT client of the leaf publishes reaches NATS subscribers of the hub.
	hsub, _ := hnc.SubscribeSync("te.device.main.m.>")
	hnc.Flush()
	deadline = time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		c.Publish("te/device/main/m/env", 1, false, `{"temp":21}`).WaitTimeout(5 * time.Second)
		if hm, err := hsub.NextMsg(200 * time.Millisecond); err == nil {
			if hm.Subject != "te.device.main.m.env" || string(hm.Data) != `{"temp":21}` {
				t.Fatalf("hub got %q %q", hm.Subject, hm.Data)
			}
			return
		}
	}
	t.Fatal("the hub got nothing from the MQTT publisher on the leaf")
}

func TestLeaf_RequestReplyBothWays(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	hnc.Subscribe("svc.hub", func(m *nats.Msg) { m.Respond(append([]byte("hub:"), m.Data...)) })
	lnc.Subscribe("svc.leaf", func(m *nats.Msg) { m.Respond(append([]byte("leaf:"), m.Data...)) })
	hnc.Flush()
	lnc.Flush()
	waitFlow(t, lnc, hnc)

	resp, err := lnc.Request("svc.hub", []byte("a"), 5*time.Second)
	if err != nil || string(resp.Data) != "hub:a" {
		t.Fatalf("leaf to hub request: %v %q", err, respData(resp))
	}
	resp, err = hnc.Request("svc.leaf", []byte("b"), 5*time.Second)
	if err != nil || string(resp.Data) != "leaf:b" {
		t.Fatalf("hub to leaf request: %v %q", err, respData(resp))
	}
	// Nobody on either side: both report no responders at once
	if _, err := lnc.Request(uniq("svc.none."), nil, 3*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("leaf request without responders: %v, want no responders", err)
	}
	if _, err := hnc.Request(uniq("svc.none."), nil, 3*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("hub request without responders: %v, want no responders", err)
	}
}

func respData(m *nats.Msg) []byte {
	if m == nil {
		return nil
	}
	return m.Data
}

func TestLeaf_InterestFollowsSubscriptions(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)

	for _, side := range []struct {
		name          string
		responder, rq *nats.Conn
	}{{"leaf responder", lnc, hnc}, {"hub responder", hnc, lnc}} {
		subject := uniq("svc.interest.")
		sub, err := side.responder.Subscribe(subject+".*", func(m *nats.Msg) { m.Respond([]byte("ok")) })
		if err != nil {
			t.Fatal(err)
		}
		side.responder.Flush()
		if !eventually(5*time.Second, func() bool {
			_, err := side.rq.Request(subject+".x", nil, time.Second)
			return err == nil
		}) {
			t.Fatalf("%s: requests across the leaf connection are not answered", side.name)
		}
		sub.Unsubscribe()
		side.responder.Flush()
		if !eventually(5*time.Second, func() bool {
			_, err := side.rq.Request(subject+".x", nil, time.Second)
			return errors.Is(err, nats.ErrNoResponders)
		}) {
			t.Fatalf("%s: interest is not withdrawn after unsubscribing", side.name)
		}
	}
}

func eventually(d time.Duration, ok func() bool) bool {
	deadline := time.Now().Add(d)
	for time.Now().Before(deadline) {
		if ok() {
			return true
		}
		time.Sleep(100 * time.Millisecond)
	}
	return false
}

func TestLeaf_QueueGroupsSpanBothSides(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)

	var onHub, onLeaf atomic.Int64
	hq, _ := hnc.QueueSubscribe("work.items", "workers", func(*nats.Msg) { onHub.Add(1) })
	lq, _ := lnc.QueueSubscribe("work.items", "workers", func(*nats.Msg) { onLeaf.Add(1) })
	hnc.Flush()
	lnc.Flush()
	// a plain subscriber on the hub gets every message as well
	var plain atomic.Int64
	hnc.Subscribe("work.items", func(*nats.Msg) { plain.Add(1) })
	hnc.Flush()
	waitFlow(t, lnc, hnc)

	settle := func() { time.Sleep(500 * time.Millisecond) }
	check := func(what string, wantHub, wantLeaf, wantPlain int64) {
		t.Helper()
		settle()
		if onHub.Load() != wantHub || onLeaf.Load() != wantLeaf || plain.Load() != wantPlain {
			t.Fatalf("%s: queue members got %d on the hub and %d on the leaf, the plain subscriber %d; want %d, %d, %d",
				what, onHub.Load(), onLeaf.Load(), plain.Load(), wantHub, wantLeaf, wantPlain)
		}
	}
	publish := func(nc *nats.Conn) {
		for i := 0; i < 20; i++ {
			nc.Publish("work.items", []byte("x"))
		}
		nc.Flush()
	}

	// Each side prefers its own member; each message goes to one member only.
	publish(hnc)
	check("published on the hub", 20, 0, 20)
	publish(lnc)
	check("published on the leaf", 20, 20, 40)

	// Without a member on the leaf, its messages go to the hub's member.
	lq.Unsubscribe()
	lnc.Flush()
	time.Sleep(300 * time.Millisecond)
	publish(lnc)
	check("published on the leaf, no member there", 40, 20, 60)

	// Without a member on the hub, its messages go to the leaf's member.
	lnc.QueueSubscribe("work.items", "workers", func(*nats.Msg) { onLeaf.Add(1) })
	lnc.Flush()
	hq.Unsubscribe()
	hnc.Flush()
	time.Sleep(500 * time.Millisecond)
	publish(hnc)
	check("published on the hub, no member there", 40, 40, 80)
}

func TestLeaf_DenyImportsAndExports(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf(`url: %q, deny_imports: ["secret.in.>"], deny_exports: ["secret.out.>"]`, hub.leafURL()), "")
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)

	in, _ := lnc.SubscribeSync("secret.in.x")
	inAll, _ := lnc.SubscribeSync("secret.>")
	out, _ := hnc.SubscribeSync("secret.out.x")
	outAll, _ := hnc.SubscribeSync("secret.>")
	lnc.Flush()
	hnc.Flush()
	waitFlow(t, lnc, hnc)

	hnc.Publish("secret.in.x", []byte("denied import"))
	hnc.Publish("secret.ok", []byte("hub ok"))
	lnc.Publish("secret.out.x", []byte("denied export"))
	lnc.Publish("secret.fine", []byte("leaf ok"))
	hnc.Flush()
	lnc.Flush()

	if got := collect(inAll, 3); got != "secret.fine,secret.ok,secret.out.x" {
		t.Fatalf("leaf secret.> subscriber got %s", got)
	}
	if got := collect(outAll, 3); got != "secret.fine,secret.in.x,secret.ok" {
		t.Fatalf("hub secret.> subscriber got %s", got)
	}
	expectNone(t, in, 300*time.Millisecond)
	expectNone(t, out, 300*time.Millisecond)
	expectNone(t, inAll, 300*time.Millisecond)
	expectNone(t, outAll, 300*time.Millisecond)
}

// collect reads up to n messages and returns their subjects, sorted and
// joined by commas.
func collect(sub *nats.Subscription, n int) string {
	var got []string
	for len(got) < n {
		m, err := sub.NextMsg(5 * time.Second)
		if err != nil {
			break
		}
		got = append(got, m.Subject)
	}
	sort.Strings(got)
	return strings.Join(got, ",")
}

func msgSubject(m *nats.Msg) string {
	if m == nil {
		return "<none>"
	}
	return m.Subject
}

func TestLeaf_ReconnectsAndResendsInterest(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	lnc := mustNATS(t, leaf)
	lsub, _ := lnc.SubscribeSync("cmd.leaf")
	lnc.Flush()
	hnc := hub.connect(t)
	waitFlow(t, lnc, hnc)

	hub.stop()
	time.Sleep(500 * time.Millisecond)
	// the leaf keeps serving its own clients while the hub is away
	roundTrip(t, lnc, uniq("local."))
	hub.start(t)

	if err := hnc.FlushTimeout(10 * time.Second); err != nil {
		t.Fatalf("hub client did not reconnect: %v", err)
	}
	waitFlow(t, lnc, hnc)
	// a subscription made before the hub went away receives again
	hnc.Publish("cmd.leaf", []byte("after restart"))
	if m, err := lsub.NextMsg(5 * time.Second); err != nil || string(m.Data) != "after restart" {
		t.Fatalf("subscription from before the hub restart: %v", err)
	}
}

// The hub gives a permission-limited leaf user its permissions; the leaf keeps
// to them, so local subscriptions and publishes outside them do not get the
// connection closed as a protocol violation.
func TestLeaf_HubPermissions(t *testing.T) {
	requireTier(t, "leaf")
	top := `authorization { users: [
  {user: leaf, password: pw, permissions: {publish: {allow: ["up.>"], deny: ["up.private.>"]}, subscribe: {allow: ["down.>"]}}},
  {user: app, password: pw}
] }
`
	hub := startHub(t, "", top)
	leaf := startLeaf(t, fmt.Sprintf("url: \"nats://leaf:pw@127.0.0.1:%d\"", hub.leafPort), "")
	hnc := hub.connect(t, nats.UserInfo("app", "pw"))
	lnc := mustNATS(t, leaf)

	// Local subscriptions outside the leaf user's permissions, literal and wildcard
	for _, s := range []string{"other.x", "_INBOX.foo.>", "te.>"} {
		if _, err := lnc.SubscribeSync(s); err != nil {
			t.Fatal(err)
		}
	}
	down, _ := lnc.SubscribeSync("down.x")
	lnc.Flush()
	up, _ := hnc.SubscribeSync("up.>")
	other, _ := hnc.SubscribeSync("other.>")
	hnc.Flush()

	// hub to leaf, within the permissions
	deadline := time.Now().Add(15 * time.Second)
	var m *nats.Msg
	for m == nil && time.Now().Before(deadline) {
		hnc.Publish("down.x", []byte("cmd"))
		m, _ = down.NextMsg(200 * time.Millisecond)
	}
	if m == nil {
		t.Fatal("down.x did not reach the leaf")
	}
	// leaf to hub, within the permissions; what is outside them is not sent
	deadline = time.Now().Add(15 * time.Second)
	m = nil
	for m == nil && time.Now().Before(deadline) {
		lnc.Publish("other.y", []byte("not allowed"))
		lnc.Publish("up.private.y", []byte("denied"))
		lnc.Publish("up.y", []byte("ok"))
		m, _ = up.NextMsg(200 * time.Millisecond)
	}
	if m == nil {
		t.Fatal("up.y did not reach the hub")
	}
	if m.Subject != "up.y" {
		t.Fatalf("hub got %q, want up.y", m.Subject)
	}
	expectNone(t, other, 300*time.Millisecond)

	// The connection stays up: the hub saw no violation and did not close it
	time.Sleep(2 * time.Second)
	for {
		m, err := up.NextMsg(50 * time.Millisecond)
		if err != nil {
			break
		}
		if m.Subject != "up.y" {
			t.Fatalf("hub got %q, which the leaf user may not publish", m.Subject)
		}
	}
	lnc.Publish("up.later", []byte("still up"))
	if m, err := up.NextMsg(5 * time.Second); err != nil || m.Subject != "up.later" {
		t.Fatalf("up.later did not reach the hub: %v", err)
	}
	log, err := os.ReadFile(filepath.Join(hub.dir, "hub.log"))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(log), "Violation") {
		t.Fatalf("the hub reported a violation:\n%s", log)
	}
	// (a connection without "Remote:" is the harness waiting for the port)
	for _, line := range strings.Split(string(log), "\n") {
		if strings.Contains(line, "Leafnode connection closed") && strings.Contains(line, "Remote:") {
			t.Fatalf("the hub closed the leaf connection:\n%s", log)
		}
	}
}

// A hub that stops reading (a hung hub, a half-open connection) is dropped
// after the write deadline (10s in nats-server), and the leaf connects again;
// its local clients are served all along. The hub is a fake that sends INFO,
// asks for everything and then reads nothing.
func TestLeaf_StalledHubIsDropped(t *testing.T) {
	requireTier(t, "leaf")
	hubBin(t) // only for the tier's skip and CI rules
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	conns := make(chan net.Conn, 4)
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				close(conns)
				return
			}
			conns <- c
		}
	}()
	leaf := startLeaf(t, fmt.Sprintf("url: \"nats://%s\"", ln.Addr()), "")

	accept := func(within time.Duration) net.Conn {
		t.Helper()
		select {
		case c, ok := <-conns:
			if !ok {
				t.Fatal("listener closed")
			}
			return c
		case <-time.After(within):
			return nil
		}
	}
	hub := accept(15 * time.Second)
	if hub == nil {
		t.Fatal("the leaf did not connect to the hub")
	}
	defer hub.Close()
	hub.(*net.TCPConn).SetReadBuffer(4096)
	fmt.Fprintf(hub, "INFO {\"server_id\":\"NFAKEHUB\",\"server_name\":\"fake\",\"version\":\"2.15.3\",\"proto\":1,\"headers\":true,\"max_payload\":1048576,\"client_id\":7,\"leafnode_urls\":[]}\r\n")
	r := bufio.NewReader(hub)
	hub.SetReadDeadline(time.Now().Add(10 * time.Second))
	for {
		line, err := r.ReadString('\n')
		if err != nil {
			t.Fatalf("no CONNECT from the leaf: %v", err)
		}
		if strings.HasPrefix(line, "CONNECT ") {
			break
		}
	}
	fmt.Fprintf(hub, "LS+ >\r\n")
	time.Sleep(300 * time.Millisecond)

	// Far more than the connection takes
	lnc := mustNATS(t, leaf)
	payload := make([]byte, 100_000)
	for i := 0; i < 300; i++ {
		if err := lnc.Publish("big.x", payload); err != nil {
			t.Fatal(err)
		}
	}
	if err := lnc.FlushTimeout(10 * time.Second); err != nil {
		t.Fatalf("the leaf stopped serving its clients: %v", err)
	}
	started := time.Now()
	roundTrip(t, lnc, uniq("local."))

	again := accept(30 * time.Second)
	if again == nil {
		t.Fatal("the leaf kept the stalled connection for 30s")
	}
	defer again.Close()
	t.Logf("the leaf connected again %v after the stall", time.Since(started).Round(time.Second))
	roundTrip(t, lnc, uniq("local."))
}

func TestLeaf_UserPassword(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "  authorization { user: leaf, password: s3cret }\n", "")
	bad := startLeaf(t, fmt.Sprintf("url: \"nats://leaf:wrong@127.0.0.1:%d\"", hub.leafPort), "")
	good := startLeaf(t, fmt.Sprintf("url: \"nats://leaf:s3cret@127.0.0.1:%d\"", hub.leafPort), "")
	hnc := hub.connect(t)
	waitFlow(t, mustNATS(t, good), hnc)

	sub, _ := hnc.SubscribeSync("bad.>")
	hnc.Flush()
	bnc := mustNATS(t, bad)
	for i := 0; i < 10; i++ {
		bnc.Publish("bad.x", nil)
		time.Sleep(100 * time.Millisecond)
	}
	expectNone(t, sub, 500*time.Millisecond)
}

func TestLeaf_TLS(t *testing.T) {
	requireTier(t, "leaf")
	p := certs(t)
	hub := startHub(t, fmt.Sprintf("  tls { cert_file: %q, key_file: %q, ca_file: %q, verify: true }\n", p.server, p.serverKey, p.ca), "")
	leaf := startLeaf(t, fmt.Sprintf("url: \"tls://127.0.0.1:%d\", tls: { cert_file: %q, key_file: %q, ca_file: %q }",
		hub.leafPort, p.client, p.clientKey, p.ca), "")
	// without a client certificate the hub refuses the leaf
	noCert := startLeaf(t, fmt.Sprintf("url: \"tls://127.0.0.1:%d\", tls: { ca_file: %q }", hub.leafPort, p.ca), "")
	hnc := hub.connect(t)
	waitFlow(t, mustNATS(t, leaf), hnc)

	sub, _ := hnc.SubscribeSync("nocert.>")
	hnc.Flush()
	nnc := mustNATS(t, noCert)
	for i := 0; i < 10; i++ {
		nnc.Publish("nocert.x", nil)
		time.Sleep(100 * time.Millisecond)
	}
	expectNone(t, sub, 500*time.Millisecond)
}

// operatorSetup writes a hub configuration in operator mode with one account,
// and credentials for a leaf user and a hub client user of that account.
func operatorSetup(t *testing.T) (top, leafCreds, clientCreds string) {
	t.Helper()
	dir := t.TempDir()
	op, _ := nkeys.CreateOperator()
	opPub, _ := op.PublicKey()
	opClaims := jwt.NewOperatorClaims(opPub)
	opClaims.Name = "test-operator"

	sys, _ := nkeys.CreateAccount()
	sysPub, _ := sys.PublicKey()
	sysClaims := jwt.NewAccountClaims(sysPub)
	sysClaims.Name = "SYS"
	opClaims.SystemAccount = sysPub
	opJWT, err := opClaims.Encode(op)
	if err != nil {
		t.Fatal(err)
	}
	sysJWT, err := sysClaims.Encode(op)
	if err != nil {
		t.Fatal(err)
	}

	acc, _ := nkeys.CreateAccount()
	accPub, _ := acc.PublicKey()
	accClaims := jwt.NewAccountClaims(accPub)
	accClaims.Name = "DEVICES"
	accJWT, err := accClaims.Encode(op)
	if err != nil {
		t.Fatal(err)
	}

	user := func(name string) string {
		u, _ := nkeys.CreateUser()
		uPub, _ := u.PublicKey()
		claims := jwt.NewUserClaims(uPub)
		claims.Name = name
		ujwt, err := claims.Encode(acc)
		if err != nil {
			t.Fatal(err)
		}
		seed, _ := u.Seed()
		creds, err := jwt.FormatUserConfig(ujwt, seed)
		if err != nil {
			t.Fatal(err)
		}
		path := filepath.Join(dir, name+".creds")
		if err := os.WriteFile(path, creds, 0o600); err != nil {
			t.Fatal(err)
		}
		return path
	}
	top = fmt.Sprintf("operator: %s\nsystem_account: %s\nresolver: MEMORY\nresolver_preload: {\n  %s: %s\n  %s: %s\n}\n",
		opJWT, sysPub, sysPub, sysJWT, accPub, accJWT)
	return top, user("leaf"), user("client")
}

func TestLeaf_Credentials(t *testing.T) {
	requireTier(t, "leaf")
	top, leafCreds, clientCreds := operatorSetup(t)
	hub := startHub(t, "", top)
	leaf := startLeaf(t, fmt.Sprintf("url: %q, credentials: %q", hub.leafURL(), leafCreds), "")
	hnc := hub.connect(t, nats.UserCredentials(clientCreds))
	waitFlow(t, mustNATS(t, leaf), hnc)

	// A leaf without credentials is refused by a hub in operator mode.
	anon := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()), "")
	sub, _ := hnc.SubscribeSync("anon.>")
	hnc.Flush()
	anc := mustNATS(t, anon)
	for i := 0; i < 10; i++ {
		anc.Publish("anon.x", nil)
		time.Sleep(100 * time.Millisecond)
	}
	expectNone(t, sub, 500*time.Millisecond)
}

func TestLeaf_JetStreamDomain(t *testing.T) {
	requireTier(t, "leaf")
	hub := startHub(t, "", "")
	leafDir := t.TempDir()
	leaf := startLeaf(t, fmt.Sprintf("url: %q", hub.leafURL()),
		fmt.Sprintf("jetstream { store_dir: %q, domain: dev1 }\n", filepath.Join(leafDir, "js")))
	hnc := hub.connect(t)
	lnc := mustNATS(t, leaf)
	waitFlow(t, lnc, hnc)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	// The device creates a stream and stores messages locally.
	ljs, err := jetstream.New(lnc)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := ljs.CreateStream(ctx, jetstream.StreamConfig{Name: "DEV", Subjects: []string{"dev.>"}, Storage: jetstream.FileStorage}); err != nil {
		t.Fatalf("create the stream on the leaf: %v", err)
	}
	for i := 0; i < 3; i++ {
		if _, err := ljs.Publish(ctx, fmt.Sprintf("dev.m.%d", i), []byte(fmt.Sprint(i))); err != nil {
			t.Fatalf("publish on the leaf: %v", err)
		}
	}
	// The local API answers once, not also through the hub.
	info, err := ljs.Stream(ctx, "DEV")
	if err != nil {
		t.Fatalf("stream info on the leaf: %v", err)
	}
	if info.CachedInfo().State.Msgs != 3 {
		t.Fatalf("leaf stream holds %d messages, want 3", info.CachedInfo().State.Msgs)
	}

	// $JS.API requests of the leaf's clients are answered by the leaf alone.
	inbox := nats.NewInbox()
	replies, _ := lnc.SubscribeSync(inbox)
	if err := lnc.PublishRequest("$JS.API.STREAM.NAMES", inbox, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := replies.NextMsg(5 * time.Second); err != nil {
		t.Fatalf("no answer to $JS.API.STREAM.NAMES on the leaf: %v", err)
	}
	expectNone(t, replies, time.Second)

	// A hub client reaches the stream through the leaf's domain.
	hjs, err := jetstream.NewWithDomain(hnc, "dev1")
	if err != nil {
		t.Fatal(err)
	}
	var s jetstream.Stream
	if !eventually(10*time.Second, func() bool {
		s, err = hjs.Stream(ctx, "DEV")
		return err == nil
	}) {
		t.Fatalf("stream info through domain dev1: %v", err)
	}
	if s.CachedInfo().State.Msgs != 3 {
		t.Fatalf("stream seen from the hub holds %d messages, want 3", s.CachedInfo().State.Msgs)
	}
	c, err := s.CreateOrUpdateConsumer(ctx, jetstream.ConsumerConfig{Durable: "hub-reader", AckPolicy: jetstream.AckExplicitPolicy})
	if err != nil {
		t.Fatalf("create a consumer through the domain: %v", err)
	}
	var got []string
	for len(got) < 3 {
		batch, err := c.Fetch(3-len(got), jetstream.FetchMaxWait(5*time.Second))
		if err != nil {
			t.Fatalf("fetch through the domain: %v", err)
		}
		n := 0
		for m := range batch.Messages() {
			if want := "dev.m." + string(m.Data()); m.Subject() != want {
				t.Fatalf("message fetched through the domain has subject %q, want %q", m.Subject(), want)
			}
			got = append(got, string(m.Data()))
			if err := m.DoubleAck(ctx); err != nil {
				t.Fatalf("ack through the leaf connection: %v", err)
			}
			n++
		}
		if n == 0 {
			t.Fatalf("fetch through the domain returned nothing after %v", got)
		}
	}
	if strings.Join(got, ",") != "0,1,2" {
		t.Fatalf("hub read %v from the leaf's stream, want 0,1,2", got)
	}
	ci, err := c.Info(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if ci.NumAckPending != 0 || ci.AckFloor.Stream != 3 {
		t.Fatalf("consumer after acks: %d pending, ack floor %d", ci.NumAckPending, ci.AckFloor.Stream)
	}
	// The hub's own JetStream is unaffected.
	if _, err := jetstream.New(hnc); err != nil {
		t.Fatal(err)
	}
	hubJS, _ := jetstream.New(hnc)
	if _, err := hubJS.Stream(ctx, "DEV"); !errors.Is(err, jetstream.ErrStreamNotFound) {
		t.Fatalf("hub's own JetStream: %v, want stream not found", err)
	}
}
