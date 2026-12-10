package conformance

// websocket: NATS clients over websockets (nats-server's websocket block:
// ws and wss, client certificates, allowed origins, compression, the HTTP
// upgrade errors) and MQTT clients over websockets (mosquitto's listener with
// protocol websockets, and nats-server's websocket listener on /mqtt).
// Each test starts its own broker with a websocket listener.

import (
	"bufio"
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"fmt"
	"math/big"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:        "websocket",
		Prefix:      "TestWebsocket_",
		Kinds:       []string{KindNATS, KindTedgeBroker, KindMosquitto},
		UsesMQTT:    false,
		Description: "NATS and MQTT over websockets: ws and wss, client certificates, origins, upgrade errors",
	})
}

// wsBroker is a broker with a websocket listener on Port.
type wsBroker struct {
	*Broker
	WSPort int
	TLS    bool
	// Path MQTT clients connect on
	MQTTPath string
}

func (w *wsBroker) wsURL(path string) string {
	scheme := "ws"
	if w.TLS {
		scheme = "wss"
	}
	return fmt.Sprintf("%s://127.0.0.1:%d%s", scheme, w.WSPort, path)
}

func requireNATS(t *testing.T) {
	t.Helper()
	if broker.Kind == KindMosquitto {
		t.Skip("mosquitto has no NATS listener")
	}
}

// startNATSWebsocket starts a NATS broker with a websocket block holding
// settings (plus no_tls unless settings has a tls block).
func startNATSWebsocket(t *testing.T, settings, extra string) *wsBroker {
	t.Helper()
	requireNATS(t)
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	secure := strings.Contains(settings, "tls {")
	if !secure {
		settings += "no_tls: true\n"
	}
	block := fmt.Sprintf("websocket {\nlisten: \"127.0.0.1:%d\"\n%s}\n", port, settings)
	b := startBroker(t, block+extra, "")
	if err := waitPort(port, 15*time.Second); err != nil {
		t.Fatalf("websocket port %d not open: %v", port, err)
	}
	return &wsBroker{Broker: b, WSPort: port, TLS: secure, MQTTPath: "/mqtt"}
}

// startMQTTWebsocket starts a broker with a websocket listener for MQTT
// clients: mosquitto's `protocol websockets` listener, nats-server's
// websocket block (MQTT on /mqtt), and tedge-broker's mqtt.websocket block,
// which serves MQTT on any path as mosquitto does.
func startMQTTWebsocket(t *testing.T, secure bool) *wsBroker {
	t.Helper()
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	var b *Broker
	switch broker.Kind {
	case KindMosquitto:
		tls := ""
		if secure {
			p := certs(t)
			tls = fmt.Sprintf("certfile %s\nkeyfile %s\n", p.server, p.serverKey)
		}
		b = startMosquitto(t, fmt.Sprintf("listener %d 127.0.0.1\nprotocol websockets\n%s", port, tls))
	case KindNATS:
		settings := "no_tls: true\n"
		if secure {
			settings = certs(t).tlsBlock("")
		}
		b = startBroker(t, fmt.Sprintf("websocket {\nlisten: \"127.0.0.1:%d\"\n%s}\n", port, settings), "")
	default:
		settings := "no_tls: true\n"
		if secure {
			settings = certs(t).tlsBlock("")
		}
		b = startBroker(t, "", fmt.Sprintf("websocket {\nlisten: \"127.0.0.1:%d\"\n%s}\n", port, settings))
	}
	if err := waitPort(port, 15*time.Second); err != nil {
		t.Fatalf("websocket port %d not open: %v", port, err)
	}
	return &wsBroker{Broker: b, WSPort: port, TLS: secure, MQTTPath: "/mqtt"}
}

