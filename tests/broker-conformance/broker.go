package conformance

import (
	"context"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"time"
)

// Broker kinds understood by the harness.
//
//	nats          reference nats-server (Go), NATS + JetStream + MQTT
//	mosquitto     reference mosquitto, MQTT only
//	tedge-broker  thin-edge.io's broker (the tedge binary run as tedge-broker);
//	              it reads the same (subset of the) nats-server config format
//	mqtt-cmd      any MQTT-only broker started from a command line
const (
	KindNATS        = "nats"
	KindMosquitto   = "mosquitto"
	KindTedgeBroker = "tedge-broker"
	// KindMQTTCmd is any MQTT-only broker started from a command line.
	// BROKER_ARGS is an argument template; {mqtt_port} and {store} are
	// substituted.
	KindMQTTCmd = "mqtt-cmd"
)

// kindAliases maps old kind names to the current ones. "cats" is the name
// the suite used before it moved into thin-edge.io.
var kindAliases = map[string]string{
	"cats":        KindTedgeBroker,
	"nats-server": KindNATS,
}

// canonicalKind resolves an alias to its kind. Unknown kinds are returned
// unchanged, and rejected when the broker is started.
func canonicalKind(kind string) string {
	if k, ok := kindAliases[kind]; ok {
		return k
	}
	return kind
}

// knownKind reports whether kind (after resolving aliases) is supported.
func knownKind(kind string) bool {
	switch canonicalKind(kind) {
	case KindNATS, KindMosquitto, KindTedgeBroker, KindMQTTCmd:
		return true
	}
	return false
}

// env returns the first non-empty of the given environment variables, so the
// old CATS_* names keep working next to the BROKER_* ones.
func env(names ...string) string {
	for _, n := range names {
		if v := os.Getenv(n); v != "" {
			return v
		}
	}
	return ""
}

// Broker is a broker process started by the harness on free local ports.
type Broker struct {
	Kind     string
	Bin      string
	Dir      string
	Port     int // NATS client port (0 for mosquitto)
	MQTTPort int
	// SkipMQTTPort is set when no MQTT tier is enabled, so a prototype
	// without MQTT is not expected to open the port.
	SkipMQTTPort bool
	// Extra is appended to the generated nats-server style configuration,
	// and MQTTExtra to its mqtt block.
	Extra     string
	MQTTExtra string
	cmd       *exec.Cmd
	logFile   *os.File

	versionOnce sync.Once
	version     []int
}

var versionRe = regexp.MustCompile(`(?:version |v)(\d+)\.(\d+)\.(\d+)`)

// parseVersion returns the first "version major.minor.patch" or
// "vmajor.minor.patch" in the output of a broker's version command
// ("mosquitto version 2.0.18", "nats-server: v2.15.3"), or nil if there is
// none.
func parseVersion(out string) []int {
	m := versionRe.FindStringSubmatch(out)
	if m == nil {
		return nil
	}
	v := make([]int, 3)
	for i := range v {
		v[i], _ = strconv.Atoi(m[i+1])
	}
	return v
}

// versionBefore reports whether version v is older than want (both
// major, minor, patch).
func versionBefore(v, want []int) bool {
	for i := 0; i < len(v) && i < len(want); i++ {
		if v[i] != want[i] {
			return v[i] < want[i]
		}
	}
	return len(v) < len(want)
}

func formatVersion(v []int) string {
	parts := make([]string, len(v))
	for i, n := range v {
		parts[i] = strconv.Itoa(n)
	}
	return strings.Join(parts, ".")
}

