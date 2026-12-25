package conformance

// Hostile and malformed input: a client that sends garbage, claims more
// than it sends, or breaks the protocol loses its own connection, and the
// broker keeps serving everyone else. The fuzz targets in
// crates/core/tedge_broker/fuzz look for crashes in the same parsers; these
// tests pin down what a client sees.

import (
	"bufio"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:        "robust",
		Prefix:      "TestRobust_",
		Kinds:       NATSKinds,
		Description: "NATS clients that send garbage, oversized or unfinished operations lose only their own connection",
	})
	RegisterTier(Tier{
		Name:        "mqtt-robust",
		Prefix:      "TestMQTTRobust_",
		Kinds:       MQTTKinds,
		UsesMQTT:    true,
		Description: "MQTT clients that send malformed or unfinished packets lose only their own connection",
	})
}

// rawConn is a TCP connection that speaks the protocol by hand.
type rawConn struct {
	t    *testing.T
	conn net.Conn
	r    *bufio.Reader
}

func dialRaw(t *testing.T, port int) *rawConn {
	t.Helper()
	conn, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), 5*time.Second)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	t.Cleanup(func() { conn.Close() })
	return &rawConn{t: t, conn: conn, r: bufio.NewReader(conn)}
}

func (c *rawConn) send(data []byte) {
	c.t.Helper()
	c.conn.SetWriteDeadline(time.Now().Add(5 * time.Second))
	if _, err := c.conn.Write(data); err != nil {
		c.t.Fatalf("write: %v", err)
	}
}

// line reads one protocol line.
func (c *rawConn) line() string {
	c.t.Helper()
	c.conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	l, err := c.r.ReadString('\n')
	if err != nil {
		c.t.Fatalf("read line: %v (got %q)", err, l)
	}
	return strings.TrimRight(l, "\r\n")
}

// closedAfter reads until the broker closes the connection and returns what
// it sent before; it fails the test if the connection stays open.
func (c *rawConn) closedAfter(timeout time.Duration) string {
	c.t.Helper()
	c.conn.SetReadDeadline(time.Now().Add(timeout))
	data, err := io.ReadAll(c.r)
	var ne net.Error
	if errors.As(err, &ne) && ne.Timeout() {
		c.t.Fatalf("the broker kept the connection open (got %q)", data)
	}
	return string(data)
}

// packet reads one MQTT packet: its first byte and its body.
func (c *rawConn) packet() (byte, []byte) {
	c.t.Helper()
	c.conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	first, err := c.r.ReadByte()
	if err != nil {
		c.t.Fatalf("read packet: %v", err)
	}
	// The remaining length is a varint, as those of encoding/binary
	n, err := binary.ReadUvarint(c.r)
	if err != nil {
		c.t.Fatalf("read packet length: %v", err)
	}
	body := make([]byte, n)
	if _, err := io.ReadFull(c.r, body); err != nil {
		c.t.Fatalf("read packet: %v", err)
	}
	return first, body
}

// natsHandshake reads INFO and sends CONNECT.
func natsHandshake(t *testing.T) *rawConn {
	t.Helper()
	c := dialRaw(t, broker.Port)
	if l := c.line(); !strings.HasPrefix(l, "INFO ") {
		t.Fatalf("expected INFO, got %q", l)
	}
	c.send([]byte("CONNECT {\"verbose\":false,\"pedantic\":false}\r\nPING\r\n"))
	if l := c.line(); l != "PONG" {
		t.Fatalf("expected PONG, got %q", l)
	}
	return c
}

// natsStillServes checks that a well-behaved client can still exchange messages.
func natsStillServes(t *testing.T) {
	t.Helper()
	nc := connectNATS(t)
	subject := uniq("robust.ok.")
	sub, err := nc.SubscribeSync(subject)
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Publish(subject, []byte("ok")); err != nil {
		t.Fatal(err)
	}
	if m, err := sub.NextMsg(5 * time.Second); err != nil || string(m.Data) != "ok" {
		t.Fatalf("the broker stopped serving other clients: %v", err)
	}
}

func expectErrAndClose(t *testing.T, c *rawConn, want string) {
	t.Helper()
	rest := c.closedAfter(5 * time.Second)
	if !strings.Contains(rest, "-ERR") || !strings.Contains(strings.ToLower(rest), strings.ToLower(want)) {
		t.Fatalf("expected -ERR %q and a closed connection, got %q", want, rest)
	}
}