// startMosquitto starts mosquitto with the harness's configuration plus
// listeners.
func startMosquitto(t *testing.T, listeners string) *Broker {
	t.Helper()
	b, err := NewBroker(KindMosquitto, broker.Bin, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	conf := MosquittoConfig(b.MQTTPort, filepath.Join(b.Dir, "store")) + listeners
	path := filepath.Join(b.Dir, "broker.conf")
	if err := os.WriteFile(path, []byte(conf), 0o644); err != nil {
		t.Fatal(err)
	}
	if b.logFile, err = os.Create(filepath.Join(b.Dir, "broker.log")); err != nil {
		t.Fatal(err)
	}
	b.cmd = exec.Command(b.Bin, "-c", path)
	b.cmd.Stdout, b.cmd.Stderr = b.logFile, b.logFile
	if err := b.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		b.Stop()
		if t.Failed() {
			if log, err := os.ReadFile(filepath.Join(b.Dir, "broker.log")); err == nil {
				t.Logf("broker log:\n%s", log)
			}
		}
	})
	if err := waitPort(b.MQTTPort, 15*time.Second); err != nil {
		t.Fatalf("mosquitto did not start: %v", err)
	}
	return b
}

func wsNATS(t *testing.T, w *wsBroker, opts ...nats.Option) *nats.Conn {
	t.Helper()
	nc, err := tryWSNATS(w, "", opts...)
	if err != nil {
		t.Fatalf("connect over websocket: %v", err)
	}
	t.Cleanup(nc.Close)
	return nc
}

func tryWSNATS(w *wsBroker, path string, opts ...nats.Option) (*nats.Conn, error) {
	opts = append(opts, nats.Timeout(3*time.Second), nats.MaxReconnects(0))
	return nats.Connect(w.wsURL(path), opts...)
}

func wsMQTT(t *testing.T, w *wsBroker, id string, clean bool, opts ...mqttOpt) mqtt.Client {
	t.Helper()
	c, err := tryWSMQTT(w, id, clean, opts...)
	if err != nil {
		t.Fatalf("mqtt connect over websocket %s: %v", id, err)
	}
	t.Cleanup(func() {
		if c.IsConnected() {
			c.Disconnect(100)
		}
	})
	return c
}

func tryWSMQTT(w *wsBroker, id string, clean bool, opts ...mqttOpt) (mqtt.Client, error) {
	o := mqtt.NewClientOptions().AddBroker(w.wsURL(w.MQTTPath)).
		SetClientID(id).SetProtocolVersion(4).SetCleanSession(clean).
		SetAutoReconnect(false).SetConnectTimeout(5 * time.Second)
	if w.TLS {
		o.SetTLSConfig(pki.clientTLS(false)) // set up by startMQTTWebsocket
	}
	for _, f := range opts {
		f(o)
	}
	c := mqtt.NewClient(o)
	tok := c.Connect()
	if !tok.WaitTimeout(10*time.Second) || tok.Error() != nil {
		return nil, fmt.Errorf("%v", tok.Error())
	}
	return c, nil
}

func tcpMQTT(t *testing.T, b *Broker, id string, clean bool) mqtt.Client {
	t.Helper()
	o := mqtt.NewClientOptions().AddBroker(b.MQTTURL()).SetClientID(id).
		SetProtocolVersion(4).SetCleanSession(clean).SetAutoReconnect(false).
		SetConnectTimeout(5 * time.Second)
	c := mqtt.NewClient(o)
	wait(t, c.Connect())
	t.Cleanup(func() { c.Disconnect(100) })
	return c
}

// upgradeStatus sends an HTTP upgrade request and returns the status code.
func upgradeStatus(t *testing.T, port int, request string) int {
	t.Helper()
	conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), 3*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write([]byte(request)); err != nil {
		t.Fatal(err)
	}
	resp, err := http.ReadResponse(bufio.NewReader(conn), nil)
	if err != nil {
		t.Fatalf("no HTTP response to %q: %v", strings.SplitN(request, "\r\n", 2)[0], err)
	}
	resp.Body.Close()
	return resp.StatusCode
}

