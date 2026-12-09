package conformance

import (
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "interop",
		Prefix:      "TestInterop_",
		Kinds:       NATSKinds,
		UsesMQTT:    true,
		Description: "MQTT topics and NATS subjects are one namespace; MQTT publishes are stored by streams",
	})
}

// interop: MQTT topic a/b/c is NATS subject a.b.c, in both directions. This is
// what lets an installation move device by device from MQTT to NATS.
func TestInterop_MQTTToNATS(t *testing.T) {
	requireTier(t, "interop")
	nc := connectNATS(t)
	root := uniq("iot")
	sub, _ := nc.SubscribeSync(root + ".dev1.temp")
	nc.Flush()
	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(root+"/dev1/temp", 1, false, "21.5"))
	m, err := sub.NextMsg(3 * time.Second)
	if err != nil || string(m.Data) != "21.5" {
		t.Fatalf("got %v %v", m, err)
	}
}

func TestInterop_NATSToMQTT(t *testing.T) {
	requireTier(t, "interop")
	root := uniq("iot")
	ch := make(chan mqtt.Message, 2)
	sub := connectMQTT(t, uniq("sub"))
	wait(t, sub.Subscribe(root+"/+/cmd", 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	nc := connectNATS(t)
	nc.Publish(root+".dev7.cmd", []byte("restart"))
	nc.Flush()
	if m := recv(t, ch); m.Topic() != root+"/dev7/cmd" || string(m.Payload()) != "restart" {
		t.Fatalf("got %s %q", m.Topic(), m.Payload())
	}
}

// MQTT publishes must be capturable by a stream, so MQTT telemetry gains
// persistence and replay without changing the device.
func TestInterop_MQTTIntoStream(t *testing.T) {
	requireTier(t, "interop")
	js, ctx := newJS(t, connectNATS(t))
	root := uniq("tele")
	s := createStream(t, js, ctx, streamCfg(root))
	pub := connectMQTT(t, uniq("pub"))
	for i := 0; i < 3; i++ {
		wait(t, pub.Publish(root+"/dev1/temp", 1, false, "x"))
	}
	time.Sleep(300 * time.Millisecond)
	info, err := s.Info(ctx)
	if err != nil || info.State.Msgs != 3 {
		t.Fatalf("stream captured %v msgs (%v), want 3", info.State.Msgs, err)
	}
}

func streamCfg(root string) jetstream.StreamConfig {
	return jetstream.StreamConfig{Name: root, Subjects: []string{root + ".>"}}
}
