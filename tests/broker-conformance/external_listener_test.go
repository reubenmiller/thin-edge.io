package conformance

// The external MQTT listener for child devices, as thin-edge.io configures it
// from tedge.toml (mqtt.external.*): written into mosquitto.conf by
// `tedge connect` for mosquitto, read directly by tedge-broker.
// nats-server has no equivalent of bind_interface, so the tier runs against
// mosquitto and tedge-broker.

import (
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"
	"time"

	"github.com/eclipse/paho.golang/packets"
	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "external-listener",
		Prefix:      "TestExternalListener_",
		Kinds:       []string{KindMosquitto, KindTedgeBroker},
		UsesMQTT:    true,
		Description: "the mqtt.external.* listener: bind_interface binds to the interface's address",
	})
}

// loopbackInterface returns the name of the interface holding 127.0.0.1
// (lo on Linux, lo0 on macOS).
func loopbackInterface(t *testing.T) string {
	t.Helper()
	ifaces, err := net.Interfaces()
	if err != nil {
		t.Fatal(err)
	}
	for _, iface := range ifaces {
		addrs, _ := iface.Addrs()
		for _, a := range addrs {
			if ipnet, ok := a.(*net.IPNet); ok && ipnet.IP.Equal(net.IPv4(127, 0, 0, 1)) {
				return iface.Name
			}
		}
	}
	t.Skip("no interface with 127.0.0.1")
	return ""
}

// otherIPv4 returns an IPv4 address of this host that is not on the loopback
// interface, or "" if there is none.
func otherIPv4() string {
	_, ip := otherInterface()
	return ip
}

// otherInterface returns an interface that is up and not the loopback one, with its
// IPv4 address, or "" if there is none.
func otherInterface() (string, string) {
	ifaces, err := net.Interfaces()
	if err != nil {
		return "", ""
	}
	for _, iface := range ifaces {
		if iface.Flags&net.FlagUp == 0 || iface.Flags&(net.FlagLoopback|net.FlagPointToPoint) != 0 {
			continue
		}
		addrs, _ := iface.Addrs()
		for _, a := range addrs {
			if ipnet, ok := a.(*net.IPNet); ok && ipnet.IP.To4() != nil && !ipnet.IP.IsLinkLocalUnicast() {
				return iface.Name, ipnet.IP.String()
			}
		}
	}
	return "", ""
}

// onlyIPv6LinkLocal reports whether the IPv6 addresses of the interface are
// all link-local, and there is at least one.
func onlyIPv6LinkLocal(name string) bool {
	iface, err := net.InterfaceByName(name)
	if err != nil {
		return false
	}
	addrs, _ := iface.Addrs()
	linkLocal := false
	for _, a := range addrs {
		ipnet, ok := a.(*net.IPNet)
		if !ok || ipnet.IP.To4() != nil {
			continue
		}
		if !ipnet.IP.IsLinkLocalUnicast() {
			return false
		}
		linkLocal = true
	}
	return linkLocal
}

// startWithExternalListener starts a broker of the kind under test with an
// external listener on port, bound to the given address and interface (each
// optional), the way thin-edge.io configures each broker. It waits until the
// listener accepts connections on host, unless host is empty.
func startWithExternalListener(t *testing.T, port int, address, iface, host string) {
	t.Helper()
	dir := t.TempDir()
	var args []string
	switch broker.Kind {
	case KindMosquitto:
		// As `tedge connect` writes tedge-mosquitto.conf from mqtt.external.*
		conf := fmt.Sprintf("listener %d %s\nallow_anonymous true\n", port, address)
		conf += "log_dest stdout\n"
		if iface != "" {
			conf += fmt.Sprintf("bind_interface %s\n", iface)
			// mosquitto before 2.0.21 binds its IPv6 socket to the interface's
			// link-local address without its scope, which fails with "Invalid
			// argument" and stops the broker (mosquitto #2696). The tests
			// connect over IPv4 only, so open the listener for IPv4 only.
			if onlyIPv6LinkLocal(iface) && knownDeviationBefore(t,
				"bind_interface fails on an interface whose only IPv6 address is link-local (mosquitto #2696): listener opened for IPv4 only",
				KindMosquitto, 2, 0, 21) {
				conf += "socket_domain ipv4\n"
			}
		}
		path := filepath.Join(dir, "mosquitto.conf")
		if err := os.WriteFile(path, []byte(conf), 0o644); err != nil {
			t.Fatal(err)
		}
		args = []string{"-c", path}
	case KindTedgeBroker:
		internal, err1 := freePort()
		nats, err2 := freePort()
		if err1 != nil || err2 != nil {
			t.Fatal(err1, err2)
		}
		ifaceLine := ""
		if address != "" {
			ifaceLine += fmt.Sprintf("address = %q\n", address)
		}
		if iface != "" {
			ifaceLine += fmt.Sprintf("interface = %q\n", iface)
		}
		toml := fmt.Sprintf(`[mqtt.bind]
address = "127.0.0.1"
port = %d

[mqtt.external.bind]
port = %d
%s
[broker.nats.bind]
port = %d

[broker.state]
path = %q

[broker.stream]
enable = false
`, internal, port, ifaceLine, nats, filepath.Join(dir, "state"))
		if err := os.WriteFile(filepath.Join(dir, "tedge.toml"), []byte(toml), 0o644); err != nil {
			t.Fatal(err)
		}
		args = []string{"--config-dir", dir}
	default:
		t.Skipf("no external listener for broker kind %q", broker.Kind)
	}

	logFile, err := os.Create(filepath.Join(dir, "broker.log"))
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(broker.Bin, args...)
	cmd.Stdout, cmd.Stderr = logFile, logFile
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = cmd.Process.Signal(os.Interrupt)
		done := make(chan struct{})
		go func() { _ = cmd.Wait(); close(done) }()
		select {
		case <-done:
		case <-time.After(10 * time.Second):
			_ = cmd.Process.Kill()
			<-done
		}
		logFile.Close()
		if t.Failed() {
			if log, err := os.ReadFile(logFile.Name()); err == nil {
				t.Logf("broker log:\n%s", log)
			}
		}
	})
	if host == "" {
		return
	}
	addr := net.JoinHostPort(host, fmt.Sprint(port))
	deadline := time.Now().Add(15 * time.Second)
	for {
		conn, err := net.DialTimeout("tcp", addr, 200*time.Millisecond)
		if err == nil {
			conn.Close()
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("the external listener is not accepting connections on %s: %v", addr, err)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

func mqttRoundTrip(t *testing.T, url string) {
	t.Helper()
	o := mqtt.NewClientOptions().
		AddBroker(url).
		SetClientID(uniq("ext-")).
		SetProtocolVersion(4).
		SetAutoReconnect(false).
		SetConnectTimeout(5 * time.Second)
	c := mqtt.NewClient(o)
	if tok := c.Connect(); !tok.WaitTimeout(10*time.Second) || tok.Error() != nil {
		t.Fatalf("mqtt connect to %s: %v", url, tok.Error())
	}
	defer c.Disconnect(100)

	topic := uniq("te/device/child/m/ext")
	got := make(chan mqtt.Message, 1)
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { got <- m }))
	wait(t, c.Publish(topic, 1, false, "hello"))
	if m := recv(t, got); string(m.Payload()) != "hello" {
		t.Fatalf("got %q", m.Payload())
	}
}

