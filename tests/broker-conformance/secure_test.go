package conformance

// secure: TLS (server certificate, client certificates, certificate to user
// mapping), users with passwords, tokens and subject permissions, for NATS
// and MQTT clients. Each test starts its own broker with its own settings.

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"errors"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:        "secure",
		Prefix:      "TestSecure_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "TLS, client certificates, users, tokens and permissions for NATS and MQTT clients",
	})
}

type testPKI struct {
	dir                  string
	ca, server, client   string // certificate files
	serverKey, clientKey string
	pool                 *x509.CertPool
	clientPair           tls.Certificate
}

var (
	pkiOnce sync.Once
	pki     *testPKI
	pkiErr  error
)

// certs returns a CA, a server certificate for 127.0.0.1 and a client
// certificate with subject CN=alice, all written as PEM files.
func certs(t *testing.T) *testPKI {
	t.Helper()
	pkiOnce.Do(func() { pki, pkiErr = newPKI() })
	if pkiErr != nil {
		t.Fatalf("certificates: %v", pkiErr)
	}
	return pki
}

func newPKI() (*testPKI, error) {
	dir, err := os.MkdirTemp("", "broker-conformance-pki-")
	if err != nil {
		return nil, err
	}
	p := &testPKI{dir: dir, pool: x509.NewCertPool()}
	caKey, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	caTmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "broker conformance test CA"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTmpl, caTmpl, &caKey.PublicKey, caKey)
	if err != nil {
		return nil, err
	}
	caCert, _ := x509.ParseCertificate(caDER)
	p.pool.AddCert(caCert)
	if p.ca, err = writePEM(dir, "ca.pem", "CERTIFICATE", caDER); err != nil {
		return nil, err
	}

	issue := func(name string, serial int64, tmpl *x509.Certificate) (string, string, error) {
		key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		tmpl.SerialNumber = big.NewInt(serial)
		tmpl.NotBefore = time.Now().Add(-time.Hour)
		tmpl.NotAfter = time.Now().Add(24 * time.Hour)
		tmpl.KeyUsage = x509.KeyUsageDigitalSignature
		der, err := x509.CreateCertificate(rand.Reader, tmpl, caCert, &key.PublicKey, caKey)
		if err != nil {
			return "", "", err
		}
		keyDER, _ := x509.MarshalPKCS8PrivateKey(key)
		certFile, err := writePEM(dir, name+".pem", "CERTIFICATE", der)
		if err != nil {
			return "", "", err
		}
		keyFile, err := writePEM(dir, name+"-key.pem", "PRIVATE KEY", keyDER)
		return certFile, keyFile, err
	}
	if p.server, p.serverKey, err = issue("server", 2, &x509.Certificate{
		Subject:     pkix.Name{CommonName: "localhost"},
		DNSNames:    []string{"localhost"},
		IPAddresses: []net.IP{net.ParseIP("127.0.0.1")},
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}); err != nil {
		return nil, err
	}
	if p.client, p.clientKey, err = issue("client", 3, &x509.Certificate{
		Subject:     pkix.Name{CommonName: "alice"},
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth},
	}); err != nil {
		return nil, err
	}
	p.clientPair, err = tls.LoadX509KeyPair(p.client, p.clientKey)
	return p, err
}

func writePEM(dir, name, kind string, der []byte) (string, error) {
	path := filepath.Join(dir, name)
	return path, os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: der}), 0o600)
}

func (p *testPKI) tlsBlock(extra string) string {
	return "tls {\n  cert_file: \"" + p.server + "\"\n  key_file: \"" + p.serverKey +
		"\"\n  ca_file: \"" + p.ca + "\"\n" + extra + "}\n"
}

func (p *testPKI) clientTLS(withCert bool) *tls.Config {
	c := &tls.Config{RootCAs: p.pool, ServerName: "127.0.0.1"}
	if withCert {
		c.Certificates = []tls.Certificate{p.clientPair}
	}
	return c
}

