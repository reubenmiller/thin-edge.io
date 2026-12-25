package conformance

// jwt: decentralized authentication. The broker trusts an operator; accounts
// are account JWTs signed by it (MEMORY resolver with resolver_preload), and
// clients connect with user JWTs signed by an account, as `nsc` sets it up.

import (
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/nats-io/jwt/v2"
	"github.com/nats-io/nats.go"
	"github.com/nats-io/nkeys"
)

func init() {
	RegisterTier(Tier{
		Name:        "jwt",
		Prefix:      "TestJWT_",
		Kinds:       NATSKinds,
		UsesMQTT:    false,
		Description: "operator mode: account and user JWTs, signing keys, revocations, imports and JetStream from account JWTs",
	})
}

type testOperator struct {
	kp       nkeys.KeyPair
	jwt      string
	sysPub   string
	accounts map[string]string // public key -> JWT
}

func newOperator(t *testing.T) *testOperator {
	t.Helper()
	op, _ := nkeys.CreateOperator()
	opPub, _ := op.PublicKey()
	sys, _ := nkeys.CreateAccount()
	sysPub, _ := sys.PublicKey()
	oc := jwt.NewOperatorClaims(opPub)
	oc.SystemAccount = sysPub
	opJWT, err := oc.Encode(op)
	if err != nil {
		t.Fatal(err)
	}
	o := &testOperator{kp: op, jwt: opJWT, sysPub: sysPub, accounts: map[string]string{}}
	o.addAccount(t, jwt.NewAccountClaims(sysPub))
	return o
}

// newAccount creates an account key and its claims, for the test to fill
// in and register with addAccount.
func newAccount(t *testing.T) (nkeys.KeyPair, *jwt.AccountClaims) {
	t.Helper()
	kp, _ := nkeys.CreateAccount()
	pub, _ := kp.PublicKey()
	return kp, jwt.NewAccountClaims(pub)
}

func (o *testOperator) addAccount(t *testing.T, ac *jwt.AccountClaims) {
	t.Helper()
	encoded, err := ac.Encode(o.kp)
	if err != nil {
		t.Fatal(err)
	}
	o.accounts[ac.Subject] = encoded
}

func (o *testOperator) config() string {
	var b strings.Builder
	fmt.Fprintf(&b, "operator: %q\nsystem_account: %s\nresolver: MEMORY\nresolver_preload: {\n", o.jwt, o.sysPub)
	for pub, encoded := range o.accounts {
		fmt.Fprintf(&b, "  %s: %q\n", pub, encoded)
	}
	b.WriteString("}\n")
	return b.String()
}

// newUser returns the credentials of a new user of the account whose key
// (or signing key) is signer, after edit adjusted its claims.
func newUser(t *testing.T, signer nkeys.KeyPair, edit func(*jwt.UserClaims)) nats.Option {
	t.Helper()
	kp, _ := nkeys.CreateUser()
	pub, _ := kp.PublicKey()
	uc := jwt.NewUserClaims(pub)
	if edit != nil {
		edit(uc)
	}
	encoded, err := uc.Encode(signer)
	if err != nil {
		t.Fatal(err)
	}
	seed, _ := kp.Seed()
	return nats.UserJWTAndSeed(encoded, string(seed))
}

func TestJWT_UserCredentials(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	akp, ac := newAccount(t)
	revokedKP, _ := nkeys.CreateUser()
	revokedPub, _ := revokedKP.PublicKey()
	// Every JWT of the user issued before an hour from now. Encode sets a JWT's
	// issue time to the current second, so revoking "now" would let a JWT encoded
	// in the next second through, as it should.
	ac.RevokeAt(revokedPub, time.Now().Add(time.Hour))
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")

	if _, err := tryNATS(b); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("no credentials: got %v", err)
	}
	device := mustNATS(t, b, newUser(t, akp, func(uc *jwt.UserClaims) {
		uc.Pub.Allow.Add("te.>")
		uc.Sub.Allow.Add("te.>", "_INBOX.>")
	}))
	roundTrip(t, device, "te."+uniq("jwt"))
	expectSubscribeViolation(t, device, "other.>")
	roundTrip(t, mustNATS(t, b, newUser(t, akp, nil)), uniq("any"))

	// Signed by an account the operator does not know
	stranger, _ := nkeys.CreateAccount()
	if _, err := tryNATS(b, newUser(t, stranger, nil)); !errors.Is(err, nats.ErrAuthorization) {
		t.Fatalf("user of an unknown account: got %v", err)
	}
	expired := newUser(t, akp, func(uc *jwt.UserClaims) { uc.Expires = time.Now().Add(-time.Minute).Unix() })
	if _, err := tryNATS(b, expired); err == nil {
		t.Fatal("expired user JWT accepted")
	}
	revokedJWT, _ := jwt.NewUserClaims(revokedPub).Encode(akp)
	seed, _ := revokedKP.Seed()
	if _, err := tryNATS(b, nats.UserJWTAndSeed(revokedJWT, string(seed))); err == nil {
		t.Fatal("revoked user accepted")
	}
}