func TestWebsocket_NATSPubSub(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "", "")
	ws := wsNATS(t, w)
	tcp := mustNATS(t, w.Broker)

	// Between websocket clients, and with TCP clients, both ways
	roundTrip(t, ws, "ws.self")
	sub, err := ws.SubscribeSync("ws.from.tcp")
	if err != nil {
		t.Fatal(err)
	}
	ws.Flush()
	if err := tcp.Publish("ws.from.tcp", []byte("hello")); err != nil {
		t.Fatal(err)
	}
	if m, err := sub.NextMsg(3 * time.Second); err != nil || string(m.Data) != "hello" {
		t.Fatalf("websocket subscriber got %v, %v", m, err)
	}

	// Request/reply and headers
	if _, err := tcp.Subscribe("ws.service", func(m *nats.Msg) {
		r := nats.NewMsg(m.Reply)
		r.Header.Set("Echo", m.Header.Get("Ask"))
		r.Data = append([]byte("re: "), m.Data...)
		_ = m.RespondMsg(r)
	}); err != nil {
		t.Fatal(err)
	}
	tcp.Flush()
	req := nats.NewMsg("ws.service")
	req.Header.Set("Ask", "x")
	req.Data = []byte("q")
	resp, err := ws.RequestMsg(req, 3*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if string(resp.Data) != "re: q" || resp.Header.Get("Echo") != "x" {
		t.Fatalf("reply %q with headers %v", resp.Data, resp.Header)
	}

	// A message larger than a websocket frame of either side
	big := bytes.Repeat([]byte("0123456789abcdef"), 512*1024/16)
	bigSub, err := tcp.SubscribeSync("ws.big")
	if err != nil {
		t.Fatal(err)
	}
	tcp.Flush()
	if err := ws.Publish("ws.big", big); err != nil {
		t.Fatal(err)
	}
	if m, err := bigSub.NextMsg(5 * time.Second); err != nil || !bytes.Equal(m.Data, big) {
		t.Fatalf("large message from websocket: %v", err)
	}
	wsBig, err := ws.SubscribeSync("ws.big.back")
	if err != nil {
		t.Fatal(err)
	}
	ws.Flush()
	if err := tcp.Publish("ws.big.back", big); err != nil {
		t.Fatal(err)
	}
	if m, err := wsBig.NextMsg(5 * time.Second); err != nil || !bytes.Equal(m.Data, big) {
		t.Fatalf("large message to websocket: %v", err)
	}
}

func TestWebsocket_NATSJetStream(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "", "")
	nc := wsNATS(t, w)
	js, err := nc.JetStream()
	if err != nil {
		t.Fatal(err)
	}
	name := strings.ToUpper(strings.NewReplacer("-", "", "_", "", ".", "").Replace(uniq("ws")))
	if _, err := js.AddStream(&nats.StreamConfig{Name: name, Subjects: []string{"wsjs.>"}}); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 3; i++ {
		if _, err := js.Publish("wsjs.a", []byte(fmt.Sprint(i))); err != nil {
			t.Fatal(err)
		}
	}
	sub, err := js.PullSubscribe("wsjs.a", "reader")
	if err != nil {
		t.Fatal(err)
	}
	msgs, err := sub.Fetch(3, nats.MaxWait(3*time.Second))
	if err != nil || len(msgs) != 3 {
		t.Fatalf("fetched %d messages: %v", len(msgs), err)
	}
}

func TestWebsocket_NATSOverTLS(t *testing.T) {
	requireTier(t, "websocket")
	p := certs(t)
	w := startNATSWebsocket(t, p.tlsBlock(""), "")
	nc := wsNATS(t, w, nats.Secure(p.clientTLS(false)))
	roundTrip(t, nc, "wss.t")
	if _, err := nats.Connect("ws"+strings.TrimPrefix(w.wsURL(""), "wss"), nats.Timeout(2*time.Second), nats.MaxReconnects(0)); err == nil {
		t.Fatal("plain websocket connection to a TLS listener succeeded")
	}
}

func TestWebsocket_NATSClientCertificateRequired(t *testing.T) {
	requireTier(t, "websocket")
	p := certs(t)
	w := startNATSWebsocket(t, p.tlsBlock("  verify: true\n"), "")
	if nc, err := tryWSNATS(w, "", nats.Secure(p.clientTLS(false))); err == nil {
		nc.Close()
		t.Fatal("connected without a client certificate")
	}
	nc := wsNATS(t, w, nats.Secure(p.clientTLS(true)))
	roundTrip(t, nc, "wss.cert")
}