// startBroker starts a broker of the kind under test with extra settings.
func startBroker(t *testing.T, extra, mqttExtra string) *Broker {
	t.Helper()
	b, err := NewBroker(broker.Kind, broker.Bin, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	b.Extra, b.MQTTExtra = extra, mqttExtra
	if err := b.Start(); err != nil {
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
	return b
}

func tryNATS(b *Broker, opts ...nats.Option) (*nats.Conn, error) {
	opts = append(opts, nats.Timeout(3*time.Second), nats.MaxReconnects(0))
	return nats.Connect(b.NATSURL(), opts...)
}

func mustNATS(t *testing.T, b *Broker, opts ...nats.Option) *nats.Conn {
	t.Helper()
	nc, err := tryNATS(b, opts...)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	t.Cleanup(nc.Close)
	return nc
}

// roundTrip checks that the connection can publish to and receive from subject.
func roundTrip(t *testing.T, nc *nats.Conn, subject string) {
	t.Helper()
	sub, err := nc.SubscribeSync(subject)
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Publish(subject, []byte("x")); err != nil {
		t.Fatal(err)
	}
	if _, err := sub.NextMsg(3 * time.Second); err != nil {
		t.Fatalf("round trip on %s: %v", subject, err)
	}
}

func TestSecure_TLS(t *testing.T) {
	requireTier(t, "secure")
	p := certs(t)
	b := startBroker(t, p.tlsBlock(""), "")
	nc := mustNATS(t, b, nats.Secure(p.clientTLS(false)))
	if !nc.TLSRequired() {
		t.Fatal("INFO does not say tls_required")
	}
	roundTrip(t, nc, uniq("tls"))
	if nc, err := tryNATS(b); err == nil {
		nc.Close()
		t.Fatal("plain connection accepted while TLS is required")
	}
}

func TestSecure_ClientCertificateRequired(t *testing.T) {
	requireTier(t, "secure")
	p := certs(t)
	b := startBroker(t, p.tlsBlock("  verify: true\n"), "")
	if nc, err := tryNATS(b, nats.Secure(p.clientTLS(false))); err == nil {
		nc.Close()
		t.Fatal("connection without a client certificate accepted")
	}
	roundTrip(t, mustNATS(t, b, nats.Secure(p.clientTLS(true))), uniq("cert"))
}

func TestSecure_CertificateMapsToUser(t *testing.T) {
	requireTier(t, "secure")
	p := certs(t)
	b := startBroker(t, p.tlsBlock("  verify_and_map: true\n")+`
authorization {
  users = [
    {user: "CN=alice", permissions: {publish: "alice.>", subscribe: "alice.>"}}
  ]
}
`, "")
	nc := mustNATS(t, b, nats.Secure(p.clientTLS(true)))
	roundTrip(t, nc, "alice."+uniq("m"))
	expectSubscribeViolation(t, nc, "bob.x")
}

func TestSecure_UserPassword(t *testing.T) {
	requireTier(t, "secure")
	b := startBroker(t, `
authorization {
  users = [
    {user: alice, password: "s3cret"}
  ]
}
`, "")
	_, err := tryNATS(b, nats.UserInfo("alice", "wrong"))
	if !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("wrong password: got %v", err)
	}
	if _, err := tryNATS(b); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("no credentials: got %v", err)
	}
	roundTrip(t, mustNATS(t, b, nats.UserInfo("alice", "s3cret")), uniq("up"))
}

func TestSecure_Token(t *testing.T) {
	requireTier(t, "secure")
	b := startBroker(t, "authorization {\n  token: \"t0ken\"\n}\n", "")
	if _, err := tryNATS(b, nats.Token("nope")); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("wrong token: got %v", err)
	}
	roundTrip(t, mustNATS(t, b, nats.Token("t0ken")), uniq("tok"))
}

