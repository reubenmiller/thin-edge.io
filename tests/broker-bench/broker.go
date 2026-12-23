package main

import (
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

// Broker kinds. tedge-run-all is the tedge binary running `tedge run all`
// with broker.enable: the broker inside the agent's process, as deployed.
const (
	KindTedgeBroker = "tedge-broker"
	KindTedgeRunAll = "tedge-run-all"
	KindNATS        = "nats"
	KindMosquitto   = "mosquitto"
)

// hasNATS reports whether the kind serves NATS and JetStream.
func hasNATS(kind string) bool { return kind != KindMosquitto }

// broker is one broker process on free local ports, in its own directory.
type broker struct {
	kind     string
	bin      string
	dir      string
	runDir   string // in RAM; removed by stop
	natsPort int
	mqttPort int
	cmd      *exec.Cmd
	log      *os.File
}

func freePort() int {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port
}

func startBroker(kind, bin, parent string) (*broker, error) {
	dir, err := os.MkdirTemp(parent, kind+"-")
	if err != nil {
		return nil, err
	}
	b := &broker{kind: kind, bin: bin, dir: dir, mqttPort: freePort()}
	if hasNATS(kind) {
		b.natsPort = freePort()
	}
	store := filepath.Join(dir, "store")
	if err := os.MkdirAll(store, 0o755); err != nil {
		return nil, err
	}
	var args []string
	switch kind {
	case KindNATS, KindTedgeBroker:
		// The same file for both: what the conformance suite gives them
		extra := ""
		if kind == KindTedgeBroker && runtime.GOOS == "linux" {
			// As on a device, where it is in /run
			run, err := os.MkdirTemp("/dev/shm", "broker-bench-")
			if err == nil {
				b.runDir = run
				extra = fmt.Sprintf("  runtime_dir: %q\n", run)
			}
		}
		conf := fmt.Sprintf("server_name: bench\nlisten: 127.0.0.1:%d\njetstream {\n  store_dir: %q\n%s}\nmqtt {\n  listen: 127.0.0.1:%d\n}\n",
			b.natsPort, store, extra, b.mqttPort)
		path := filepath.Join(dir, "broker.conf")
		if err := os.WriteFile(path, []byte(conf), 0o644); err != nil {
			return nil, err
		}
		args = []string{"-c", path}
		if kind == KindTedgeBroker {
			// The multi-call binary picks the broker by its name
			link := filepath.Join(dir, "tedge-broker")
			if err := os.Symlink(b.bin, link); err != nil {
				return nil, err
			}
			b.bin = link
			args = append(args, "--config-dir", dir)
		}
	case KindMosquitto:
		conf := fmt.Sprintf("listener %d 127.0.0.1\nallow_anonymous true\npersistence true\npersistence_location %s/\n",
			b.mqttPort, store)
		path := filepath.Join(dir, "mosquitto.conf")
		if err := os.WriteFile(path, []byte(conf), 0o644); err != nil {
			return nil, err
		}
		args = []string{"-c", path}
	case KindTedgeRunAll:
		if err := writeTedgeToml(b, dir, store); err != nil {
			return nil, err
		}
		link := filepath.Join(dir, "tedge")
		if err := os.Symlink(b.bin, link); err != nil {
			return nil, err
		}
		b.bin = link
		args = []string{"run", "all", "--config-dir", dir}
	default:
		return nil, fmt.Errorf("unknown broker kind %q", kind)
	}
	if b.log, err = os.Create(filepath.Join(dir, "broker.log")); err != nil {
		return nil, err
	}
	b.cmd = exec.Command(b.bin, args...)
	b.cmd.Stdout, b.cmd.Stderr = b.log, b.log
	if err := b.cmd.Start(); err != nil {
		return nil, err
	}
	for _, p := range []int{b.natsPort, b.mqttPort} {
		if p == 0 {
			continue
		}
		if err := waitPort(p, 20*time.Second); err != nil {
			b.stop()
			return nil, fmt.Errorf("%s did not open port %d (see %s): %w", kind, p, b.log.Name(), err)
		}
	}
	return b, nil
}

// writeTedgeToml configures `tedge run all` to run the broker and the agent
// with every path and port inside dir, so it touches nothing on the host.
func writeTedgeToml(b *broker, dir, store string) error {
	for _, sub := range []string{"data", "logs", "tmp", "run", "agent", "device-certs"} {
		if err := os.MkdirAll(filepath.Join(dir, sub), 0o755); err != nil {
			return err
		}
	}
	toml := fmt.Sprintf(`[broker]
enable = true
nats.bind.port = %d
state.path = %q

[mqtt]
bind.port = %d
client.port = %d
bridge.built_in = true

[http]
bind.port = %d
client.port = %d

[data]
path = %q

[logs]
path = %q

[tmp]
path = %q

[run]
path = %q

[agent]
state.path = %q

[device]
id = "bench-device"
cert_path = %q
key_path = %q

[sudo]
enable = false
`, b.natsPort, store, b.mqttPort, b.mqttPort, freePort(), 0, filepath.Join(dir, "data"),
		filepath.Join(dir, "logs"), filepath.Join(dir, "tmp"), filepath.Join(dir, "run"),
		filepath.Join(dir, "agent"), filepath.Join(dir, "device-certs", "cert.pem"),
		filepath.Join(dir, "device-certs", "key.pem"))
	// http.client.port follows http.bind.port when unset
	toml = strings.Replace(toml, "client.port = 0\n", "", 1)
	return os.WriteFile(filepath.Join(dir, "tedge.toml"), []byte(toml), 0o644)
}

func (b *broker) pid() int { return b.cmd.Process.Pid }

func (b *broker) natsURL() string { return fmt.Sprintf("nats://127.0.0.1:%d", b.natsPort) }
func (b *broker) mqttURL() string { return fmt.Sprintf("tcp://127.0.0.1:%d", b.mqttPort) }

func (b *broker) stop() {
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
	b.log.Close()
	if b.runDir != "" {
		_ = os.RemoveAll(b.runDir)
	}
}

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
