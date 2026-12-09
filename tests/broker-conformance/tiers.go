package conformance

import (
	"fmt"
	"sort"
	"strings"
	"sync"
)

// A Tier is a group of tests for one feature area, such as "core" (core NATS)
// or "mqtt" (MQTT 3.1.1). Each *_test.go file registers the tiers it holds
// from an init function, so adding a tier is adding one file:
//
//	func init() {
//		RegisterTier(Tier{Name: "kv", Prefix: "TestKV_", Kinds: NATSKinds})
//	}
//
// and each test of the tier starts with requireTier(t, "kv").
type Tier struct {
	// Name is what BROKER_TIERS and requireTier refer to.
	Name string
	// Prefix is the common prefix of the tier's test names, e.g. "TestKV_",
	// so results can be grouped by tier from `go test -json` output.
	Prefix string
	// Kinds are the broker kinds that run the tier unless BROKER_TIERS says
	// otherwise. Use NATSKinds for features of nats-server, MQTTKinds for
	// plain MQTT that mosquitto also has.
	Kinds []string
	// UsesMQTT is set when the tier needs the MQTT listener; without any such
	// tier the harness does not wait for the MQTT port to open.
	UsesMQTT bool
	// Description is a one-line summary, printed by TestListTiers.
	Description string
}

var (
	// NATSKinds run tiers that need NATS (and JetStream): nats-server and
	// tedge-broker.
	NATSKinds = []string{KindNATS, KindTedgeBroker}
	// MQTTKinds run plain MQTT 3.1.1 tiers: every broker kind.
	MQTTKinds = []string{KindNATS, KindTedgeBroker, KindMosquitto, KindMQTTCmd}
)

var (
	registryMu sync.Mutex
	registry   = map[string]Tier{}
)

// RegisterTier adds a tier to the registry. It panics on a duplicate or an
// incomplete registration, which shows up as soon as the package is built.
func RegisterTier(t Tier) {
	registryMu.Lock()
	defer registryMu.Unlock()
	if err := validateTier(t); err != nil {
		panic(err)
	}
	if _, dup := registry[t.Name]; dup {
		panic(fmt.Sprintf("conformance: tier %q registered twice", t.Name))
	}
	for _, other := range registry {
		if strings.HasPrefix(t.Prefix, other.Prefix) || strings.HasPrefix(other.Prefix, t.Prefix) {
			panic(fmt.Sprintf("conformance: tier %q prefix %q overlaps tier %q prefix %q", t.Name, t.Prefix, other.Name, other.Prefix))
		}
	}
	registry[t.Name] = t
}

func validateTier(t Tier) error {
	if t.Name == "" || strings.ContainsAny(t.Name, ", \t") {
		return fmt.Errorf("conformance: invalid tier name %q", t.Name)
	}
	if !strings.HasPrefix(t.Prefix, "Test") || !strings.HasSuffix(t.Prefix, "_") {
		return fmt.Errorf("conformance: tier %q prefix %q must look like TestXxx_", t.Name, t.Prefix)
	}
	if len(t.Kinds) == 0 {
		return fmt.Errorf("conformance: tier %q has no broker kinds", t.Name)
	}
	for _, k := range t.Kinds {
		if canonicalKind(k) != k {
			return fmt.Errorf("conformance: tier %q names unknown or alias broker kind %q", t.Name, k)
		}
	}
	return nil
}

// LookupTier returns the registered tier with the given name.
func LookupTier(name string) (Tier, bool) {
	registryMu.Lock()
	defer registryMu.Unlock()
	t, ok := registry[name]
	return t, ok
}

// Tiers returns every registered tier, sorted by name.
func Tiers() []Tier {
	registryMu.Lock()
	defer registryMu.Unlock()
	out := make([]Tier, 0, len(registry))
	for _, t := range registry {
		out = append(out, t)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

// DefaultTiers lists the tiers a broker kind runs by default, sorted by name.
func DefaultTiers(kind string) []string {
	kind = canonicalKind(kind)
	var out []string
	for _, t := range Tiers() {
		for _, k := range t.Kinds {
			if k == kind {
				out = append(out, t.Name)
				break
			}
		}
	}
	return out
}

// ParseTiers turns a BROKER_TIERS value (a comma separated list) into the
// set of enabled tiers. An unknown tier name is an error, so a typo does not
// silently skip every test.
func ParseTiers(list string) (map[string]bool, error) {
	set := map[string]bool{}
	for _, name := range strings.Split(list, ",") {
		name = strings.TrimSpace(name)
		if name == "" {
			continue
		}
		if _, ok := LookupTier(name); !ok {
			return nil, fmt.Errorf("unknown tier %q (known: %s)", name, strings.Join(tierNames(), ", "))
		}
		set[name] = true
	}
	return set, nil
}

// TierOfTest returns the tier a test belongs to, by its name prefix.
func TierOfTest(test string) (Tier, bool) {
	for _, t := range Tiers() {
		if strings.HasPrefix(test, t.Prefix) {
			return t, true
		}
	}
	return Tier{}, false
}

// usesMQTT reports whether any enabled tier needs the MQTT listener.
func usesMQTT(enabled map[string]bool) bool {
	for name := range enabled {
		if t, ok := LookupTier(name); ok && t.UsesMQTT {
			return true
		}
	}
	return false
}

func tierNames() []string {
	var names []string
	for _, t := range Tiers() {
		names = append(names, t.Name)
	}
	return names
}