func TestSecure_Permissions(t *testing.T) {
	requireTier(t, "secure")
	b := startBroker(t, `
authorization {
  users = [
    {user: device, password: d, permissions: {
      publish: {allow: ["te.>"], deny: ["te.secret.>"]}
      subscribe: {allow: ["te.>", "_INBOX.>"]}
    }}
    {user: admin, password: a}
  ]
}
`, "")
	errs := make(chan error, 8)
	nc := mustNATS(t, b, nats.UserInfo("device", "d"), nats.ErrorHandler(func(_ *nats.Conn, _ *nats.Subscription, err error) {
		errs <- err
	}))
	admin := mustNATS(t, b, nats.UserInfo("admin", "a"))
	watch, _ := admin.SubscribeSync(">")
	admin.Flush()

	roundTrip(t, nc, "te."+uniq("ok"))
	nc.Publish("other.x", []byte("no"))
	nc.Publish("te.secret.key", []byte("no"))
	nc.Flush()
	for i := 0; i < 2; i++ {
		select {
		case err := <-errs:
			if !strings.Contains(strings.ToLower(err.Error()), "permissions violation for publish") {
				t.Fatalf("unexpected error %v", err)
			}
		case <-time.After(3 * time.Second):
			t.Fatal("no permissions violation for a denied publish")
		}
	}
	for {
		m, err := watch.NextMsg(300 * time.Millisecond)
		if err != nil {
			break
		}
		if m.Subject == "other.x" || m.Subject == "te.secret.key" {
			t.Fatalf("denied publish to %s was delivered", m.Subject)
		}
	}
	expectSubscribeViolation(t, nc, "other.>")
}

func expectSubscribeViolation(t *testing.T, nc *nats.Conn, subject string) {
	t.Helper()
	errs := make(chan error, 4)
	nc.SetErrorHandler(func(_ *nats.Conn, _ *nats.Subscription, err error) { errs <- err })
	if _, err := nc.SubscribeSync(subject); err != nil {
		t.Fatal(err)
	}
	nc.Flush()
	select {
	case err := <-errs:
		if !strings.Contains(strings.ToLower(err.Error()), "permissions violation for subscription") {
			t.Fatalf("unexpected error %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("no permissions violation for a subscription to %s", subject)
	}
}

func TestSecure_MQTTUserPasswordAndPermissions(t *testing.T) {
	requireTier(t, "secure")
	b := startBroker(t, `
authorization {
  users = [
    {user: device, password: d, permissions: {publish: "te.>", subscribe: ["te", "te.>"]}}
  ]
}
`, "")
	// te/# is the subjects te and te.>, so both must be allowed.
	connect := func(user, pass string) (mqtt.Client, error) {
		o := mqtt.NewClientOptions().AddBroker(b.MQTTURL()).SetClientID(uniq("c")).
			SetProtocolVersion(4).SetAutoReconnect(false).SetConnectTimeout(5 * time.Second).
			SetUsername(user).SetPassword(pass)
		c := mqtt.NewClient(o)
		tok := c.Connect()
		tok.WaitTimeout(5 * time.Second)
		return c, tok.Error()
	}
	if c, err := connect("device", "wrong"); err == nil {
		c.Disconnect(0)
		t.Fatal("MQTT connection with a wrong password accepted")
	}
	c, err := connect("device", "d")
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer c.Disconnect(0)
	ch := make(chan mqtt.Message, 2)
	wait(t, c.Subscribe("te/#", 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	sub := c.Subscribe("other/#", 1, nil)
	sub.WaitTimeout(5 * time.Second)
	if st, ok := sub.(*mqtt.SubscribeToken); ok {
		if code := st.Result()["other/#"]; code != 0x80 {
			t.Fatalf("subscription to other/# granted with %d", code)
		}
	}
	wait(t, c.Publish("te/ok", 1, false, "v"))
	if m := recv(t, ch); m.Topic() != "te/ok" {
		t.Fatalf("got %s", m.Topic())
	}
}

func TestSecure_MQTTOverTLS(t *testing.T) {
	requireTier(t, "secure")
	p := certs(t)
	b := startBroker(t, "", p.tlsBlock(""))
	o := mqtt.NewClientOptions().AddBroker(strings.Replace(b.MQTTURL(), "tcp://", "ssl://", 1)).
		SetClientID(uniq("tls")).SetProtocolVersion(4).SetAutoReconnect(false).
		SetConnectTimeout(5 * time.Second).SetTLSConfig(p.clientTLS(false))
	c := mqtt.NewClient(o)
	if tok := c.Connect(); !tok.WaitTimeout(5*time.Second) || tok.Error() != nil {
		t.Fatalf("connect over TLS: %v", tok.Error())
	}
	defer c.Disconnect(0)
	ch := make(chan mqtt.Message, 1)
	topic := uniq("tls") + "/t"
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, c.Publish(topic, 1, false, "secure"))
	if m := recv(t, ch); string(m.Payload()) != "secure" {
		t.Fatalf("got %q", m.Payload())
	}
}