func TestWebsocket_NATSUsesTheBrokersUsers(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "", "authorization {\n users = [{user: alice, password: secret}]\n}\n")
	if nc, err := tryWSNATS(w, "", nats.UserInfo("alice", "wrong")); err == nil {
		nc.Close()
		t.Fatal("connected with a wrong password")
	}
	if nc, err := tryWSNATS(w, ""); err == nil {
		nc.Close()
		t.Fatal("connected without credentials")
	}
	nc := wsNATS(t, w, nats.UserInfo("alice", "secret"))
	roundTrip(t, nc, "ws.auth")
}

func TestWebsocket_NATSAllowedOrigins(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "allowed_origins: [\"http://good.example\", \"https://secure.example:8443\"]\n", "")
	origin := func(o string) nats.Option {
		return nats.WebSocketConnectionHeaders(http.Header{"Origin": []string{o}})
	}
	for _, ok := range []string{"http://good.example", "http://good.example:80", "https://secure.example:8443"} {
		nc, err := tryWSNATS(w, "", origin(ok))
		if err != nil {
			t.Fatalf("origin %s refused: %v", ok, err)
		}
		nc.Close()
	}
	for _, bad := range []string{"http://evil.example", "https://good.example", "https://secure.example"} {
		if nc, err := tryWSNATS(w, "", origin(bad)); err == nil {
			nc.Close()
			t.Fatalf("origin %s accepted", bad)
		}
	}
	// Clients that are not browsers send no Origin
	nc := wsNATS(t, w)
	roundTrip(t, nc, "ws.origin")

	same := startNATSWebsocket(t, "same_origin: true\n", "")
	nc, err := tryWSNATS(same, "", origin(fmt.Sprintf("http://127.0.0.1:%d", same.WSPort)))
	if err != nil {
		t.Fatalf("same origin refused: %v", err)
	}
	nc.Close()
	if nc, err := tryWSNATS(same, "", origin("http://127.0.0.1:1")); err == nil {
		nc.Close()
		t.Fatal("other origin accepted with same_origin")
	}
}

// A broker may refuse compression; the client then sends uncompressed frames.
func TestWebsocket_NATSCompressionRequested(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "compression: true\n", "")
	nc := wsNATS(t, w, nats.Compression(true))
	roundTrip(t, nc, "ws.compressed")
	big := bytes.Repeat([]byte("compress me "), 20000)
	sub, err := nc.SubscribeSync("ws.compressed.big")
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Publish("ws.compressed.big", big); err != nil {
		t.Fatal(err)
	}
	if m, err := sub.NextMsg(5 * time.Second); err != nil || !bytes.Equal(m.Data, big) {
		t.Fatalf("large message: %v", err)
	}
}

func TestWebsocket_NATSUpgradeErrors(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "", "")
	host := fmt.Sprintf("Host: 127.0.0.1:%d\r\n", w.WSPort)
	headers := "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
	cases := []struct {
		name, request string
		status        int
	}{
		{"upgrade", "GET / HTTP/1.1\r\n" + host + headers + "Sec-WebSocket-Version: 13\r\n\r\n", 101},
		{"POST", "POST / HTTP/1.1\r\n" + host + headers + "Sec-WebSocket-Version: 13\r\n\r\n", 405},
		{"old version", "GET / HTTP/1.1\r\n" + host + headers + "Sec-WebSocket-Version: 8\r\n\r\n", 400},
		{"no key", "GET / HTTP/1.1\r\n" + host + "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\r\n", 400},
		{"no upgrade", "GET / HTTP/1.1\r\n" + host + "Connection: Upgrade\r\nSec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n", 400},
	}
	for _, c := range cases {
		if got := upgradeStatus(t, w.WSPort, c.request); got != c.status {
			t.Errorf("%s: status %d, want %d", c.name, got, c.status)
		}
	}
}

