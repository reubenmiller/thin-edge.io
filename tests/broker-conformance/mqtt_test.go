package conformance

import (
	"net"
	"net/url"
	"sync/atomic"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "mqtt",
		Prefix:      "TestMQTT_",
		Kinds:       MQTTKinds,
		UsesMQTT:    true,
		Description: "MQTT 3.1.1: QoS 0, 1 and 2, wildcards, retained messages, persistent sessions, wills",
	})
}

type mqttOpt func(*mqtt.ClientOptions)

func connectMQTT(t *testing.T, id string, opts ...mqttOpt) mqtt.Client {
	t.Helper()
	o := mqtt.NewClientOptions().
		AddBroker(broker.MQTTURL()).
		SetClientID(id).
		SetProtocolVersion(4). // MQTT 3.1.1, the version nats-server implements
		SetAutoReconnect(false).
		SetConnectTimeout(5 * time.Second)
	for _, f := range opts {
		f(o)
	}
	c := mqtt.NewClient(o)
	tok := c.Connect()
	if !tok.WaitTimeout(10*time.Second) || tok.Error() != nil {
		t.Fatalf("mqtt connect %s: %v", id, tok.Error())
	}
	t.Cleanup(func() {
		if c.IsConnected() {
			c.Disconnect(100)
		}
	})
	return c
}

func wait(t *testing.T, tok mqtt.Token) {
	t.Helper()
	if !tok.WaitTimeout(10*time.Second) || tok.Error() != nil {
		t.Fatalf("mqtt op: %v", tok.Error())
	}
}

func recv(t *testing.T, ch <-chan mqtt.Message) mqtt.Message {
	t.Helper()
	select {
	case m := <-ch:
		return m
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for MQTT message")
		return nil
	}
}

func TestMQTT_QoS0and1(t *testing.T) {
	requireTier(t, "mqtt")
	for _, qos := range []byte{0, 1} {
		ch := make(chan mqtt.Message, 4)
		sub := connectMQTT(t, uniq("sub"))
		topic := uniq("q") + "/t"
		wait(t, sub.Subscribe(topic, qos, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
		pub := connectMQTT(t, uniq("pub"))
		wait(t, pub.Publish(topic, qos, false, "v"))
		if m := recv(t, ch); string(m.Payload()) != "v" || m.Qos() != qos {
			t.Fatalf("qos %d: got %q qos %d", qos, m.Payload(), m.Qos())
		}
	}
}

func TestMQTT_QoS2ExactlyOnce(t *testing.T) {
	requireTier(t, "mqtt")
	var n atomic.Int32
	sub := connectMQTT(t, uniq("sub"))
	topic := uniq("q2") + "/t"
	wait(t, sub.Subscribe(topic, 2, func(mqtt.Client, mqtt.Message) { n.Add(1) }))
	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(topic, 2, false, "once"))
	time.Sleep(time.Second)
	if n.Load() != 1 {
		t.Fatalf("QoS 2 delivered %d times", n.Load())
	}
}

func TestMQTT_Wildcards(t *testing.T) {
	requireTier(t, "mqtt")
	ch := make(chan mqtt.Message, 8)
	root := uniq("wc")
	sub := connectMQTT(t, uniq("sub"))
	wait(t, sub.Subscribe(root+"/+/temp", 0, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(root+"/d1/temp", 0, false, "1"))
	wait(t, pub.Publish(root+"/d1/hum", 0, false, "x"))
	wait(t, pub.Publish(root+"/d2/temp", 0, false, "2"))
	recv(t, ch)
	recv(t, ch)
	select {
	case m := <-ch:
		t.Fatalf("unexpected message on %s", m.Topic())
	case <-time.After(300 * time.Millisecond):
	}
}

func TestMQTT_Retained(t *testing.T) {
	requireTier(t, "mqtt")
	topic := uniq("ret") + "/status"
	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(topic, 1, true, "online"))
	time.Sleep(200 * time.Millisecond)
	ch := make(chan mqtt.Message, 2)
	sub := connectMQTT(t, uniq("sub"))
	wait(t, sub.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	if m := recv(t, ch); !m.Retained() || string(m.Payload()) != "online" {
		t.Fatalf("retained: %q retained=%v", m.Payload(), m.Retained())
	}
}

// A device that is offline must receive QoS 1 messages queued while it was
// away when it reconnects with clean session = false.
func TestMQTT_PersistentSession(t *testing.T) {
	requireTier(t, "mqtt")
	id := uniq("dev")
	topic := uniq("cmd") + "/" + id
	ch := make(chan mqtt.Message, 2)
	handler := func(o *mqtt.ClientOptions) {
		o.SetCleanSession(false).SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) { ch <- m })
	}
	dev := connectMQTT(t, id, handler)
	wait(t, dev.Subscribe(topic, 1, nil))
	dev.Disconnect(100)

	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(topic, 1, false, "reboot"))
	time.Sleep(200 * time.Millisecond)

	connectMQTT(t, id, handler)
	if m := recv(t, ch); string(m.Payload()) != "reboot" {
		t.Fatalf("got %q", m.Payload())
	}
}

