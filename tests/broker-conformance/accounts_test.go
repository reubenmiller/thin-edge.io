package conformance

// accounts: separate subject namespaces in one broker, with stream and
// service exports and imports between them, and JetStream only for the
// accounts that enable it.

import (
	"bufio"
	"errors"
	"fmt"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:        "accounts",
		Prefix:      "TestAccounts_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "account isolation, stream and service exports and imports, JetStream and MQTT per account",
	})
}

const accountsConfig = `
accounts {
  A {
    users: [{user: a, password: a}]
    imports: [
      {stream: {account: B, subject: "events.>"}, prefix: "from_b"}
      {service: {account: B, subject: "svc.time"}, to: "time"}
      {service: {account: B, subject: "svc.echo.*"}}
    ]
  }
  B {
    users: [{user: b, password: b}]
    exports: [
      {stream: "events.>"}
      {service: "svc.time"}
      {service: "svc.echo.*", accounts: [A]}
    ]
  }
  C {
    users: [{user: c, password: c}]
  }
}
`

func TestAccounts_Isolation(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, accountsConfig, "")
	a := mustNATS(t, b, nats.UserInfo("a", "a"))
	c := mustNATS(t, b, nats.UserInfo("c", "c"))
	subject := uniq("shared.")
	inA, _ := a.SubscribeSync(">")
	inC, _ := c.SubscribeSync(subject)
	a.Flush()
	c.Flush()

	c.Publish(subject, []byte("from c"))
	c.Flush()
	if m, err := inC.NextMsg(3 * time.Second); err != nil || string(m.Data) != "from c" {
		t.Fatalf("own account: %v %v", m, err)
	}
	if m, err := inA.NextMsg(500 * time.Millisecond); err == nil {
		t.Fatalf("account A got %s from account C", m.Subject)
	}
	// A request into an account without responders gets no responders
	if _, err := c.Request(subject+".req", nil, 2*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("request without responders: got %v", err)
	}

}

func TestAccounts_StreamImport(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, accountsConfig, "")
	a := mustNATS(t, b, nats.UserInfo("a", "a"))
	bc := mustNATS(t, b, nats.UserInfo("b", "b"))
	c := mustNATS(t, b, nats.UserInfo("c", "c"))
	imported, _ := a.SubscribeSync("from_b.events.>")
	plain, _ := a.SubscribeSync("events.>")
	inC, _ := c.SubscribeSync(">")
	a.Flush()
	c.Flush()

	bc.Publish("events.door", []byte("open"))
	bc.Publish("private.x", []byte("not exported"))
	bc.Flush()
	m, err := imported.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatalf("imported stream: %v", err)
	}
	if m.Subject != "from_b.events.door" || string(m.Data) != "open" {
		t.Fatalf("got %s %q", m.Subject, m.Data)
	}
	if m, err := imported.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("unexpected %s", m.Subject)
	}
	if m, err := plain.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("unprefixed subject %s delivered in A", m.Subject)
	}
	if m, err := inC.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("account C got %s without importing it", m.Subject)
	}
	// Publishing in the importing account does not flow back
	watchB, _ := bc.SubscribeSync(">")
	bc.Flush()
	a.Publish("events.door", []byte("from a"))
	a.Publish("from_b.events.door", []byte("from a"))
	a.Flush()
	if m, err := watchB.NextMsg(500 * time.Millisecond); err == nil {
		t.Fatalf("account B got %s from A", m.Subject)
	}
}

func TestAccounts_ServiceImport(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, accountsConfig, "")
	a := mustNATS(t, b, nats.UserInfo("a", "a"))
	bc := mustNATS(t, b, nats.UserInfo("b", "b"))
	c := mustNATS(t, b, nats.UserInfo("c", "c"))
	replySubjects := make(chan string, 4)
	bc.Subscribe("svc.time", func(m *nats.Msg) {
		select {
		case replySubjects <- m.Reply:
		default:
		}
		m.Respond([]byte("noon:" + string(m.Data)))
	})
	bc.Subscribe("svc.echo.*", func(m *nats.Msg) {
		m.Respond([]byte(m.Subject + ":" + string(m.Data)))
	})
	bc.Flush()

	m, err := a.Request("time", []byte("q"), 3*time.Second)
	if err != nil {
		t.Fatalf("request to the imported service: %v", err)
	}
	if string(m.Data) != "noon:q" {
		t.Fatalf("got %q", m.Data)
	}
	// The exporter answers on a reply subject of its own account
	if r := <-replySubjects; !strings.HasPrefix(r, "_R_.") {
		t.Fatalf("exporter saw reply subject %q", r)
	}
	m, err = a.Request("svc.echo.x", []byte("hi"), 3*time.Second)
	if err != nil || string(m.Data) != "svc.echo.x:hi" {
		t.Fatalf("wildcard service: %v %v", m, err)
	}
	// Without an import, the service is not there
	if _, err := c.Request("time", nil, 2*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("account C: got %v", err)
	}
	if _, err := c.Request("svc.time", nil, 2*time.Second); !errors.Is(err, nats.ErrNoResponders) {
		t.Fatalf("account C: got %v", err)
	}
	// Many requests, each answered once
	for i := 0; i < 20; i++ {
		if _, err := a.Request("time", []byte("n"), 3*time.Second); err != nil {
			t.Fatalf("request %d: %v", i, err)
		}
	}
}