// As nats-server, the NATS websocket listener serves MQTT clients on /mqtt,
// sharing subjects with NATS clients.
func TestWebsocket_MQTTOnTheNATSListener(t *testing.T) {
	requireTier(t, "websocket")
	w := startNATSWebsocket(t, "", "")
	nc := wsNATS(t, w)
	sub, err := nc.SubscribeSync("ws.mqtt.>")
	if err != nil {
		t.Fatal(err)
	}
	nc.Flush()

	c := wsMQTT(t, w, uniq("wsnats"), true)
	ch := make(chan mqtt.Message, 4)
	wait(t, c.Subscribe("ws/mqtt/#", 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, c.Publish("ws/mqtt/a", 1, false, "from mqtt"))
	if m := recv(t, ch); string(m.Payload()) != "from mqtt" {
		t.Fatalf("mqtt got %q", m.Payload())
	}
	if m, err := sub.NextMsg(3 * time.Second); err != nil || m.Subject != "ws.mqtt.a" {
		t.Fatalf("nats subscriber got %v, %v", m, err)
	}
	if err := nc.Publish("ws.mqtt.b", []byte("from nats")); err != nil {
		t.Fatal(err)
	}
	if m := recv(t, ch); m.Topic() != "ws/mqtt/b" || string(m.Payload()) != "from nats" {
		t.Fatalf("mqtt got %s %q", m.Topic(), m.Payload())
	}
}

func TestWebsocket_MQTTPubSub(t *testing.T) {
	requireTier(t, "websocket")
	w := startMQTTWebsocket(t, false)
	topic := uniq("wsmqtt")
	ws := wsMQTT(t, w, uniq("ws-sub"), true)
	tcp := tcpMQTT(t, w.Broker, uniq("tcp-pub"), true)

	ch := make(chan mqtt.Message, 16)
	wait(t, ws.Subscribe(topic+"/#", 2, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	for qos := byte(0); qos <= 2; qos++ {
		payload := fmt.Sprintf("qos %d", qos)
		wait(t, tcp.Publish(topic+"/tcp", qos, false, payload))
		if m := recv(t, ch); string(m.Payload()) != payload || m.Qos() != qos {
			t.Fatalf("got %q at QoS %d, want %q at QoS %d", m.Payload(), m.Qos(), payload, qos)
		}
		wait(t, ws.Publish(topic+"/ws", qos, false, payload))
		if m := recv(t, ch); string(m.Payload()) != payload || m.Topic() != topic+"/ws" {
			t.Fatalf("got %s %q, want %q", m.Topic(), m.Payload(), payload)
		}
	}

	// A retained message set over a websocket is sent to a later subscriber
	wait(t, ws.Publish(topic+"-retained", 1, true, "kept"))
	later := wsMQTT(t, w, uniq("ws-later"), true)
	rch := make(chan mqtt.Message, 1)
	wait(t, later.Subscribe(topic+"-retained", 1, func(_ mqtt.Client, m mqtt.Message) { rch <- m }))
	if m := recv(t, rch); string(m.Payload()) != "kept" || !m.Retained() {
		t.Fatalf("retained: got %q (retained %v)", m.Payload(), m.Retained())
	}
	wait(t, ws.Publish(topic+"-retained", 1, true, ""))

	// A payload larger than a websocket frame
	big := strings.Repeat("x", 300*1024)
	wait(t, tcp.Publish(topic+"/big", 1, false, big))
	if m := recv(t, ch); string(m.Payload()) != big {
		t.Fatalf("large payload: got %d bytes", len(m.Payload()))
	}
}

func TestWebsocket_MQTTPersistentSession(t *testing.T) {
	requireTier(t, "websocket")
	w := startMQTTWebsocket(t, false)
	id, topic := uniq("ws-persist"), uniq("wspersist")
	c := wsMQTT(t, w, id, false)
	wait(t, c.Subscribe(topic, 1, nil))
	c.Disconnect(100)

	pub := tcpMQTT(t, w.Broker, uniq("tcp-pub"), true)
	wait(t, pub.Publish(topic, 1, false, "while away"))

	ch := make(chan mqtt.Message, 1)
	wsMQTT(t, w, id, false, func(o *mqtt.ClientOptions) {
		o.SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) { ch <- m })
	})
	if m := recv(t, ch); string(m.Payload()) != "while away" {
		t.Fatalf("got %q", m.Payload())
	}
}

func TestWebsocket_MQTTOverTLS(t *testing.T) {
	requireTier(t, "websocket")
	w := startMQTTWebsocket(t, true)
	c := wsMQTT(t, w, uniq("wss"), true)
	ch := make(chan mqtt.Message, 1)
	topic := uniq("wss") + "/t"
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, c.Publish(topic, 1, false, "secure"))
	if m := recv(t, ch); string(m.Payload()) != "secure" {
		t.Fatalf("got %q", m.Payload())
	}
	plain := *w
	plain.TLS = false
	if c, err := tryWSMQTT(&plain, uniq("plain"), true); err == nil {
		c.Disconnect(0)
		t.Fatal("plain websocket connection to a TLS listener succeeded")
	}
}