// Version returns the version of a reference broker as major, minor, patch,
// read once from its binary (mosquitto -h, nats-server --version). It is nil
// for other kinds and when the binary does not tell.
func (b *Broker) Version() []int {
	b.versionOnce.Do(func() {
		var flag string
		switch b.Kind {
		case KindMosquitto:
			flag = "-h"
		case KindNATS:
			flag = "--version"
		default:
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		// mosquitto -h prints its usage to stdout and exits non-zero
		out, _ := exec.CommandContext(ctx, b.Bin, flag).Output()
		b.version = parseVersion(string(out))
	})
	return b.version
}

func freePort() (int, error) {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port, nil
}

// NewBroker allocates ports and a working directory, but does not start it.
func NewBroker(kind, bin, dir string) (*Broker, error) {
	if !knownKind(kind) {
		return nil, fmt.Errorf("unknown broker kind %q", kind)
	}
	b := &Broker{Kind: canonicalKind(kind), Bin: bin, Dir: dir}
	var err error
	if kind != KindMosquitto && kind != KindMQTTCmd {
		if b.Port, err = freePort(); err != nil {
			return nil, err
		}
	}
	if b.MQTTPort, err = freePort(); err != nil {
		return nil, err
	}
	return b, os.MkdirAll(filepath.Join(dir, "store"), 0o755)
}

// NATSConfig renders the nats-server style config used for nats and tedge-broker.
func NATSConfig(port, mqttPort int, storeDir, mqttExtra string) string {
	return fmt.Sprintf(`server_name: broker_conformance
listen: 127.0.0.1:%d
jetstream {
  store_dir: %q
}
mqtt {
  listen: 127.0.0.1:%d
%s}
`, port, storeDir, mqttPort, mqttExtra)
}

// MosquittoConfig renders a minimal mosquitto config with persistence on.
func MosquittoConfig(mqttPort int, storeDir string) string {
	return fmt.Sprintf(`listener %d 127.0.0.1
allow_anonymous true
persistence true
persistence_location %s/
`, mqttPort, strings.TrimSuffix(storeDir, "/"))
}

// runtimeDir is in RAM and stays the same when the broker is restarted, so that
// the tests that kill the broker find what it left there
func (b *Broker) runtimeDir() string {
	return filepath.Join(runtimeRoot, strings.ReplaceAll(b.Dir, "/", "_"))
}

// runtimeRoot has the runtimeDir of every broker of this run; TestMain removes it
var runtimeRoot = fmt.Sprintf("/dev/shm/broker-conformance-%d", os.Getpid())

func (b *Broker) args() ([]string, error) {
	store := filepath.Join(b.Dir, "store")
	var conf string
	switch b.Kind {
	case KindNATS, KindTedgeBroker:
		conf = NATSConfig(b.Port, b.MQTTPort, store, b.MQTTExtra) + b.Extra
		if b.Kind == KindTedgeBroker && runtime.GOOS == "linux" {
			// As on a device, where it is in /run. nats-server has no such setting.
			conf = strings.Replace(conf, "jetstream {\n", fmt.Sprintf("jetstream {\n  runtime_dir: %q\n", b.runtimeDir()), 1)
		}
	case KindMosquitto:
		conf = MosquittoConfig(b.MQTTPort, store)
	case KindMQTTCmd:
		var args []string
		for _, a := range strings.Fields(env("BROKER_ARGS", "CATS_BROKER_ARGS")) {
			a = strings.ReplaceAll(a, "{mqtt_port}", fmt.Sprint(b.MQTTPort))
			args = append(args, strings.ReplaceAll(a, "{store}", store))
		}
		return args, nil
	default:
		return nil, fmt.Errorf("unknown broker kind %q", b.Kind)
	}
	path := filepath.Join(b.Dir, "broker.conf")
	if err := os.WriteFile(path, []byte(conf), 0o644); err != nil {
		return nil, err
	}
	return []string{"-c", path}, nil
}

// Start launches the broker and waits until its ports accept connections.
func (b *Broker) Start() error {
	args, err := b.args()
	if err != nil {
		return err
	}
	b.logFile, err = os.OpenFile(filepath.Join(b.Dir, "broker.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	b.cmd = exec.Command(b.Bin, args...)
	b.cmd.Stdout = b.logFile
	b.cmd.Stderr = b.logFile
	if err := b.cmd.Start(); err != nil {
		return err
	}
	for _, p := range []int{b.Port, b.MQTTPort} {
		if p == 0 || (p == b.MQTTPort && b.SkipMQTTPort) {
			continue
		}
		if err := waitPort(p, 15*time.Second); err != nil {
			b.Stop()
			return fmt.Errorf("broker did not open port %d (see %s): %w", p, b.logFile.Name(), err)
		}
	}
	return nil
}

// Stop terminates the broker gracefully (SIGTERM), falling back to SIGKILL.
func (b *Broker) Stop() {
	if b.cmd == nil || b.cmd.Process == nil {
		return
	}
	_ = b.cmd.Process.Signal(os.Interrupt)
	done := make(chan struct{})
	go func() { _ = b.cmd.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		_ = b.cmd.Process.Kill()
		<-done
	}
	b.cmd = nil
	if b.logFile != nil {
		b.logFile.Close()
	}
}

// Kill terminates the broker with SIGKILL, simulating a crash or power loss.
func (b *Broker) Kill() {
	if b.cmd == nil || b.cmd.Process == nil {
		return
	}
	_ = b.cmd.Process.Kill()
	_ = b.cmd.Wait()
	b.cmd = nil
	if b.logFile != nil {
		b.logFile.Close()
	}
}

func (b *Broker) NATSURL() string { return fmt.Sprintf("nats://127.0.0.1:%d", b.Port) }
func (b *Broker) MQTTURL() string { return fmt.Sprintf("tcp://127.0.0.1:%d", b.MQTTPort) }

func waitPort(port int, timeout time.Duration) error {
	deadline := time.Now().Add(timeout)
	var err error
	for time.Now().Before(deadline) {
		var c net.Conn
		c, err = net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), 200*time.Millisecond)
		if err == nil {
			c.Close()
			return nil
		}
		time.Sleep(50 * time.Millisecond)
	}
	return err
}
