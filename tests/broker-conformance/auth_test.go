package conformance

// auth: password hashes (bcrypt, as `nats server passwd` writes them), NKEY
// users (ed25519 challenge and response) and allow_responses permissions.

import (
	"errors"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nkeys"
	"golang.org/x/crypto/bcrypt"
)

func init() {
	RegisterTier(Tier{
		Name:        "auth",
		Prefix:      "TestAuth_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "bcrypt password hashes, NKEY users and allow_responses",
	})
}

func bcryptHash(t *testing.T, password string) string {
	t.Helper()
	h, err := bcrypt.GenerateFromPassword([]byte(password), 6)
	if err != nil {
		t.Fatal(err)
	}
	return string(h)
}

func TestAuth_BcryptPassword(t *testing.T) {
	requireTier(t, "auth")
	hash := bcryptHash(t, "s3cret")
	// $2b$ is the same algorithm with another prefix, as OpenBSD and htpasswd write it
	hashB := "$2b$" + strings.TrimPrefix(bcryptHash(t, "other"), "$2a$")
	b := startBroker(t, `
authorization {
  users = [
    {user: alice, password: "`+hash+`"}
    {user: bob, password: "`+hashB+`"}
  ]
}
`, "")
	if _, err := tryNATS(b, nats.UserInfo("alice", "wrong")); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("wrong password: got %v", err)
	}
	// The hash itself is not a password
	if _, err := tryNATS(b, nats.UserInfo("alice", hash)); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("hash as password: got %v", err)
	}
	roundTrip(t, mustNATS(t, b, nats.UserInfo("alice", "s3cret")), uniq("bcrypt"))
	roundTrip(t, mustNATS(t, b, nats.UserInfo("bob", "other")), uniq("bcrypt"))

	// MQTT clients log in against the same hashes
	connect := func(user, pass string) error {
		o := mqtt.NewClientOptions().AddBroker(b.MQTTURL()).SetClientID(uniq("c")).
			SetProtocolVersion(4).SetAutoReconnect(false).SetConnectTimeout(5 * time.Second).
			SetUsername(user).SetPassword(pass)
		c := mqtt.NewClient(o)
		tok := c.Connect()
		tok.WaitTimeout(5 * time.Second)
		if tok.Error() == nil {
			c.Disconnect(0)
		}
		return tok.Error()
	}
	if err := connect("alice", "wrong"); err == nil {
		t.Fatal("MQTT connection with a wrong password accepted")
	}
	if err := connect("alice", "s3cret"); err != nil {
		t.Fatalf("MQTT connect with the right password: %v", err)
	}
}

func TestAuth_BcryptToken(t *testing.T) {
	requireTier(t, "auth")
	b := startBroker(t, "authorization {\n  token: \""+bcryptHash(t, "t0ken")+"\"\n}\n", "")
	if _, err := tryNATS(b, nats.Token("nope")); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("wrong token: got %v", err)
	}
	roundTrip(t, mustNATS(t, b, nats.Token("t0ken")), uniq("tok"))
}

// Keys of the configuration file are read whatever their case, but not names.
func TestAuth_ConfigurationKeysInAnyCase(t *testing.T) {
	requireTier(t, "auth")
	b := startBroker(t, `
Accounts {
  Acme { USERS: [{User: Alice, Password: Secret, Permissions: {Subscribe: {Deny: "Private"}}}] }
}
`, "")
	if _, err := tryNATS(b, nats.UserInfo("alice", "Secret")); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("user name in another case: got %v", err)
	}
	nc := mustNATS(t, b, nats.UserInfo("Alice", "Secret"))
	expectSubscribeViolation(t, nc, "Private")
	roundTrip(t, nc, "private")
}