// A connection ends when the JWT it logged in with expires.
func TestJWT_ExpiryEndsTheConnection(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	akp, ac := newAccount(t)
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")
	errs := make(chan error, 8)
	closed := make(chan struct{})
	mustNATS(t, b, nats.NoReconnect(),
		newUser(t, akp, func(uc *jwt.UserClaims) { uc.Expires = time.Now().Add(3 * time.Second).Unix() }),
		nats.ErrorHandler(func(_ *nats.Conn, _ *nats.Subscription, err error) { errs <- err }),
		nats.ClosedHandler(func(*nats.Conn) { close(closed) }))
	select {
	case <-closed:
	case <-time.After(15 * time.Second):
		t.Fatal("still connected after the user JWT expired")
	}
	select {
	case err := <-errs:
		if !errors.Is(err, nats.ErrAuthExpired) {
			t.Fatalf("got %v", err)
		}
	default:
		t.Fatal("closed without an error")
	}
}

// An expired account keeps its own users out, not the broker from starting.
func TestJWT_ExpiredAccount(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	expiredKP, expired := newAccount(t)
	expired.Expires = time.Now().Add(-time.Hour).Unix()
	o.addAccount(t, expired)
	akp, ac := newAccount(t)
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")
	if _, err := tryNATS(b, newUser(t, expiredKP, nil)); err == nil {
		t.Fatal("user of an expired account accepted")
	}
	roundTrip(t, mustNATS(t, b, newUser(t, akp, nil)), uniq("valid"))
}

func TestJWT_SigningKeysAndBearerTokens(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	akp, ac := newAccount(t)
	signer, _ := nkeys.CreateAccount()
	signerPub, _ := signer.PublicKey()
	ac.SigningKeys.Add(signerPub)
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")

	nc := mustNATS(t, b, newUser(t, signer, func(uc *jwt.UserClaims) { uc.IssuerAccount = ac.Subject }))
	roundTrip(t, nc, uniq("signer"))
	// A bearer token needs no signature of the nonce
	kp, _ := nkeys.CreateUser()
	pub, _ := kp.PublicKey()
	uc := jwt.NewUserClaims(pub)
	uc.BearerToken = true
	bearer, _ := uc.Encode(akp)
	nc = mustNATS(t, b, nats.UserJWT(
		func() (string, error) { return bearer, nil },
		func([]byte) ([]byte, error) { return nil, nil },
	))
	roundTrip(t, nc, uniq("bearer"))
}

// The template of a scoped signing key decides about its users, not their JWTs.
func TestJWT_ScopedSigningKeys(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	_, ac := newAccount(t)
	ac.DefaultPermissions.Sub.Allow.Add("default", "_INBOX.>")
	scope := func(edit func(*jwt.UserPermissionLimits)) nkeys.KeyPair {
		kp, _ := nkeys.CreateAccount()
		s := jwt.NewUserScope()
		s.Key, _ = kp.PublicKey()
		edit(&s.Template)
		ac.SigningKeys.AddScopedSigner(s)
		return kp
	}
	plain := scope(func(l *jwt.UserPermissionLimits) { l.Sub.Allow.Add("only.>", "_INBOX.>") })
	empty := scope(func(*jwt.UserPermissionLimits) {})
	src := scope(func(l *jwt.UserPermissionLimits) { l.Src = []string{"10.1.2.3/32"} })
	types := scope(func(l *jwt.UserPermissionLimits) { l.AllowedConnectionTypes.Add(jwt.ConnectionTypeMqtt) })
	proxy := scope(func(l *jwt.UserPermissionLimits) { l.ProxyRequired = true })
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")
	user := func(key nkeys.KeyPair, own func(*jwt.UserClaims)) nats.Option {
		return newUser(t, key, func(uc *jwt.UserClaims) {
			uc.SetScoped(true)
			uc.IssuerAccount = ac.Subject
			if own != nil {
				own(uc)
			}
		})
	}

	nc := mustNATS(t, b, user(plain, nil))
	roundTrip(t, nc, "only."+uniq("scoped"))
	expectSubscribeViolation(t, nc, "other")
	// Without permissions in the template, those of the account apply
	nc = mustNATS(t, b, user(empty, nil))
	roundTrip(t, nc, "default")
	expectSubscribeViolation(t, nc, "other")
	for name, refused := range map[string]nats.Option{
		"source address":  user(src, nil),
		"connection type": user(types, nil),
		"proxy":           user(proxy, nil),
		"own permissions": user(plain, func(uc *jwt.UserClaims) { uc.Sub.Allow.Add(">") }),
		"own bearer":      user(plain, func(uc *jwt.UserClaims) { uc.BearerToken = true }),
	} {
		if _, err := tryNATS(b, refused); err == nil {
			t.Errorf("%s: accepted", name)
		}
	}
}

