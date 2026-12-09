package conformance

// mqtt-flow: a subscriber that stops reading for a while must not lose QoS 1
// messages whose publisher was acknowledged. The broker should slow the
// publisher down (stop reading from it) rather than drop messages.

import (
	"sync"
	"sync/atomic"
	"testing"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"
)

func init() {
	RegisterTier(Tier{
		Name:        "mqtt-flow",
		Prefix:      "TestMQTTFlow_",
		Kinds:       MQTTKinds,
		UsesMQTT:    true,
		Description: "A slow MQTT subscriber slows the publisher down instead of losing messages",
	})
}

func TestMQTTFlow_SlowSubscriberLosesNothing(t *testing.T) {
	requireTier(t, "mqtt-flow")
	skipKnownDeviation(t, "mosquitto drops QoS 1 messages beyond max_queued_messages (1000) for a slow subscriber", KindMosquitto)
	const n = 20000
	topic := uniq("flow") + "/t"

	var got atomic.Int64
	stall := make(chan struct{})
	done := make(chan struct{})
	var once sync.Once
	sub := connectMQTT(t, uniq("sub"))
	wait(t, sub.Subscribe(topic, 1, func(_ mqtt.Client, _ mqtt.Message) {
		// paho calls handlers in order on one goroutine, so this stops the
		// subscriber reading from its socket until stall is closed.
		once.Do(func() { <-stall })
		if got.Add(1) == n {
			close(done)
		}
	}))
	time.AfterFunc(2*time.Second, func() { close(stall) })

	pub := connectMQTT(t, uniq("pub"))
	payload := make([]byte, 100)
	var last mqtt.Token
	for i := 0; i < n; i++ {
		last = pub.Publish(topic, 1, false, payload)
	}
	if !last.WaitTimeout(60*time.Second) || last.Error() != nil {
		t.Fatalf("publisher not acknowledged: %v", last.Error())
	}
	select {
	case <-done:
	case <-time.After(30 * time.Second):
		t.Fatalf("subscriber received %d of %d acknowledged messages", got.Load(), n)
	}
}