// otherCA writes a second CA, unrelated to certs(t)'s, and returns its file
// and a client certificate it signed with subject CN=alice: the same names
// as certs(t)'s client certificate, from a CA the NATS and MQTT listeners do
// not trust.
func otherCA(t *testing.T) (string, tls.Certificate) {
	t.Helper()
	dir := t.TempDir()
	caKey, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	caTmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "websocket-only test CA"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTmpl, caTmpl, &caKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	caCert, _ := x509.ParseCertificate(caDER)
	caFile, err := writePEM(dir, "ca.pem", "CERTIFICATE", caDER)
	if err != nil {
		t.Fatal(err)
	}
	key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	der, err := x509.CreateCertificate(rand.Reader, &x509.Certificate{
		SerialNumber: big.NewInt(2),
		Subject:      pkix.Name{CommonName: "alice"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth},
	}, caCert, &key.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	return caFile, tls.Certificate{Certificate: [][]byte{der}, PrivateKey: key}
}

// wssTLS is a client TLS configuration that trusts the test server
// certificate and presents cert.
func wssTLS(p *testPKI, cert tls.Certificate) *tls.Config {
	return &tls.Config{RootCAs: p.pool, ServerName: "127.0.0.1", Certificates: []tls.Certificate{cert}}
}

// certificateMappingUsers has a user for the CN=alice client certificate and
// a user with a password.
const certificateMappingUsers = `
authorization {
  users = [
    {user: "CN=alice"}
    {user: bob, password: secret}
  ]
}
`

// The NATS listener maps certificates to users (verify_and_map), and the
// websocket listener trusts a different CA. As nats-server, which maps the
// certificates of websocket clients only by the websocket block's own
// verify_and_map: a certificate of the websocket CA does not log in as the
// user its names match, but a password does.
func TestWebsocket_NATSCertificateOfAnotherCAIsNoLogin(t *testing.T) {
	requireTier(t, "websocket")
	p := certs(t)
	caB, aliceB := otherCA(t)
	ws := fmt.Sprintf("tls {\n  cert_file: %q\n  key_file: %q\n  ca_file: %q\n  verify: true\n}\n",
		p.server, p.serverKey, caB)
	w := startNATSWebsocket(t, ws, p.tlsBlock("  verify_and_map: true\n")+certificateMappingUsers)

	// Over TCP, the main CA's CN=alice is alice, and the other CA's is refused
	roundTrip(t, mustNATS(t, w.Broker, nats.Secure(p.clientTLS(true))), uniq("tcp.alice"))
	if nc, err := tryNATS(w.Broker, nats.Secure(wssTLS(p, aliceB))); err == nil {
		nc.Close()
		t.Fatal("TCP client with a certificate of the websocket CA connected")
	}

	// Over websockets, the websocket CA's CN=alice is no login...
	nc, err := tryWSNATS(w, "", nats.Secure(wssTLS(p, aliceB)))
	if err == nil {
		nc.Close()
		t.Fatal("websocket client logged in as CN=alice with a certificate of the websocket CA")
	}
	if !strings.Contains(strings.ToLower(err.Error()), "authorization violation") {
		t.Fatalf("expected an authorization violation, got %v", err)
	}
	// ... but a password is
	nc = wsNATS(t, w, nats.Secure(wssTLS(p, aliceB)), nats.UserInfo("bob", "secret"))
	roundTrip(t, nc, uniq("wss.bob"))
}

// The same for MQTT clients: the MQTT listener maps certificates to users,
// and the websocket listener serving MQTT (tedge-broker's mqtt.websocket,
// nats-server's websocket block on /mqtt) trusts a different CA. mosquitto
// configures certificate mapping per listener, so the case does not arise.
func TestWebsocket_MQTTCertificateOfAnotherCAIsNoLogin(t *testing.T) {
	requireTier(t, "websocket")
	requireNATS(t)
	p := certs(t)
	caB, aliceB := otherCA(t)
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	listener := fmt.Sprintf("websocket {\n  listen: \"127.0.0.1:%d\"\n  tls {\n    cert_file: %q\n    key_file: %q\n    ca_file: %q\n    verify: true\n  }\n}\n",
		port, p.server, p.serverKey, caB)
	mqttTLS := p.tlsBlock("  verify_and_map: true\n")
	var b *Broker
	if broker.Kind == KindNATS {
		b = startBroker(t, listener+certificateMappingUsers, mqttTLS)
	} else {
		b = startBroker(t, certificateMappingUsers, mqttTLS+listener)
	}
	if err := waitPort(port, 15*time.Second); err != nil {
		t.Fatalf("websocket port %d not open: %v", port, err)
	}
	w := &wsBroker{Broker: b, WSPort: port, TLS: true, MQTTPath: "/mqtt"}
	withCert := func(o *mqtt.ClientOptions) { o.SetTLSConfig(wssTLS(p, aliceB)) }

	if c, err := tryWSMQTT(w, uniq("wsalice"), true, withCert); err == nil {
		c.Disconnect(0)
		if !knownDeviation(t, "it maps the certificate of an MQTT websocket client with mqtt.tls verify_and_map, "+
			"whichever CA signed it, so a certificate of the websocket CA logs in as CN=alice", KindNATS) {
			t.Fatal("websocket client logged in as CN=alice with a certificate of the websocket CA")
		}
		// It then takes no password either
		return
	}
	c := wsMQTT(t, w, uniq("wsbob"), true, withCert, func(o *mqtt.ClientOptions) {
		o.SetUsername("bob").SetPassword("secret")
	})
	ch := make(chan mqtt.Message, 1)
	topic := uniq("wss") + "/bob"
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, c.Publish(topic, 1, false, "x"))
	recv(t, ch)
}

