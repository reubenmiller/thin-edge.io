package conformance

// mqtt-restart: once the broker has acknowledged a QoS 1 publish (PUBACK),
// the message must survive a broker crash (SIGKILL, no sync wait):
//   - in the queue of a persistent session whose client is offline
//   - in a JetStream stream that captures the topic
// A process crash keeps what the broker has written to the OS; surviving a
// power loss as well needs the broker's fsync-before-ack setting.

import (
	"fmt"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "mqtt-restart",
		Prefix:      "TestMQTTRestart_",
		Kinds:       MQTTKinds,
		UsesMQTT:    true,
		Description: "Acknowledged MQTT QoS 1 messages, retained messages and stream captures survive a crash",
	})
}

const crashMsgs = 50

func publishQoS1(t *testing.T, topic string) {
	t.Helper()
	pub := connectMQTT(t, uniq("pub"))
	for i := 0; i < crashMsgs; i++ {
		wait(t, pub.Publish(topic, 1, false, fmt.Sprint(i)))
	}
}

func restartAfterCrash(t *testing.T) {
	t.Helper()
	broker.Kill()
	if err := broker.Start(); err != nil {
		t.Fatal(err)
	}
}

func TestMQTTRestart_OfflineQueueSurvivesCrash(t *testing.T) {
	requireTier(t, "mqtt-restart")
	skipKnownDeviation(t, "mosquitto writes its persistence file only on autosave or shutdown, so a crash loses queued messages", KindMosquitto)
	id := uniq("dev")
	topic := uniq("crash") + "/" + id
	got := make(chan string, crashMsgs*2)
	handler := func(o *mqtt.ClientOptions) {
		o.SetCleanSession(false).SetDefaultPublishHandler(func(_ mqtt.Client, m mqtt.Message) {
			got <- string(m.Payload())
		})
	}
	dev := connectMQTT(t, id, handler)
	wait(t, dev.Subscribe(topic, 1, nil))
	dev.Disconnect(100)

	publishQoS1(t, topic)
	restartAfterCrash(t)

	connectMQTT(t, id, handler)
	seen := map[string]bool{}
	deadline := time.After(10 * time.Second)
	for len(seen) < crashMsgs {
		select {
		case p := <-got:
			seen[p] = true
		case <-deadline:
			t.Fatalf("received %d of %d acknowledged messages after the crash", len(seen), crashMsgs)
		}
	}
}

func TestMQTTRestart_StreamCaptureSurvivesCrash(t *testing.T) {
	requireTier(t, "mqtt-restart")
	if !tierEnabled("js") {
		t.Skip("needs JetStream")
	}
	js, ctx := newJS(t, connectNATS(t))
	root := uniq("crashstream")
	createStream(t, js, ctx, streamCfg(root))
	publishQoS1(t, root+"/dev1/temp")
	restartAfterCrash(t)

	js, ctx = newJS(t, connectNATS(t))
	s, err := js.Stream(ctx, root)
	if err != nil {
		t.Fatalf("stream lost: %v", err)
	}
	info, _ := s.Info(ctx)
	if info.State.Msgs != crashMsgs {
		t.Fatalf("stream has %d of %d acknowledged messages after the crash", info.State.Msgs, crashMsgs)
	}
}

func TestMQTTRestart_RetainedSurvivesCrash(t *testing.T) {
	requireTier(t, "mqtt-restart")
	skipKnownDeviation(t, "mosquitto writes its persistence file only on autosave or shutdown, so a crash loses retained messages", KindMosquitto)
	root := uniq("crashretain")
	pub := connectMQTT(t, uniq("pub"))
	for i := 0; i < crashMsgs; i++ {
		wait(t, pub.Publish(fmt.Sprintf("%s/%d", root, i), 1, true, fmt.Sprint("v0-", i)))
	}
	// The last acknowledged state: topic 0 updated, topic 1 cleared
	wait(t, pub.Publish(root+"/0", 1, true, "v1"))
	wait(t, pub.Publish(root+"/1", 1, true, ""))
	restartAfterCrash(t)

	want := map[string]string{root + "/0": "v1"}
	for i := 2; i < crashMsgs; i++ {
		want[fmt.Sprintf("%s/%d", root, i)] = fmt.Sprint("v0-", i)
	}
	got := map[string]string{}
	ch := make(chan mqtt.Message, crashMsgs*2)
	sub := connectMQTT(t, uniq("sub"))
	wait(t, sub.Subscribe(root+"/#", 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	deadline := time.After(3 * time.Second)
collect:
	for {
		select {
		case m := <-ch:
			if !m.Retained() {
				t.Fatalf("%s: not flagged as retained", m.Topic())
			}
			got[m.Topic()] = string(m.Payload())
		case <-deadline:
			break collect
		}
	}
	for topic, v := range want {
		if got[topic] != v {
			t.Errorf("%s: got %q, want %q", topic, got[topic], v)
		}
	}
	if v, ok := got[root+"/1"]; ok {
		if knownDeviation(t, "nats-server can bring back a retained message cleared just before a crash", KindNATS) {
			delete(got, root+"/1")
		} else {
			t.Errorf("cleared %s came back as %q", root+"/1", v)
		}
	}
	if len(got) != len(want) {
		t.Errorf("got %d retained messages, want %d", len(got), len(want))
	}
}