// A client can publish to a subject with a literal `>`, which a rule with a
// wildcard has to stop as any other subject.
func TestAuth_DenyRulesMatchPublishedWildcards(t *testing.T) {
	requireTier(t, "auth")
	b := startBroker(t, `
authorization {
  users = [
    {user: a, password: a, permissions: {publish: {deny: ["cmd.*", "dev.*.reboot"]}}}
    {user: b, password: b}
  ]
}
`, "")
	other := mustNATS(t, b, nats.UserInfo("b", "b"))
	sub, _ := other.SubscribeSync(">")
	other.Flush()
	nc := mustNATS(t, b, nats.UserInfo("a", "a"), nats.ErrorHandler(func(*nats.Conn, *nats.Subscription, error) {}))
	for _, subject := range []string{"cmd.x", "cmd.*", "cmd.>", "dev.>.reboot", "cmd.x.y"} {
		if err := nc.Publish(subject, []byte("x")); err != nil {
			t.Fatalf("%s: %v", subject, err)
		}
	}
	nc.Flush()
	msg, err := sub.NextMsg(5 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if msg.Subject != "cmd.x.y" {
		t.Fatalf("denied message on %s delivered", msg.Subject)
	}
}

func newUserKey(t *testing.T) (nkeys.KeyPair, string) {
	t.Helper()
	kp, err := nkeys.CreateUser()
	if err != nil {
		t.Fatal(err)
	}
	pub, _ := kp.PublicKey()
	return kp, pub
}

func nkeyOption(t *testing.T, kp nkeys.KeyPair) nats.Option {
	pub, _ := kp.PublicKey()
	return nats.Nkey(pub, func(nonce []byte) ([]byte, error) { return kp.Sign(nonce) })
}

func TestAuth_NKey(t *testing.T) {
	requireTier(t, "auth")
	device, devicePub := newUserKey(t)
	admin, adminPub := newUserKey(t)
	stranger, _ := newUserKey(t)
	b := startBroker(t, `
authorization {
  users = [
    {nkey: `+devicePub+`, permissions: {publish: "te.>", subscribe: ["te.>", "_INBOX.>"]}}
    {nkey: `+adminPub+`}
  ]
}
`, "")
	if _, err := tryNATS(b); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("no credentials: got %v", err)
	}
	if _, err := tryNATS(b, nkeyOption(t, stranger)); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("unknown nkey: got %v", err)
	}
	// A known public key with a signature by another key
	forged := nats.Nkey(devicePub, func(nonce []byte) ([]byte, error) { return stranger.Sign(nonce) })
	if _, err := tryNATS(b, forged); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("forged signature: got %v", err)
	}
	nc := mustNATS(t, b, nkeyOption(t, device))
	roundTrip(t, nc, "te."+uniq("nkey"))
	expectSubscribeViolation(t, nc, "other.>")
	roundTrip(t, mustNATS(t, b, nkeyOption(t, admin)), uniq("admin"))
}

// responder returns a connection of user svc, which may only subscribe to
// svc and answer requests, and a channel of the errors it gets.
func responder(t *testing.T, responses string) (*Broker, *nats.Conn, chan error) {
	t.Helper()
	b := startBroker(t, `
authorization {
  users = [
    {user: svc, password: s, permissions: {subscribe: "svc", allow_responses: `+responses+`}}
    {user: client, password: c}
  ]
}
`, "")
	errs := make(chan error, 16)
	nc := mustNATS(t, b, nats.UserInfo("svc", "s"), nats.ErrorHandler(func(_ *nats.Conn, _ *nats.Subscription, err error) {
		errs <- err
	}))
	return b, nc, errs
}

func expectPublishViolation(t *testing.T, errs chan error, what string) {
	t.Helper()
	select {
	case err := <-errs:
		if !strings.Contains(strings.ToLower(err.Error()), "permissions violation for publish") {
			t.Fatalf("%s: unexpected error %v", what, err)
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("%s: no permissions violation", what)
	}
}

func expectNoError(t *testing.T, errs chan error, what string) {
	t.Helper()
	select {
	case err := <-errs:
		t.Fatalf("%s: unexpected error %v", what, err)
	case <-time.After(300 * time.Millisecond):
	}
}

func TestAuth_AllowResponses(t *testing.T) {
	requireTier(t, "auth")
	b, svc, errs := responder(t, "true")
	client := mustNATS(t, b, nats.UserInfo("client", "c"))
	requests, err := svc.SubscribeSync("svc")
	if err != nil {
		t.Fatal(err)
	}
	svc.Flush()

	inbox := nats.NewInbox()
	replies, _ := client.SubscribeSync(inbox)
	client.Flush()
	// Without publish permissions, the user may publish nothing but responses
	svc.Publish("other", []byte("no"))
	svc.Flush()
	expectPublishViolation(t, errs, "publish to another subject")

	client.PublishRequest("svc", inbox, []byte("q"))
	req, err := requests.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if err := req.Respond([]byte("a1")); err != nil {
		t.Fatal(err)
	}
	svc.Flush()
	expectNoError(t, errs, "first response")
	if m, err := replies.NextMsg(3 * time.Second); err != nil || string(m.Data) != "a1" {
		t.Fatalf("response: %v %v", m, err)
	}
	// One response per request by default
	req.Respond([]byte("a2"))
	svc.Flush()
	expectPublishViolation(t, errs, "second response")
	if m, err := replies.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("second response delivered: %q", m.Data)
	}

	// A request-reply round trip through the client library
	go func() {
		m, err := requests.NextMsg(3 * time.Second)
		if err == nil {
			m.Respond([]byte("pong"))
		}
	}()
	if m, err := client.Request("svc", []byte("ping"), 3*time.Second); err != nil || string(m.Data) != "pong" {
		t.Fatalf("request: %v %v", m, err)
	}
}