func TestAccounts_NoAuthUser(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, accountsConfig+"no_auth_user: c\n", "")
	anon := mustNATS(t, b)
	c := mustNATS(t, b, nats.UserInfo("c", "c"))
	a := mustNATS(t, b, nats.UserInfo("a", "a"))
	subject := uniq("anon.")
	inC, _ := c.SubscribeSync(subject)
	inA, _ := a.SubscribeSync(subject)
	c.Flush()
	a.Flush()
	anon.Publish(subject, []byte("x"))
	anon.Flush()
	if _, err := inC.NextMsg(3 * time.Second); err != nil {
		t.Fatalf("anonymous client is not in account C: %v", err)
	}
	if _, err := inA.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatal("anonymous message reached account A")
	}
}

func TestAccounts_JetStreamPerAccount(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, `
accounts {
  JS {
    users: [{user: js, password: js}]
    jetstream: enabled
  }
  PLAIN {
    users: [{user: plain, password: plain}]
  }
}
`, "")
	nc := mustNATS(t, b, nats.UserInfo("js", "js"))
	js, err := nc.JetStream()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := js.AddStream(&nats.StreamConfig{Name: "ORDERS", Subjects: []string{"orders.>"}}); err != nil {
		t.Fatalf("add stream in the JetStream account: %v", err)
	}
	if _, err := js.Publish("orders.1", []byte("x")); err != nil {
		t.Fatalf("publish: %v", err)
	}

	plain := mustNATS(t, b, nats.UserInfo("plain", "plain"))
	pjs, _ := plain.JetStream(nats.MaxWait(2 * time.Second))
	if _, err := pjs.AccountInfo(); !errors.Is(err, nats.ErrJetStreamNotEnabledForAccount) {
		t.Fatalf("account info without JetStream: got %v", err)
	}
	// The stream does not capture what other accounts publish
	plain.Publish("orders.2", []byte("y"))
	plain.Flush()
	time.Sleep(200 * time.Millisecond)
	info, err := js.StreamInfo("ORDERS")
	if err != nil {
		t.Fatal(err)
	}
	if info.State.Msgs != 1 {
		t.Fatalf("stream has %d messages, want 1", info.State.Msgs)
	}
}

func TestAccounts_ImportedStreamIsStored(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, `
accounts {
  HUB {
    users: [{user: hub, password: hub}]
    jetstream: enabled
    imports: [{stream: {account: DEV, subject: "telemetry.>"}, prefix: "dev"}]
  }
  DEV {
    users: [{user: dev, password: dev}]
    exports: [{stream: "telemetry.>"}]
  }
}
`, "")
	hub := mustNATS(t, b, nats.UserInfo("hub", "hub"))
	js, _ := hub.JetStream()
	if _, err := js.AddStream(&nats.StreamConfig{Name: "DEV", Subjects: []string{"dev.>"}}); err != nil {
		t.Fatal(err)
	}
	dev := mustNATS(t, b, nats.UserInfo("dev", "dev"))
	for i := 0; i < 3; i++ {
		dev.Publish("telemetry.temp", []byte("21"))
	}
	dev.Flush()
	deadline := time.Now().Add(3 * time.Second)
	for {
		info, err := js.StreamInfo("DEV")
		if err != nil {
			t.Fatal(err)
		}
		if info.State.Msgs == 3 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("stream has %d messages, want 3", info.State.Msgs)
		}
		time.Sleep(50 * time.Millisecond)
	}
	m, err := js.GetLastMsg("DEV", "dev.telemetry.temp")
	if err != nil || string(m.Data) != "21" {
		t.Fatalf("last message: %v %v", m, err)
	}
}

func TestAccounts_ServiceImportOfJetStream(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, `
accounts {
  JS {
    users: [{user: js, password: js}]
    jetstream: enabled
    exports: [{service: "$JS.API.>"}]
  }
  APP {
    users: [{user: app, password: app}]
    imports: [{service: {account: JS, subject: "$JS.API.>"}}]
  }
}
`, "")
	app := mustNATS(t, b, nats.UserInfo("app", "app"))
	js, _ := app.JetStream(nats.MaxWait(3 * time.Second))
	if _, err := js.AddStream(&nats.StreamConfig{Name: "SHARED", Subjects: []string{"shared.>"}}); err != nil {
		t.Fatalf("create a stream through the imported API: %v", err)
	}
	owner := mustNATS(t, b, nats.UserInfo("js", "js"))
	ojs, _ := owner.JetStream()
	if _, err := ojs.StreamInfo("SHARED"); err != nil {
		t.Fatalf("the stream is not in the exporting account: %v", err)
	}
}