func TestRobust_UnknownOperationClosesOnlyThatConnection(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	c.send([]byte("\x00\xffGARBAGE here\r\n"))
	expectErrAndClose(t, c, "Unknown Protocol Operation")
	natsStillServes(t)
}

func TestRobust_PayloadAboveTheLimitIsRefusedBeforeItArrives(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	// Both brokers allow 1 MB by default; nothing of the payload is sent.
	c.send([]byte("PUB robust.big 67108864\r\n"))
	expectErrAndClose(t, c, "Maximum Payload Violation")
	natsStillServes(t)
}

func TestRobust_OverlongControlLineIsRefused(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	c.send([]byte("SUB robust." + strings.Repeat("a", 8192)))
	expectErrAndClose(t, c, "Maximum Control Line Exceeded")
	natsStillServes(t)
}

func TestRobust_InvalidSubjectsAreRefusedAndTheConnectionStays(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	// nats.go closes the connection for good on the error a pedantic client gets
	c.send([]byte("PUB robust..empty 1\r\nx\r\nPING\r\n"))
	if l := c.line(); l != "PONG" {
		t.Fatalf("PUB with an empty token: got %q", l)
	}
	c.send([]byte("CONNECT {\"verbose\":false,\"pedantic\":true}\r\nPUB robust..empty 1\r\nx\r\nPING\r\n"))
	if l := c.line(); l != "-ERR 'Invalid Publish Subject'" {
		t.Fatalf("PUB with an empty token: got %q", l)
	}
	if l := c.line(); l != "PONG" {
		t.Fatalf("after an invalid PUB: expected PONG, got %q", l)
	}
	c.send([]byte("SUB robust..empty 1\r\nPING\r\n"))
	if l := c.line(); l != "-ERR 'Invalid Subject'" {
		t.Fatalf("SUB with an empty token: got %q", l)
	}
	if l := c.line(); l != "PONG" {
		t.Fatalf("after an invalid SUB: expected PONG, got %q", l)
	}
}

// Replies to the JetStream API and to requests between accounts are the
// broker's: as a reply subject they would make it publish there.
func TestRobust_ReservedReplySubjectsAreRefused(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	for _, reply := range []string{"$JS.ACK.x", "_R_.x"} {
		c.send([]byte("PUB robust.reply " + reply + " 1\r\nx\r\nPING\r\n"))
		if l := c.line(); !strings.Contains(l, "Permissions Violation for Publish with Reply of") {
			t.Fatalf("reply %s: got %q", reply, l)
		}
		if l := c.line(); l != "PONG" {
			t.Fatalf("expected PONG, got %q", l)
		}
	}
}

// A client that did not announce support for headers gets the message without
// them, rather than an HMSG it can not parse.
func TestRobust_HeadersAreRemovedForClientsWithoutThem(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t) // its CONNECT has no "headers"
	subject := uniq("robust.headers.")
	c.send([]byte("SUB " + subject + " 1\r\nPING\r\n"))
	if l := c.line(); l != "PONG" {
		t.Fatalf("expected PONG, got %q", l)
	}
	nc := connectNATS(t)
	m := nats.NewMsg(subject)
	m.Header.Set("A", "b")
	m.Data = []byte("hi")
	if err := nc.PublishMsg(m); err != nil {
		t.Fatal(err)
	}
	nc.Flush()
	if l := c.line(); l != "MSG "+subject+" 1 2" {
		t.Fatalf("got %q", l)
	}
	if l := c.line(); l != "hi" {
		t.Fatalf("got payload %q", l)
	}
}

// UNSUB with a limit counts the messages delivered before it.
func TestRobust_UnsubscribeLimitCountsEarlierMessages(t *testing.T) {
	requireTier(t, "robust")
	c := natsHandshake(t)
	s := uniq("robust.unsub.")
	pub := "PUB " + s + " 1\r\nx\r\n"
	c.send([]byte("SUB " + s + " 1\r\n" + pub + pub + "UNSUB 1 2\r\n" + pub +
		"SUB " + s + " 2\r\n" + pub + "UNSUB 2 2\r\n" + pub + pub + "PING\r\n"))
	got := map[string]int{}
	for {
		l := c.line()
		if l == "PONG" {
			break
		}
		if strings.HasPrefix(l, "MSG ") {
			got[strings.Fields(l)[2]]++
		}
	}
	if got["1"] != 2 || got["2"] != 2 {
		t.Fatalf("expected 2 messages for each subscription, got %v", got)
	}
}