// The listener is bound to the address of the interface: clients reach it
// through that address only.
func TestExternalListener_BindInterface(t *testing.T) {
	requireTier(t, "external-listener")
	iface := loopbackInterface(t)
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}

	startWithExternalListener(t, port, "", iface, "127.0.0.1")

	mqttRoundTrip(t, fmt.Sprintf("tcp://127.0.0.1:%d", port))
	if other := otherIPv4(); other != "" {
		refused(t, other, port)
	} else {
		t.Log("no non-loopback IPv4 address on this host: not checking that it is refused")
	}
}

// Child devices can not delete streams or read what is stored through the API
// of JetStream, which MQTT clients of the main listener can use.
func TestExternalListener_NoJetStreamAPI(t *testing.T) {
	requireTier(t, "external-listener")
	if broker.Kind == KindMosquitto {
		t.Skip("mosquitto has no JetStream")
	}
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	startWithExternalListener(t, port, "127.0.0.1", "", "127.0.0.1")
	c, _ := connectV5(t, &Broker{MQTTPort: port}, uniq("child"), true, nil)
	for i, tc := range []struct {
		topic   string
		refused bool
	}{
		{"$JS/API/STREAM/DELETE/TEDGE", true},
		{"$JS/hub/API/STREAM/DELETE/TEDGE", true},
		{"$SYS/REQ/SERVER/PING", true},
		{"te/device/child/x/m/temperature", false},
	} {
		code := c.pub(&packets.Publish{Topic: tc.topic, QoS: 1, PacketID: uint16(i + 1)})
		if (code == packets.PubackNotAuthorized) != tc.refused {
			t.Errorf("publish to %s: reason code %#x", tc.topic, code)
		}
	}
}

// On an interface other than loopback (such as eth0, which child devices reach), the
// listener is bound to that interface's address, and not to loopback.
func TestExternalListener_BindNonLoopbackInterface(t *testing.T) {
	requireTier(t, "external-listener")
	if runtime.GOOS != "linux" {
		// The macOS application firewall asks the user before a new binary may listen
		// on an address other than loopback
		t.Skip("only on Linux")
	}
	iface, ip := otherInterface()
	if iface == "" {
		t.Skip("no interface other than loopback with an IPv4 address")
	}
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}

	startWithExternalListener(t, port, "", iface, ip)

	mqttRoundTrip(t, fmt.Sprintf("tcp://%s:%d", ip, port))
	refused(t, "127.0.0.1", port)
}

// With both an address and an interface, the address is used when it is one
// of the interface's.
func TestExternalListener_BindInterfaceAndItsAddress(t *testing.T) {
	requireTier(t, "external-listener")
	iface := loopbackInterface(t)
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}

	startWithExternalListener(t, port, "127.0.0.1", iface, "127.0.0.1")

	mqttRoundTrip(t, fmt.Sprintf("tcp://127.0.0.1:%d", port))
}

// An address that is not one of the interface's is an error: the listener is
// not opened, rather than opened on more addresses than the interface's.
func TestExternalListener_BindInterfaceRejectsAnotherAddress(t *testing.T) {
	requireTier(t, "external-listener")
	iface := loopbackInterface(t)
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}

	startWithExternalListener(t, port, "0.0.0.0", iface, "")

	// Give the broker the time to open its listeners
	time.Sleep(2 * time.Second)
	refused(t, "127.0.0.1", port)
	if other := otherIPv4(); other != "" {
		refused(t, other, port)
	}
}

func refused(t *testing.T, host string, port int) {
	t.Helper()
	conn, err := net.DialTimeout("tcp", net.JoinHostPort(host, fmt.Sprint(port)), 2*time.Second)
	if err == nil {
		conn.Close()
		t.Fatalf("the external listener accepted a connection on %s:%d", host, port)
	}
}