// receive subscribes to a filter and returns the messages that arrive.
func receive(t *testing.T, c mqtt.Client, filter string, qos byte) <-chan mqtt.Message {
	t.Helper()
	ch := make(chan mqtt.Message, 100)
	wait(t, c.Subscribe(filter, qos, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	return ch
}

func TestMQTT_TopicsWithSpaces(t *testing.T) {
	requireTier(t, "mqtt")
	skipKnownDeviation(t, "nats-server refuses topics with spaces", KindNATS)
	root := uniq("spaces")
	topic := root + "/my child/a.b c "
	pub := connectMQTT(t, uniq("pub"))
	wait(t, pub.Publish(topic, 1, true, "retained"))
	sub := connectMQTT(t, uniq("sub"))
	for _, filter := range []string{topic, root + "/my child/+", root + "/#"} {
		ch := receive(t, sub, filter, 1)
		if m := recv(t, ch); m.Topic() != topic || string(m.Payload()) != "retained" {
			t.Fatalf("%q: got %q on %q", filter, m.Payload(), m.Topic())
		}
		wait(t, pub.Publish(topic, 1, false, "live"))
		if m := recv(t, ch); m.Topic() != topic || string(m.Payload()) != "live" {
			t.Fatalf("%q: got %q on %q", filter, m.Payload(), m.Topic())
		}
		wait(t, sub.Unsubscribe(filter))
	}
}

func TestMQTT_WildcardsDoNotMatchDollarTopics(t *testing.T) {
	requireTier(t, "mqtt")
	name := uniq("dollar")
	hidden, shown := "$"+name+"/x", name+"/x"
	pub := connectMQTT(t, uniq("pub"))
	for _, topic := range []string{hidden, shown} {
		wait(t, pub.Publish(topic, 1, true, "retained"))
	}
	sub := connectMQTT(t, uniq("sub"))
	// A filter for some `$` topics does not make the others match `+/x`.
	receive(t, sub, "$"+name+"/other", 1)
	ch := receive(t, sub, "+/x", 1)
	for _, topic := range []string{hidden, shown} {
		wait(t, pub.Publish(topic, 1, false, "live"))
	}
	for live := false; !live; {
		m := recv(t, ch)
		if m.Topic() == hidden {
			t.Fatalf("+/x got a message (retained: %v) on %s", m.Retained(), hidden)
		}
		live = m.Topic() == shown && !m.Retained()
	}
	if m := recv(t, receive(t, sub, "$"+name+"/#", 1)); m.Topic() != hidden {
		t.Fatalf("got %q", m.Topic())
	}
	for _, topic := range []string{hidden, shown} {
		wait(t, pub.Publish(topic, 1, true, ""))
	}
}

func TestMQTT_QoS0IsNotKeptForOfflineClients(t *testing.T) {
	requireTier(t, "mqtt")
	id, topic := uniq("dev"), uniq("offline")+"/t"
	ch := make(chan mqtt.Message, 100)
	persistent := func(o *mqtt.ClientOptions) {
		o.SetCleanSession(false).SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) { ch <- m })
	}
	dev := connectMQTT(t, id, persistent)
	wait(t, dev.Subscribe(topic, 1, nil))
	dev.Disconnect(100)
	pub := connectMQTT(t, uniq("pub"))
	for i := 0; i < 10; i++ {
		wait(t, pub.Publish(topic, 0, false, "qos 0"))
	}
	wait(t, pub.Publish(topic, 1, false, "qos 1"))
	connectMQTT(t, id, persistent)
	if m := recv(t, ch); string(m.Payload()) != "qos 1" {
		t.Fatalf("got %q", m.Payload())
	}
}

func TestMQTT_LastWill(t *testing.T) {
	requireTier(t, "mqtt")
	topic := uniq("will") + "/dev"
	ch := make(chan mqtt.Message, 2)
	obs := connectMQTT(t, uniq("obs"))
	wait(t, obs.Subscribe(topic, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))

	var raw net.Conn
	connectMQTT(t, uniq("dev"), func(o *mqtt.ClientOptions) {
		o.SetWill(topic, "offline", 1, false)
		o.SetCustomOpenConnectionFn(func(u *url.URL, _ mqtt.ClientOptions) (net.Conn, error) {
			c, err := net.Dial("tcp", u.Host)
			raw = c
			return c, err
		})
	})
	raw.Close() // abnormal disconnect: no DISCONNECT packet
	if m := recv(t, ch); string(m.Payload()) != "offline" {
		t.Fatalf("got %q", m.Payload())
	}
}