// A subscriber that does not read is disconnected once max_pending bytes wait
// for it, and does not take the memory for more.
func TestRobust_SubscriberThatDoesNotReadIsDisconnected(t *testing.T) {
	requireTier(t, "robust")
	b := startBroker(t, "max_pending: 4MB\n", "")
	c := dialRaw(t, b.Port)
	c.line()
	c.send([]byte("CONNECT {\"verbose\":false}\r\nSUB robust.slow 1\r\nPING\r\n"))
	if l := c.line(); l != "PONG" {
		t.Fatalf("expected PONG, got %q", l)
	}
	nc := mustNATS(t, b)
	payload := make([]byte, 100_000)
	const count = 500
	for i := 0; i < count; i++ {
		if err := nc.Publish("robust.slow", payload); err != nil {
			t.Fatal(err)
		}
	}
	if err := nc.FlushTimeout(20 * time.Second); err != nil {
		t.Fatal(err)
	}
	// The connection may also be reset, as it was closed with data unread
	c.conn.SetReadDeadline(time.Now().Add(20 * time.Second))
	n, err := io.Copy(io.Discard, c.r)
	var ne net.Error
	if errors.As(err, &ne) && ne.Timeout() {
		t.Fatalf("still connected after %d bytes", n)
	}
	if n >= count*int64(len(payload)) {
		t.Fatalf("all messages were kept for the subscriber")
	}
}

