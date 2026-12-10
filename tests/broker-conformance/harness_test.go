package conformance

// Self-tests of the harness. They need no broker, so they also run with
// BROKER_KIND unset: go test ./...

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"
)

// testFuncs maps each Test function of the package to the tier named by its
// first requireTier call ("" when it has none).
func testFuncs(t *testing.T) map[string]string {
	t.Helper()
	files, err := filepath.Glob("*_test.go")
	if err != nil {
		t.Fatal(err)
	}
	out := map[string]string{}
	fset := token.NewFileSet()
	for _, f := range files {
		file, err := parser.ParseFile(fset, f, nil, 0)
		if err != nil {
			t.Fatal(err)
		}
		for _, d := range file.Decls {
			fn, ok := d.(*ast.FuncDecl)
			if !ok || fn.Recv != nil || !strings.HasPrefix(fn.Name.Name, "Test") || fn.Name.Name == "TestMain" {
				continue
			}
			tier := ""
			ast.Inspect(fn.Body, func(n ast.Node) bool {
				if tier != "" {
					return false
				}
				call, ok := n.(*ast.CallExpr)
				if !ok {
					return true
				}
				if id, ok := call.Fun.(*ast.Ident); ok && id.Name == "requireTier" && len(call.Args) == 2 {
					if lit, ok := call.Args[1].(*ast.BasicLit); ok {
						tier, _ = strconv.Unquote(lit.Value)
					}
				}
				return true
			})
			out[fn.Name.Name] = tier
		}
	}
	return out
}

// Every conformance test belongs to a registered tier and carries its prefix,
// and none was lost when the suite moved.
func TestHarness_EveryTestIsInItsTier(t *testing.T) {
	n := 0
	for name, tier := range testFuncs(t) {
		if strings.HasPrefix(name, "TestHarness_") {
			continue
		}
		n++
		reg, ok := LookupTier(tier)
		if !ok {
			t.Errorf("%s: requireTier names unregistered tier %q", name, tier)
			continue
		}
		if byPrefix, _ := TierOfTest(name); byPrefix.Name != tier {
			t.Errorf("%s: requireTier(%q) but its name has the prefix of tier %q, not %s", name, tier, byPrefix.Name, reg.Prefix)
		}
	}
	if n < 42 {
		t.Errorf("found %d conformance tests, want at least 42", n)
	}
}

func TestHarness_KindAliases(t *testing.T) {
	if got := canonicalKind("cats"); got != KindTedgeBroker {
		t.Errorf("cats resolves to %q", got)
	}
	if !knownKind("cats") || !knownKind(KindTedgeBroker) || knownKind("nope") {
		t.Error("knownKind")
	}
	if !reflect.DeepEqual(DefaultTiers("cats"), DefaultTiers(KindTedgeBroker)) {
		t.Error("cats and tedge-broker have different default tiers")
	}
	if _, err := NewBroker("nope", "x", t.TempDir()); err == nil {
		t.Error("NewBroker accepted an unknown kind")
	}
	b, err := NewBroker("cats", "x", t.TempDir())
	if err != nil || b.Kind != KindTedgeBroker {
		t.Errorf("NewBroker(cats) = %+v, %v", b, err)
	}
}

// The original tiers run by default for the kinds they were written for.
// Tiers added later register themselves, so they are allowed on top; each
// must still name its kinds.
func TestHarness_DefaultTiers(t *testing.T) {
	all := []string{"core", "interop", "js", "js-restart", "kv", "mqtt", "mqtt-flow", "mqtt-restart", "mqtt-robust", "robust", "secure"}
	mqttOnly := []string{"mqtt", "mqtt-flow", "mqtt-restart", "mqtt-robust"}
	want := map[string][]string{
		KindMosquitto:   mqttOnly,
		KindMQTTCmd:     mqttOnly,
		KindNATS:        all,
		KindTedgeBroker: all,
	}
	// Tiers added since (each in its own file) may extend the lists, so
	// check that these are there rather than that they are all.
	for kind, w := range want {
		got := DefaultTiers(kind)
		have := map[string]bool{}
		for _, tier := range got {
			have[tier] = true
		}
		for _, tier := range w {
			if !have[tier] {
				t.Errorf("DefaultTiers(%s) = %v, missing %q", kind, got, tier)
			}
		}
		for _, tier := range got {
			reg, _ := LookupTier(tier)
			if !slices.Contains(reg.Kinds, kind) {
				t.Errorf("DefaultTiers(%s) has %q, which does not list that kind", kind, tier)
			}
		}
	}
}

func TestHarness_ParseTiers(t *testing.T) {
	got, err := ParseTiers(" core, js ,,")
	if err != nil || !got["core"] || !got["js"] || len(got) != 2 {
		t.Errorf("ParseTiers = %v, %v", got, err)
	}
	if _, err := ParseTiers("core,jetstream"); err == nil {
		t.Error("unknown tier accepted")
	}
	if usesMQTT(map[string]bool{"core": true, "js": true}) {
		t.Error("core and js do not use MQTT")
	}
	if !usesMQTT(map[string]bool{"core": true, "secure": true}) {
		t.Error("secure uses MQTT")
	}
}

func TestHarness_RegisterTierRejects(t *testing.T) {
	bad := []Tier{
		{Name: "", Prefix: "TestX_", Kinds: NATSKinds},
		{Name: "x", Prefix: "X_", Kinds: NATSKinds},
		{Name: "x", Prefix: "TestX_"},
		{Name: "x", Prefix: "TestX_", Kinds: []string{"cats"}},
		{Name: "core", Prefix: "TestX_", Kinds: NATSKinds},
		{Name: "x", Prefix: "TestCore_", Kinds: NATSKinds},
	}
	for _, tier := range bad {
		func() {
			defer func() {
				if recover() == nil {
					t.Errorf("RegisterTier(%+v) did not panic", tier)
				}
			}()
			RegisterTier(tier)
		}()
	}
}

// TestHarness_ListTiers prints the registry: go test -run ListTiers -v
func TestHarness_ListTiers(t *testing.T) {
	for _, tier := range Tiers() {
		t.Logf("%-13s %-17s kinds=%s mqtt=%v  %s", tier.Name, tier.Prefix, strings.Join(tier.Kinds, ","), tier.UsesMQTT, tier.Description)
	}
}

func TestHarness_Version(t *testing.T) {
	for _, tc := range []struct {
		out  string
		want []int
	}{
		{"mosquitto version 2.0.18\n\nmosquitto is an MQTT v5.0/v3.1.1/v3.1 broker.", []int{2, 0, 18}},
		{"nats-server: v2.15.3", []int{2, 15, 3}},
		{"1796945678: mosquitto version 2.1.2 terminating", []int{2, 1, 2}},
		{"no version here 1.2.3", nil},
	} {
		if got := parseVersion(tc.out); !reflect.DeepEqual(got, tc.want) {
			t.Errorf("parseVersion(%q) = %v, want %v", tc.out, got, tc.want)
		}
	}
	for _, tc := range []struct {
		v, fixed []int
		before   bool
	}{
		{[]int{2, 0, 18}, []int{2, 0, 21}, true},
		{[]int{2, 0, 18}, []int{2, 1, 0}, true},
		{[]int{2, 0, 21}, []int{2, 0, 21}, false},
		{[]int{2, 1, 2}, []int{2, 1, 0}, false},
		{[]int{3, 0, 0}, []int{2, 1, 0}, false},
	} {
		if got := versionBefore(tc.v, tc.fixed); got != tc.before {
			t.Errorf("versionBefore(%v, %v) = %v", tc.v, tc.fixed, got)
		}
	}
}
