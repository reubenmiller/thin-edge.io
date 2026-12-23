package conformance

// Black-box conformance suite. The same tests run against the reference
// brokers (nats-server, mosquitto) and against tedge-broker, so tedge-broker
// is held to their behaviour tier by tier.
//
// Environment (the CATS_* names of the original suite are still accepted):
//
//	BROKER_KIND   nats | mosquitto | tedge-broker | mqtt-cmd   (required; "cats" = tedge-broker)
//	BROKER_BIN    path to the broker binary                     (required)
//	BROKER_TIERS  comma list overriding the default tiers for the kind
//	BROKER_ARGS   argument template for kind mqtt-cmd
//	BROKER_STRICT 1 to fail, rather than skip, checks a reference broker is
//	              known to fail (see knownDeviation)
//
// Each test name starts with its tier's prefix, e.g. TestJS_..., so results
// can be grouped by tier from `go test -json` output. Tiers register
// themselves, see tiers.go.

import (
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/nats-io/nats.go"
)

var (
	broker *Broker
	tiers  = map[string]bool{}
)

func TestMain(m *testing.M) {
	kind := env("BROKER_KIND", "CATS_BROKER_KIND")
	bin := env("BROKER_BIN", "CATS_BROKER_BIN")
	if kind == "" || bin == "" {
		// Without a broker only the harness's own tests can run.
		fmt.Fprintln(os.Stderr, "BROKER_KIND and BROKER_BIN are not set: running the harness self-tests only")
		os.Exit(m.Run())
	}
	if !knownKind(kind) {
		fmt.Fprintf(os.Stderr, "unknown BROKER_KIND %q\n", kind)
		os.Exit(2)
	}
	list := strings.Join(DefaultTiers(kind), ",")
	if v := env("BROKER_TIERS", "CATS_TIERS"); v != "" {
		list = v
	}
	var err error
	if tiers, err = ParseTiers(list); err != nil {
		fmt.Fprintln(os.Stderr, "BROKER_TIERS:", err)
		os.Exit(2)
	}
	dir, err := os.MkdirTemp("", "broker-conformance-")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	broker, err = NewBroker(kind, bin, dir)
	if err == nil {
		broker.SkipMQTTPort = !usesMQTT(tiers)
		err = broker.Start()
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "start broker:", err)
		os.Exit(2)
	}
	code := m.Run()
	broker.Stop()
	os.RemoveAll(runtimeRoot)
	if code == 0 {
		os.RemoveAll(dir)
	} else {
		fmt.Fprintln(os.Stderr, "broker dir kept for inspection:", dir)
	}
	os.Exit(code)
}

// requireTier skips the test when the tier is not enabled for this broker.
// A tier that is not registered is a bug in the suite and fails the test.
func requireTier(t *testing.T, tier string) {
	t.Helper()
	reg, ok := LookupTier(tier)
	if !ok {
		t.Fatalf("tier %q is not registered (see tiers.go)", tier)
	}
	if !strings.HasPrefix(t.Name(), reg.Prefix) {
		t.Fatalf("test %s is in tier %q, whose tests must start with %q", t.Name(), tier, reg.Prefix)
	}
	if broker == nil {
		t.Skip("no broker under test (BROKER_KIND and BROKER_BIN are not set)")
	}
	if !tiers[tier] {
		t.Skipf("tier %q not enabled for broker kind %q", tier, broker.Kind)
	}
}

// knownDeviation reports whether the broker under test is a reference broker
// that is known to fail a check because tedge-broker promises more than it
// does (for example durability across a crash). The test then skips or relaxes
// that check and logs why. With BROKER_STRICT=1 it returns false, so the
// reference's actual behaviour shows up as a failure.
func knownDeviation(t *testing.T, reason string, kinds ...string) bool {
	t.Helper()
	if env("BROKER_STRICT") == "1" {
		return false
	}
	for _, k := range kinds {
		if canonicalKind(k) == broker.Kind {
			t.Logf("known deviation of %s, check relaxed (BROKER_STRICT=1 enforces it): %s", broker.Kind, reason)
			return true
		}
	}
	return false
}

// skipKnownDeviation skips the test when knownDeviation is true.
func skipKnownDeviation(t *testing.T, reason string, kinds ...string) {
	t.Helper()
	if knownDeviation(t, reason, kinds...) {
		t.Skipf("%s: %s", broker.Kind, reason)
	}
}

// knownDeviationBefore is knownDeviation for a reference broker older than
// fixedIn (major, minor, patch): later releases have the behaviour, so they,
// and a broker whose version is unknown, are held to the check.
func knownDeviationBefore(t *testing.T, reason, kind string, fixedIn ...int) bool {
	t.Helper()
	if canonicalKind(kind) != broker.Kind {
		return false
	}
	v := broker.Version()
	if v == nil || !versionBefore(v, fixedIn) {
		return false
	}
	return knownDeviation(t, fmt.Sprintf("%s (version %s, fixed in %s)", reason, formatVersion(v), formatVersion(fixedIn)), kind)
}

// skipKnownDeviationBefore skips the test when knownDeviationBefore is true.
func skipKnownDeviationBefore(t *testing.T, reason, kind string, fixedIn ...int) {
	t.Helper()
	if knownDeviationBefore(t, reason, kind, fixedIn...) {
		t.Skipf("%s %s: %s (fixed in %s)", broker.Kind, formatVersion(broker.Version()), reason, formatVersion(fixedIn))
	}
}

// tierEnabled reports whether a tier runs against this broker.
func tierEnabled(tier string) bool { return tiers[tier] }

func connectNATS(t *testing.T) *nats.Conn {
	t.Helper()
	nc, err := nats.Connect(broker.NATSURL(), nats.Timeout(5*time.Second), nats.MaxReconnects(0))
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	t.Cleanup(nc.Close)
	return nc
}

func uniq(prefix string) string {
	return fmt.Sprintf("%s%d", prefix, time.Now().UnixNano())
}
