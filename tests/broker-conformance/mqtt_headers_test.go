package conformance

import (
	"bufio"
	"fmt"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "mqtt-headers",
		Prefix:      "TestMQTTHeaders_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "MQTT 3.1.1 publishes reach NATS clients that do not take headers as plain MSG",
	})
}

// rawNATS is a NATS connection that reads the protocol as sent, so a test can
// tell MSG from HMSG.
type rawNATS struct {
	t    *testing.T
	conn net.Conn
	r    *bufio.Reader
}

func dialRawNATS(t *testing.T, b *Broker, connect string) *rawNATS {
	t.Helper()
	conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", b.Port), 5*time.Second)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	t.Cleanup(func() { conn.Close() })
	c := &rawNATS{t: t, conn: conn, r: bufio.NewReader(conn)}
	if line := c.line(); !strings.HasPrefix(line, "INFO ") {
		t.Fatalf("got %q, want INFO", line)
	}
	c.send("CONNECT " + connect + "\r\n")
	return c
}

func (c *rawNATS) send(s string) {
	c.t.Helper()
	if _, err := c.conn.Write([]byte(s)); err != nil {
		c.t.Fatalf("write: %v", err)
	}
}

// line reads the next protocol line other than PING, which it answers
func (c *rawNATS) line() string {
	c.t.Helper()
	for {
		c.conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		line, err := c.r.ReadString('\n')
		if err != nil {
			c.t.Fatalf("read: %v", err)
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "PING" {
			c.send("PONG\r\n")
			continue
		}
		return line
	}
}

// sync waits until the server processed everything sent so far
func (c *rawNATS) sync() {
	c.t.Helper()
	c.send("PING\r\n")
	if line := c.line(); line != "PONG" {
		c.t.Fatalf("got %q, want PONG", line)
	}
}

// msg reads a message and its payload, failing on anything but MSG
func (c *rawNATS) msg() (string, string) {
	c.t.Helper()
	line := c.line()
	f := strings.Fields(line)
	if len(f) < 4 || f[0] != "MSG" {
		c.t.Fatalf("got %q, want MSG", line)
	}
	var n int
	fmt.Sscan(f[len(f)-1], &n)
	payload := make([]byte, n+2)
	if _, err := io.ReadFull(c.r, payload); err != nil {
		c.t.Fatalf("read: %v", err)
	}
	return f[1], string(payload[:n])
}

// A NATS client that connects with headers off gets MSG frames for MQTT
// publishes, retained ones included, never HMSG it could not parse.
func TestMQTTHeaders_RetainedPublishesReachClientsWithoutHeaders(t *testing.T) {
	requireTier(t, "mqtt-headers")
	b := startBroker(t, "", "")
	root := uniq("hdr")
	nc := dialRawNATS(t, b, `{"verbose":false,"pedantic":false,"headers":false}`)
	nc.send("SUB " + root + ".> 1\r\n")
	nc.sync()

	pub := connectMQTT(t, uniq("pub"), func(o *mqtt.ClientOptions) {
		o.Servers = nil
		o.AddBroker(b.MQTTURL())
	})
	sent := []struct {
		topic, payload string
		qos            byte
		retain         bool
	}{
		{"/plain", "plain", 0, false},
		{"/retained0", "retained at QoS 0", 0, true},
		{"/retained1", "retained at QoS 1", 1, true},
	}
	for _, m := range sent {
		wait(t, pub.Publish(root+m.topic, m.qos, m.retain, m.payload))
	}
	for _, m := range sent {
		subject, payload := nc.msg()
		if want := root + strings.ReplaceAll(m.topic, "/", "."); subject != want || payload != m.payload {
			t.Fatalf("got %s %q, want %s %q", subject, payload, want, m.payload)
		}
	}
	for _, m := range sent[1:] {
		wait(t, pub.Publish(root+m.topic, 1, true, ""))
	}
}