// startTedgeTomlWebsockets starts tedge-broker as `tedge run all` does, from
// tedge.toml in a fresh configuration directory, with the
// broker.nats.websocket.* and broker.mqtt.websocket.* settings: wss with
// client certificates of the test CA, and one allowed origin. It returns the
// NATS websocket listener and the MQTT websocket listener.
func startTedgeTomlWebsockets(t *testing.T, p *testPKI, origin string) (*wsBroker, *wsBroker) {
	t.Helper()
	b, err := NewBroker(KindTedgeBroker, broker.Bin, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	natsWS, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	mqttWS, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	listener := func(port int) string {
		return fmt.Sprintf("bind.address = \"127.0.0.1\"\nbind.port = %d\ncert_file = %q\nkey_file = %q\nca_path = %q\nallowed_origins = [%q]\n",
			port, p.server, p.serverKey, p.ca, origin)
	}
	toml := fmt.Sprintf(`[mqtt.bind]
address = "127.0.0.1"
port = %d

[broker]
state.path = %q
stream.enable = false

[broker.nats.bind]
address = "127.0.0.1"
port = %d

[broker.nats.websocket]
%s
[broker.mqtt.websocket]
%s`, b.MQTTPort, filepath.Join(b.Dir, "store"), b.Port, listener(natsWS), listener(mqttWS))
	configDir := filepath.Join(b.Dir, "tedge")
	if err := os.MkdirAll(configDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(configDir, "tedge.toml"), []byte(toml), 0o644); err != nil {
		t.Fatal(err)
	}
	if b.logFile, err = os.Create(filepath.Join(b.Dir, "broker.log")); err != nil {
		t.Fatal(err)
	}
	b.cmd = exec.Command(b.Bin, "--config-dir", configDir)
	b.cmd.Env = append(os.Environ(), "TEDGE_CONFIG_DIR="+configDir)
	b.cmd.Stdout, b.cmd.Stderr = b.logFile, b.logFile
	if err := b.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		b.Stop()
		if t.Failed() {
			if log, err := os.ReadFile(filepath.Join(b.Dir, "broker.log")); err == nil {
				t.Logf("tedge.toml:\n%s\nbroker log:\n%s", toml, log)
			}
		}
	})
	for _, port := range []int{b.Port, b.MQTTPort, natsWS, mqttWS} {
		if err := waitPort(port, 15*time.Second); err != nil {
			t.Fatalf("port %d not open: %v", port, err)
		}
	}
	return &wsBroker{Broker: b, WSPort: natsWS, TLS: true, MQTTPath: "/mqtt"},
		&wsBroker{Broker: b, WSPort: mqttWS, TLS: true, MQTTPath: "/"}
}

