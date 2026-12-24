package conformance

// mqtt-passwd: MQTT users from a mosquitto password file with hashed
// passwords, as mosquitto_passwd writes them. nats-server has no password
// files, so this runs against mosquitto and tedge-broker.

import (
	"crypto/sha512"
	"encoding/base64"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "mqtt-passwd",
		Prefix:      "TestMQTTPasswd_",
		Kinds:       []string{KindMosquitto, KindTedgeBroker},
		UsesMQTT:    true,
		Description: "MQTT users from a mosquitto password file ($7$ PBKDF2-SHA512 and $6$ SHA-512 hashes)",
	})
}

// From mosquitto_passwd 2.1 -H sha512-pbkdf2: alice/s3cret, with the 64 byte
// salt of mosquitto 2.1. mosquitto 2.0 only reads 12 byte salts.
const alicePBKDF2 = "alice:$7$1000$GdU8u3V78y393U9iH9s06pn3qIHTdu1AZ2c1J9qFCJCvBkXNp55YwK6BY/BRoCiTGpEexPUWBUdu64nmgxOyNg==$QNgBD9YfFVZue6KQfLBxx1rLsIa/toxPEdgjQH4oVykxaJAcXbzwWjHQ0HcVkz6ERGR2x0sqQxBlG4wchzTgug=="

// From mosquitto_passwd 2.0.18 (Ubuntu 24.04): dave/d4ve, with a 12 byte salt
// and 101 iterations
const davePBKDF2 = "dave:$7$101$tkIbr2SR4vNGke+O$jE58abS4crqzaG1+EWReoxlV6g3OAB7k3bD4j0v8cS7iPcWEwWPfqQ5TyFXGuFQfChmS8zKNRwsepRxToUaH1w=="

// sha512Line is a mosquitto 1.x style entry: SHA-512 of the password and the salt.
func sha512Line(user, password string) string {
	salt := []byte("salt12bytes!") // mosquitto uses 12 bytes
	sum := sha512.Sum512(append([]byte(password), salt...))
	return fmt.Sprintf("%s:$6$%s$%s", user, base64.StdEncoding.EncodeToString(salt), base64.StdEncoding.EncodeToString(sum[:]))
}

// startWithPasswordFile starts the broker under test with MQTT users from a
// password file and no anonymous access; it returns the MQTT URL.
func startWithPasswordFile(t *testing.T, lines string) string {
	t.Helper()
	dir := t.TempDir()
	passwd := filepath.Join(dir, "passwd")
	if err := os.WriteFile(passwd, []byte(lines), 0o600); err != nil {
		t.Fatal(err)
	}
	if broker.Kind != KindMosquitto {
		b := startBroker(t, "", "  authorization {\n    password_file: \""+passwd+"\"\n  }\n")
		return b.MQTTURL()
	}
	port, err := freePort()
	if err != nil {
		t.Fatal(err)
	}
	conf := filepath.Join(dir, "mosquitto.conf")
	os.WriteFile(conf, []byte(fmt.Sprintf("listener %d 127.0.0.1\nallow_anonymous false\npassword_file %s\n", port, passwd)), 0o644)
	log, _ := os.Create(filepath.Join(dir, "broker.log"))
	cmd := exec.Command(broker.Bin, "-c", conf)
	cmd.Stdout, cmd.Stderr = log, log
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		cmd.Process.Kill()
		cmd.Wait()
		log.Close()
		if t.Failed() {
			out, _ := os.ReadFile(log.Name())
			t.Logf("broker log:\n%s", out)
		}
	})
	if err := waitPort(port, 10*time.Second); err != nil {
		t.Fatal(err)
	}
	return fmt.Sprintf("tcp://127.0.0.1:%d", port)
}

func mqttLogin(url, user, pass string) (mqtt.Client, error) {
	o := mqtt.NewClientOptions().AddBroker(url).SetClientID(uniq("pw")).
		SetProtocolVersion(4).SetAutoReconnect(false).SetConnectTimeout(5 * time.Second)
	if user != "" {
		o.SetUsername(user).SetPassword(pass)
	}
	c := mqtt.NewClient(o)
	tok := c.Connect()
	if !tok.WaitTimeout(5 * time.Second) {
		return nil, fmt.Errorf("connect timed out")
	}
	return c, tok.Error()
}

// A password file without users lets nobody in, rather than everybody.
func TestMQTTPasswd_EmptyFileLetsNobodyIn(t *testing.T) {
	requireTier(t, "mqtt-passwd")
	url := startWithPasswordFile(t, "# no users yet\n")
	for _, user := range []string{"", "alice"} {
		c, err := mqttLogin(url, user, "s3cret")
		if err == nil {
			c.Disconnect(0)
			t.Errorf("user %q was let in", user)
		}
	}
}

func TestMQTTPasswd_HashedPasswords(t *testing.T) {
	requireTier(t, "mqtt-passwd")
	url := startWithPasswordFile(t, "# test users\n"+alicePBKDF2+"\n\n"+sha512Line("bob", "b0b")+"\n"+davePBKDF2+"\n")
	// mosquitto 2.0 drops alice's entry ("Unable to decode password salt")
	salt64 := !knownDeviationBefore(t, "it reads only the 12 byte salts of mosquitto 2.0, not the 64 byte ones of mosquitto_passwd 2.1, so alice can not log in", KindMosquitto, 2, 1, 0)
	for _, tc := range []struct {
		user, pass string
		ok         bool
	}{
		{"alice", "s3cret", salt64},
		{"bob", "b0b", true},
		{"dave", "d4ve", true},
		{"alice", "wrong", false},
		{"bob", "s3cret", false},
		{"dave", "s3cret", false},
		{"carol", "s3cret", false},
		{"", "", false},
	} {
		c, err := mqttLogin(url, tc.user, tc.pass)
		if (err == nil) != tc.ok {
			t.Errorf("login %q/%q: got error %v, want success %v", tc.user, tc.pass, err, tc.ok)
		}
		if err == nil {
			c.Disconnect(0)
		}
	}

	user, pass := "alice", "s3cret"
	if !salt64 {
		user, pass = "dave", "d4ve"
	}
	c, err := mqttLogin(url, user, pass)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Disconnect(0)
	ch := make(chan mqtt.Message, 1)
	topic := uniq("passwd") + "/t"
	wait(t, c.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, c.Publish(topic, 1, false, "hashed"))
	if m := recv(t, ch); string(m.Payload()) != "hashed" {
		t.Fatalf("got %q", m.Payload())
	}
}