// Clients above max_connections are told so, and let in once others leave.
func TestRobust_ConnectionsAboveTheLimitAreRefused(t *testing.T) {
	requireTier(t, "robust")
	b := startBroker(t, "max_connections: 3\n", "")
	var clients []*nats.Conn
	deadline := time.Now().Add(10 * time.Second)
	// The connection that checked whether the broker is up may still count
	for len(clients) < 3 {
		nc, err := tryNATS(b)
		if err == nil {
			clients = append(clients, nc)
			t.Cleanup(nc.Close)
		} else if time.Now().After(deadline) {
			t.Fatal(err)
		}
	}
	// The broker closes the connection after telling why. A client that writes
	// its CONNECT after that may see the write fail instead of the reason.
	for {
		nc, err := tryNATS(b)
		if err == nil {
			nc.Close()
			t.Fatal("client above the limit was let in")
		}
		if strings.Contains(err.Error(), "maximum connections exceeded") {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("client above the limit: got %v", err)
		}
	}
	clients[0].Close()
	for {
		nc, err := tryNATS(b)
		if err == nil {
			nc.Close()
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("not let in after another client left: %v", err)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

func TestRobust_UnfinishedPublishesAreNotDelivered(t *testing.T) {
	requireTier(t, "robust")
	nc := connectNATS(t)
	subject := uniq("robust.unfinished.")
	sub, err := nc.SubscribeSync(subject)
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Flush(); err != nil {
		t.Fatal(err)
	}
	// Many clients each claim a payload of the largest allowed size and
	// send only a little of it; the broker must not stall on them.
	var raws []*rawConn
	for i := 0; i < 32; i++ {
		c := natsHandshake(t)
		c.send([]byte("PUB " + subject + " 1000000\r\nonly the beginning"))
		raws = append(raws, c)
	}
	natsStillServes(t)
	for _, c := range raws {
		c.conn.Close()
	}
	if err := nc.Publish(subject, []byte("complete")); err != nil {
		t.Fatal(err)
	}
	m, err := sub.NextMsg(5 * time.Second)
	if err != nil || string(m.Data) != "complete" {
		t.Fatalf("expected only the complete message, got %v %v", m, err)
	}
	if m, err := sub.NextMsg(200 * time.Millisecond); !errors.Is(err, nats.ErrTimeout) {
		t.Fatalf("an unfinished publish was delivered: %v %v", m, err)
	}
}

// mqttPacket encodes a fixed header and body.
func mqttPacket(first byte, body []byte) []byte {
	out := []byte{first}
	n := len(body)
	for {
		b := byte(n % 128)
		n /= 128
		if n > 0 {
			b |= 0x80
		}
		out = append(out, b)
		if n == 0 {
			break
		}
	}
	return append(out, body...)
}

func mqttString(s string) []byte {
	return append([]byte{byte(len(s) >> 8), byte(len(s))}, s...)
}

// mqttStillServes checks that a well-behaved client can still exchange messages.
func mqttStillServes(t *testing.T) {
	t.Helper()
	ch := make(chan mqtt.Message, 1)
	topic := uniq("robust/ok/")
	sub := connectMQTT(t, uniq("robust-sub"))
	wait(t, sub.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	pub := connectMQTT(t, uniq("robust-pub"))
	wait(t, pub.Publish(topic, 1, false, "ok"))
	if m := recv(t, ch); string(m.Payload()) != "ok" {
		t.Fatalf("got %q", m.Payload())
	}
}

func TestMQTTRobust_FirstPacketMustBeConnect(t *testing.T) {
	requireTier(t, "mqtt-robust")
	c := dialRaw(t, broker.MQTTPort)
	c.send(mqttPacket(0xc0, nil)) // PINGREQ
	if got := c.closedAfter(5 * time.Second); got != "" {
		t.Fatalf("expected the connection to be closed without a reply, got %x", got)
	}
	mqttStillServes(t)
}

func TestMQTTRobust_MalformedRemainingLengthClosesTheConnection(t *testing.T) {
	requireTier(t, "mqtt-robust")
	c := dialRaw(t, broker.MQTTPort)
	// A remaining length may have at most four bytes.
	c.send([]byte{0x10, 0xff, 0xff, 0xff, 0xff, 0x01})
	if got := c.closedAfter(5 * time.Second); got != "" {
		t.Fatalf("expected the connection to be closed without a reply, got %x", got)
	}
	mqttStillServes(t)
}

func TestMQTTRobust_TruncatedConnectIsNotAccepted(t *testing.T) {
	requireTier(t, "mqtt-robust")
	c := dialRaw(t, broker.MQTTPort)
	// The client id claims 200 bytes, the packet ends after 3.
	body := append(mqttString("MQTT"), 4, 2, 0, 60, 0, 200, 'a', 'b', 'c')
	c.send(mqttPacket(0x10, body))
	if got := c.closedAfter(5 * time.Second); got != "" {
		t.Fatalf("expected the connection to be closed without a CONNACK, got %x", got)
	}
	mqttStillServes(t)
}

func TestMQTTRobust_UnfinishedPacketsDoNotStallTheBroker(t *testing.T) {
	requireTier(t, "mqtt-robust")
	// Each claims the largest packet MQTT allows and sends a few bytes of it.
	for i := 0; i < 32; i++ {
		c := dialRaw(t, broker.MQTTPort)
		c.send([]byte{0x10, 0xff, 0xff, 0xff, 0x7f, 0, 4, 'M', 'Q', 'T', 'T'})
	}
	mqttStillServes(t)
}

func TestMQTTRobust_TopicsWithTooManyLevelsAreRefused(t *testing.T) {
	requireTier(t, "mqtt-robust")
	skipKnownDeviation(t, "nats-server has no limit", KindNATS)
	topic := func(separators int) string { return strings.Repeat("a/", separators) + "a" }
	connect := mqttPacket(0x10, append(append(mqttString("MQTT"), 4, 2, 0, 60), mqttString(uniq("deep"))...))
	subscribe := func(topic string) []byte {
		return mqttPacket(0x82, append(append([]byte{0, 1}, mqttString(topic)...), 0))
	}
	c := dialRaw(t, broker.MQTTPort)
	c.send(connect)
	c.packet()
	c.send(subscribe(topic(200)))
	if typ, body := c.packet(); typ != 0x90 || body[2] != 0 {
		t.Fatalf("SUBACK: %x %x", typ, body)
	}
	c.send(mqttPacket(0x30, append(mqttString(topic(200)), 'x')))
	if typ, _ := c.packet(); typ != 0x30 {
		t.Fatalf("expected the message, got %x", typ)
	}
	c.send(mqttPacket(0x30, append(mqttString(topic(201)), 'x')))
	if got := c.closedAfter(5 * time.Second); got != "" {
		t.Fatalf("expected the connection to be closed, got %x", got)
	}
	// Deep enough to overflow the stack of a broker that recurses per level.
	// The broker may answer with an error or close the connection.
	c = dialRaw(t, broker.MQTTPort)
	c.send(connect)
	c.packet()
	c.send(subscribe(topic(32000)))
	time.Sleep(200 * time.Millisecond)
	mqttStillServes(t)
}