// With strict_signing_key_usage, the key of the account itself signs no users.
func TestJWT_StrictSigningKeyUsage(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	oc, _ := jwt.DecodeOperatorClaims(o.jwt)
	opSigner, _ := nkeys.CreateOperator()
	opSignerPub, _ := opSigner.PublicKey()
	oc.SigningKeys.Add(opSignerPub)
	oc.StrictSigningKeyUsage = true
	o.jwt, _ = oc.Encode(o.kp)
	o.kp = opSigner
	o.addAccount(t, jwt.NewAccountClaims(o.sysPub))
	akp, ac := newAccount(t)
	signer, _ := nkeys.CreateAccount()
	signerPub, _ := signer.PublicKey()
	ac.SigningKeys.Add(signerPub)
	o.addAccount(t, ac)
	b := startBroker(t, o.config(), "")
	user := func(key nkeys.KeyPair) nats.Option {
		return newUser(t, key, func(uc *jwt.UserClaims) { uc.IssuerAccount = ac.Subject })
	}
	roundTrip(t, mustNATS(t, b, user(signer)), uniq("strict"))
	if _, err := tryNATS(b, user(akp)); err == nil {
		t.Fatal("user signed by the key of the account accepted")
	}
}

func TestJWT_AccountsImportsAndJetStream(t *testing.T) {
	requireTier(t, "jwt")
	o := newOperator(t)
	pkp, producer := newAccount(t)
	producer.Exports.Add(
		&jwt.Export{Subject: "events.>", Type: jwt.Stream},
		&jwt.Export{Subject: "svc.time", Type: jwt.Service},
	)
	o.addAccount(t, producer)
	ckp, consumer := newAccount(t)
	consumer.Imports.Add(
		&jwt.Import{Account: producer.Subject, Subject: "events.>", LocalSubject: "producer.events.>", Type: jwt.Stream},
		&jwt.Import{Account: producer.Subject, Subject: "svc.time", LocalSubject: "time", Type: jwt.Service},
	)
	consumer.Limits.JetStreamLimits.DiskStorage = -1
	consumer.Limits.JetStreamLimits.MemoryStorage = -1
	o.addAccount(t, consumer)
	b := startBroker(t, o.config(), "")

	p := mustNATS(t, b, newUser(t, pkp, nil))
	c := mustNATS(t, b, newUser(t, ckp, nil))
	imported, _ := c.SubscribeSync("producer.events.>")
	plain, _ := c.SubscribeSync("events.>")
	c.Flush()
	p.Subscribe("svc.time", func(m *nats.Msg) { m.Respond([]byte("noon")) })
	p.Flush()

	p.Publish("events.door", []byte("open"))
	p.Flush()
	if m, err := imported.NextMsg(3 * time.Second); err != nil || m.Subject != "producer.events.door" {
		t.Fatalf("imported stream: %v %v", m, err)
	}
	if m, err := plain.NextMsg(300 * time.Millisecond); err == nil {
		t.Fatalf("unmapped subject %s delivered", m.Subject)
	}
	if m, err := c.Request("time", nil, 3*time.Second); err != nil || string(m.Data) != "noon" {
		t.Fatalf("imported service: %v %v", m, err)
	}

	js, _ := c.JetStream()
	if _, err := js.AddStream(&nats.StreamConfig{Name: "EVENTS", Subjects: []string{"producer.events.>"}}); err != nil {
		t.Fatalf("JetStream in the account with JetStream limits: %v", err)
	}
	pjs, _ := p.JetStream(nats.MaxWait(2 * time.Second))
	if _, err := pjs.AccountInfo(); !errors.Is(err, nats.ErrJetStreamNotEnabledForAccount) {
		t.Fatalf("account without JetStream limits: got %v", err)
	}
}