// MQTT clients need JetStream in their account: they share subjects with the
// NATS clients of that account, and users of other accounts are refused.
func TestAccounts_MQTTUsesTheJetStreamAccount(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, `
accounts {
  EDGE {
    users: [{user: edge, password: edge}]
    jetstream: enabled
  }
  OTHER {
    users: [{user: other, password: other}]
  }
}
`, "")
	if c, err := mqttLogin(b.MQTTURL(), "other", "other"); err == nil {
		c.Disconnect(0)
		t.Fatal("MQTT user of an account without JetStream accepted")
	}
	c, err := mqttLogin(b.MQTTURL(), "edge", "edge")
	if err != nil {
		t.Fatalf("MQTT user of the JetStream account: %v", err)
	}
	defer c.Disconnect(0)
	nc := mustNATS(t, b, nats.UserInfo("edge", "edge"))
	other := mustNATS(t, b, nats.UserInfo("other", "other"))
	topic := uniq("acc")
	sub, _ := nc.SubscribeSync(topic + ".x")
	watch, _ := other.SubscribeSync(">")
	nc.Flush()
	other.Flush()
	wait(t, c.Publish(topic+"/x", 1, false, "hello"))
	if m, err := sub.NextMsg(3 * time.Second); err != nil || string(m.Data) != "hello" {
		t.Fatalf("NATS subscriber of the same account: %v %v", m, err)
	}
	if m, err := watch.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("other account got %s", m.Subject)
	}
}

// rawClient is a NATS connection without a client library, for what the
// libraries never send, such as a second CONNECT.
type rawClient struct {
	t    *testing.T
	conn net.Conn
	r    *bufio.Reader
}

func dialNATSRaw(t *testing.T, b *Broker) *rawClient {
	t.Helper()
	conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", b.Port), 5*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	c := &rawClient{t: t, conn: conn, r: bufio.NewReader(conn)}
	if info := c.line(5 * time.Second); !strings.HasPrefix(info, "INFO ") {
		t.Fatalf("expected INFO, got %q", info)
	}
	return c
}

func (c *rawClient) send(s string) {
	c.t.Helper()
	if _, err := c.conn.Write([]byte(s)); err != nil {
		c.t.Fatal(err)
	}
}

// line returns the next line, or "" if none arrives in time
func (c *rawClient) line(timeout time.Duration) string {
	c.conn.SetReadDeadline(time.Now().Add(timeout))
	l, err := c.r.ReadString('\n')
	if err != nil {
		return ""
	}
	return strings.TrimRight(l, "\r\n")
}

// expect skips PINGs from the server until the line want
func (c *rawClient) expect(want string) {
	c.t.Helper()
	for {
		got := c.line(5 * time.Second)
		if got == "PING" {
			c.send("PONG\r\n")
			continue
		}
		if got != want {
			c.t.Fatalf("expected %q, got %q", want, got)
		}
		return
	}
}

func (c *rawClient) login(user string) {
	c.t.Helper()
	c.send(`CONNECT {"verbose":false,"user":"` + user + `","pass":"` + user + `"}` + "\r\nPING\r\n")
	c.expect("PONG")
}

// A client that sends CONNECT again on an open connection is logged in
// again: subscriptions of the first login stop, and it gets only the
// traffic of the account it logged in to last.
func TestAccounts_SecondConnectDropsSubscriptions(t *testing.T) {
	requireTier(t, "accounts")
	b := startBroker(t, accountsConfig, "")
	pubA := mustNATS(t, b, nats.UserInfo("a", "a"))
	pubB := mustNATS(t, b, nats.UserInfo("b", "b"))
	secret := uniq("secret")

	c := dialNATSRaw(t, b)
	c.login("a")
	c.send("SUB " + secret + ".> 1\r\nPING\r\n")
	c.expect("PONG")
	pubA.Publish(secret+".1", []byte("before"))
	pubA.Flush()
	c.expect("MSG " + secret + ".1 1 6")
	c.expect("before")

	c.login("b")
	pubA.Publish(secret+".2", []byte("a"))
	pubA.Flush()
	pubB.Publish(secret+".3", []byte("b"))
	pubB.Flush()
	c.send("PING\r\n")
	c.expect("PONG")
	if l := c.line(500 * time.Millisecond); l != "" && l != "PING" {
		t.Fatalf("subscription of the first login still delivers: %q", l)
	}

	// New subscriptions are in account B
	c.send("SUB " + secret + ".> 2\r\nPING\r\n")
	c.expect("PONG")
	pubA.Publish(secret+".4", []byte("a"))
	pubA.Flush()
	pubB.Publish(secret+".5", []byte("b"))
	pubB.Flush()
	c.expect("MSG " + secret + ".5 2 1")
	c.expect("b")

	// A wrong password closes the connection
	c.send(`CONNECT {"verbose":false,"user":"a","pass":"wrong"}` + "\r\nPING\r\n")
	c.expect("-ERR 'Authorization Violation'")
}