func TestAuth_AllowResponsesMaxAndExpiry(t *testing.T) {
	requireTier(t, "auth")
	b, svc, errs := responder(t, `{max: 2, expires: "1s"}`)
	client := mustNATS(t, b, nats.UserInfo("client", "c"))
	requests, _ := svc.SubscribeSync("svc")
	svc.Flush()

	inbox := nats.NewInbox()
	replies, _ := client.SubscribeSync(inbox)
	client.Flush()
	client.PublishRequest("svc", inbox, []byte("q"))
	req, err := requests.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 2; i++ {
		req.Respond([]byte("chunk"))
	}
	svc.Flush()
	expectNoError(t, errs, "two responses")
	for i := 0; i < 2; i++ {
		if _, err := replies.NextMsg(3 * time.Second); err != nil {
			t.Fatalf("response %d: %v", i+1, err)
		}
	}
	req.Respond([]byte("third"))
	svc.Flush()
	expectPublishViolation(t, errs, "third response")

	// After expires, a response is no longer allowed
	client.PublishRequest("svc", inbox, []byte("q2"))
	req, err = requests.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	time.Sleep(1500 * time.Millisecond)
	req.Respond([]byte("late"))
	svc.Flush()
	expectPublishViolation(t, errs, "late response")
}

// Clients sending wrong passwords for a bcrypt user in a loop must not hold
// up the broker's other clients while the hashes are checked.
func TestAuth_WrongBcryptPasswordsDoNotStallOtherClients(t *testing.T) {
	requireTier(t, "auth")
	h, err := bcrypt.GenerateFromPassword([]byte("s3cret"), 10)
	if err != nil {
		t.Fatal(err)
	}
	b := startBroker(t, `
authorization {
  users = [
    {user: alice, password: "`+string(h)+`"}
    {user: bob, password: plain}
  ]
}
`, "")
	nc := mustNATS(t, b, nats.UserInfo("bob", "plain"))
	stop := make(chan struct{})
	var attackers sync.WaitGroup
	for i := 0; i < 16; i++ {
		attackers.Add(1)
		go func(i int) {
			defer attackers.Done()
			for n := 0; ; n++ {
				select {
				case <-stop:
					return
				default:
				}
				pass := fmt.Sprintf("wrong-%d-%d", i, n)
				if c, err := tryNATS(b, nats.UserInfo("alice", pass), nats.Timeout(10*time.Second)); err == nil {
					c.Close()
				}
			}
		}(i)
	}
	var slowest time.Duration
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		start := time.Now()
		if err := nc.FlushTimeout(10 * time.Second); err != nil {
			t.Fatalf("round trip during wrong logins: %v", err)
		}
		if d := time.Since(start); d > slowest {
			slowest = d
		}
		time.Sleep(20 * time.Millisecond)
	}
	close(stop)
	attackers.Wait()
	t.Logf("slowest round trip while wrong passwords were checked: %v", slowest)
	if slowest > time.Second {
		t.Fatalf("a round trip took %v while wrong passwords were checked", slowest)
	}
	roundTrip(t, mustNATS(t, b, nats.UserInfo("alice", "s3cret")), uniq("bcrypt"))
}