// The websocket listeners as configured in tedge.toml, over the wire: wss,
// client certificates from ca_path, and allowed_origins, for NATS and MQTT
// clients. nats-server gets the same settings in its websocket block, and
// serves MQTT on its /mqtt path.
func TestWebsocket_TedgeTomlListeners(t *testing.T) {
	requireTier(t, "websocket")
	requireNATS(t)
	p := certs(t)
	const good, evil = "https://good.example", "https://evil.example"
	var natsWS, mqttWS *wsBroker
	if broker.Kind == KindTedgeBroker {
		natsWS, mqttWS = startTedgeTomlWebsockets(t, p, good)
	} else {
		natsWS = startNATSWebsocket(t, p.tlsBlock("  verify: true\n")+fmt.Sprintf("allowed_origins: [%q]\n", good), "")
		mqttWS = natsWS
	}
	withCert := nats.Secure(p.clientTLS(true))
	origin := func(o string) nats.Option {
		return nats.WebSocketConnectionHeaders(http.Header{"Origin": []string{o}})
	}

	// NATS: wss with a client certificate, from an allowed origin or none
	roundTrip(t, wsNATS(t, natsWS, withCert), uniq("toml.nats"))
	roundTrip(t, wsNATS(t, natsWS, withCert, origin(good)), uniq("toml.nats.origin"))
	if nc, err := tryWSNATS(natsWS, "", withCert, origin(evil)); err == nil {
		nc.Close()
		t.Fatal("NATS websocket client from an origin not allowed connected")
	}
	if nc, err := tryWSNATS(natsWS, "", nats.Secure(p.clientTLS(false))); err == nil {
		nc.Close()
		t.Fatal("NATS websocket client without a certificate connected")
	}
	plain := *natsWS
	plain.TLS = false
	if nc, err := tryWSNATS(&plain, ""); err == nil {
		nc.Close()
		t.Fatal("plain NATS websocket client connected to a wss listener")
	}

	// MQTT: the same
	mqttCert := func(o *mqtt.ClientOptions) { o.SetTLSConfig(p.clientTLS(true)) }
	mqttOrigin := func(origin string) mqttOpt {
		return func(o *mqtt.ClientOptions) { o.SetHTTPHeaders(http.Header{"Origin": []string{origin}}) }
	}
	c := wsMQTT(t, mqttWS, uniq("toml"), true, mqttCert, mqttOrigin(good))
	ch := make(chan mqtt.Message, 1)
	topic := uniq("toml") + "/mqtt"
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	nc := wsNATS(t, natsWS, withCert)
	if err := nc.Publish(strings.ReplaceAll(topic, "/", "."), []byte("from nats")); err != nil {
		t.Fatal(err)
	}
	if m := recv(t, ch); string(m.Payload()) != "from nats" {
		t.Fatalf("got %q", m.Payload())
	}
	if c, err := tryWSMQTT(mqttWS, uniq("evil"), true, mqttCert, mqttOrigin(evil)); err == nil {
		c.Disconnect(0)
		t.Fatal("MQTT websocket client from an origin not allowed connected")
	}
	if c, err := tryWSMQTT(mqttWS, uniq("nocert"), true); err == nil {
		c.Disconnect(0)
		t.Fatal("MQTT websocket client without a certificate connected")
	}
}
