package conformance

// MQTT 5.0. nats-server does not implement it, so mosquitto is the reference.
// Most tests drive the protocol packet by packet with paho.golang's packets
// package, to see the reason codes and properties exactly as sent; the
// request/response test uses its client.

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/eclipse/paho.golang/packets"
	"github.com/eclipse/paho.golang/paho"
	mqtt "github.com/eclipse/paho.mqtt.golang"
	"github.com/nats-io/nats.go"
)

func init() {
	RegisterTier(Tier{
		Name:     "mqtt5",
		Prefix:   "TestMQTT5_",
		Kinds:    []string{KindMosquitto, KindTedgeBroker},
		UsesMQTT: true,
		Description: "MQTT 5.0: properties, reason codes, session and message expiry, topic aliases, " +
			"flow control, subscription options and identifiers, shared subscriptions, will delay",
	})
}

// v5 is a raw MQTT 5 connection: packets go out as given and come back as read.
type v5 struct {
	t    *testing.T
	conn net.Conn
	in   chan *packets.ControlPacket
	// held are PUBLISH packets that arrived while waiting for an ack
	held []*packets.ControlPacket
	// closed is closed when the broker closes the connection
	closed chan struct{}
}

func dialV5(t *testing.T, b *Broker) *v5 {
	t.Helper()
	conn, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", b.MQTTPort), 5*time.Second)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	c := &v5{t: t, conn: conn, in: make(chan *packets.ControlPacket, 1024), closed: make(chan struct{})}
	go func() {
		defer close(c.closed)
		for {
			p, err := packets.ReadPacket(conn)
			if err != nil {
				return
			}
			c.in <- p
		}
	}()
	t.Cleanup(func() { conn.Close() })
	return c
}

// connectV5 opens a connection and sends CONNECT; props may be nil.
func connectV5(t *testing.T, b *Broker, id string, clean bool, props *packets.Properties) (*v5, *packets.Connack) {
	t.Helper()
	c := dialV5(t, b)
	return c, c.connect(&packets.Connect{ClientID: id, CleanStart: clean, KeepAlive: 30, Properties: props})
}

func (c *v5) connect(p *packets.Connect) *packets.Connack {
	c.t.Helper()
	p.ProtocolName, p.ProtocolVersion = "MQTT", 5
	if p.Properties == nil {
		p.Properties = &packets.Properties{}
	}
	if p.WillFlag && p.WillProperties == nil {
		p.WillProperties = &packets.Properties{}
	}
	c.send(p)
	ack, ok := c.next().Content.(*packets.Connack)
	if !ok {
		c.t.Fatal("expected CONNACK")
	}
	return ack
}

func (c *v5) send(p io.WriterTo) {
	c.t.Helper()
	if _, err := p.WriteTo(c.conn); err != nil {
		c.t.Fatalf("send: %v", err)
	}
}

// next returns the next packet from the broker, failing after 5 seconds.
func (c *v5) next() *packets.ControlPacket {
	c.t.Helper()
	if len(c.held) > 0 {
		p := c.held[0]
		c.held = c.held[1:]
		return p
	}
	return c.read()
}

// ack returns the next packet that is not a PUBLISH, holding back those
// for next.
func (c *v5) nextAck() *packets.ControlPacket {
	c.t.Helper()
	for {
		p := c.read()
		if p.Type != packets.PUBLISH {
			return p
		}
		c.held = append(c.held, p)
	}
}

func (c *v5) read() *packets.ControlPacket {
	c.t.Helper()
	select {
	case p := <-c.in:
		return p
	case <-c.closed:
		select {
		case p := <-c.in:
			return p
		default:
		}
		c.t.Fatal("connection closed while waiting for a packet")
	case <-time.After(5 * time.Second):
		c.t.Fatal("timed out waiting for a packet")
	}
	return nil
}

func (c *v5) publish() *packets.Publish {
	c.t.Helper()
	p := c.next()
	pub, ok := p.Content.(*packets.Publish)
	if !ok {
		c.t.Fatalf("expected PUBLISH, got %s", p.PacketType())
	}
	return pub
}

// none checks that no packet arrives for d.
func (c *v5) none(d time.Duration) {
	c.t.Helper()
	if len(c.held) > 0 {
		c.t.Fatalf("unexpected %s", c.held[0])
	}
	select {
	case p := <-c.in:
		c.t.Fatalf("unexpected %s", p)
	case <-time.After(d):
	}
}

// disconnected waits for the broker to close the connection and returns the
// reason code of its DISCONNECT, or -1 if it sent none.
func (c *v5) disconnected() int {
	c.t.Helper()
	reason := -1
	deadline := time.After(5 * time.Second)
	for {
		select {
		case p := <-c.in:
			if d, ok := p.Content.(*packets.Disconnect); ok {
				reason = int(d.ReasonCode)
			}
		case <-c.closed:
			for {
				select {
				case p := <-c.in:
					if d, ok := p.Content.(*packets.Disconnect); ok {
						reason = int(d.ReasonCode)
					}
				default:
					return reason
				}
			}
		case <-deadline:
			c.t.Fatal("the broker did not close the connection")
		}
	}
}

func (c *v5) subscribe(id uint16, props *packets.Properties, subs ...packets.SubOptions) []byte {
	c.t.Helper()
	if props == nil {
		props = &packets.Properties{}
	}
	c.send(&packets.Subscribe{PacketID: id, Properties: props, Subscriptions: subs})
	p := c.nextAck()
	ack, ok := p.Content.(*packets.Suback)
	if !ok || ack.PacketID != id {
		c.t.Fatalf("expected SUBACK %d, got %s", id, p)
	}
	return ack.Reasons
}

// pub sends a PUBLISH and, for QoS 1, returns the PUBACK reason code.
func (c *v5) pub(p *packets.Publish) byte {
	c.t.Helper()
	if p.Properties == nil {
		p.Properties = &packets.Properties{}
	}
	c.send(p)
	switch p.QoS {
	case 1:
		ack, ok := c.nextAck().Content.(*packets.Puback)
		if !ok || ack.PacketID != p.PacketID {
			c.t.Fatalf("expected PUBACK %d", p.PacketID)
		}
		return ack.ReasonCode
	case 2:
		rec, ok := c.nextAck().Content.(*packets.Pubrec)
		if !ok || rec.PacketID != p.PacketID {
			c.t.Fatalf("expected PUBREC %d", p.PacketID)
		}
		c.send(&packets.Pubrel{PacketID: p.PacketID, Properties: &packets.Properties{}})
		if comp, ok := c.nextAck().Content.(*packets.Pubcomp); !ok || comp.PacketID != p.PacketID {
			c.t.Fatalf("expected PUBCOMP %d", p.PacketID)
		}
		return rec.ReasonCode
	}
	return 0
}

func (c *v5) ack(p *packets.Publish) {
	c.t.Helper()
	if p.QoS == 1 {
		c.send(&packets.Puback{PacketID: p.PacketID, Properties: &packets.Properties{}})
	}
}

func (c *v5) disconnect(reason byte, props *packets.Properties) {
	c.t.Helper()
	if props == nil {
		props = &packets.Properties{}
	}
	c.send(&packets.Disconnect{ReasonCode: reason, Properties: props})
	c.conn.Close()
}

func u32(v uint32) *uint32 { return &v }
func u16(v uint16) *uint16 { return &v }
func u8(v byte) *byte      { return &v }

// sync makes sure the broker has handled everything sent before, with a
// QoS 1 publish to a topic nobody subscribes to.
func (c *v5) sync() {
	c.t.Helper()
	c.pub(&packets.Publish{Topic: uniq("sync/"), QoS: 1, PacketID: 65000, Payload: []byte("s")})
}

// startMQTT5Broker starts a broker of the kind under test with extra
// settings: mosquitto configuration lines, or entries for the mqtt block of
// tedge-broker. An empty string for the broker's kind starts it as is.
func startMQTT5Broker(t *testing.T, mosquittoExtra, natsExtra, mqttExtra string) *Broker {
	t.Helper()
	if broker.Kind != KindMosquitto {
		return startBroker(t, natsExtra, mqttExtra)
	}
	b, err := NewBroker(broker.Kind, broker.Bin, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	conf := filepath.Join(b.Dir, "broker.conf")
	text := MosquittoConfig(b.MQTTPort, filepath.Join(b.Dir, "store")) + mosquittoExtra + "\n"
	if err := os.WriteFile(conf, []byte(text), 0o644); err != nil {
		t.Fatal(err)
	}
	log, err := os.Create(filepath.Join(b.Dir, "broker.log"))
	if err != nil {
		t.Fatal(err)
	}
	b.logFile = log
	b.cmd = exec.Command(b.Bin, "-c", conf)
	b.cmd.Stdout, b.cmd.Stderr = log, log
	if err := b.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(b.Stop)
	if err := waitPort(b.MQTTPort, 15*time.Second); err != nil {
		t.Fatal(err)
	}
	return b
}

func TestMQTT5_ConnectAssignsClientIDAndAdvertisesLimits(t *testing.T) {
	requireTier(t, "mqtt5")
	c, ack := connectV5(t, broker, "", true, nil)
	if ack.ReasonCode != 0 {
		t.Fatalf("CONNACK reason %#x", ack.ReasonCode)
	}
	if ack.Properties.AssignedClientID == "" {
		t.Fatal("no assigned client identifier for an empty client id")
	}
	if ack.SessionPresent {
		t.Fatal("session present for a new client")
	}
	// Whatever the broker advertises must hold: QoS 2 and retain are available.
	if q := ack.Properties.MaximumQOS; q != nil && *q < 2 {
		t.Fatalf("maximum QoS %d", *q)
	}
	if r := ack.Properties.RetainAvailable; r != nil && *r == 0 {
		t.Fatal("retain not available")
	}
	c.sync()
	c.disconnect(0, nil)

	// A client id given is kept and not echoed back.
	_, ack = connectV5(t, broker, uniq("v5id"), true, nil)
	if ack.ReasonCode != 0 || ack.Properties.AssignedClientID != "" {
		t.Fatalf("CONNACK %s", ack)
	}
}

func TestMQTT5_MQTT3AndMQTT5ClientsShareTopics(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("mixed/")
	sub, _ := connectV5(t, broker, uniq("v5sub"), true, nil)
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})

	ch := make(chan mqtt.Message, 4)
	old := connectMQTT(t, uniq("v3"))
	wait(t, old.Subscribe(topic+"/#", 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))
	wait(t, old.Publish(topic+"/from3", 1, false, "three"))

	got := sub.publish()
	if got.Topic != topic+"/from3" || string(got.Payload) != "three" || got.QoS != 1 {
		t.Fatalf("v5 subscriber got %s", got)
	}
	sub.ack(got)
	recv(t, ch) // its own message

	pub, _ := connectV5(t, broker, uniq("v5pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic + "/from5", QoS: 1, PacketID: 1, Payload: []byte("five"),
		Properties: &packets.Properties{User: []packets.User{{Key: "k", Value: "v"}}}})
	m := recv(t, ch)
	if m.Topic() != topic+"/from5" || string(m.Payload()) != "five" {
		t.Fatalf("v3 subscriber got %s %q", m.Topic(), m.Payload())
	}
}

func TestMQTT5_PropertiesReachSubscribers(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("props/")
	sub, _ := connectV5(t, broker, uniq("sub"), true, nil)
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)

	users := []packets.User{{Key: "a", Value: "1"}, {Key: "b", Value: "x: y"}, {Key: "a", Value: "2"}, {Key: "ünï", Value: ""}}
	sent := &packets.Properties{
		PayloadFormat:   u8(1),
		ContentType:     "application/json",
		ResponseTopic:   topic + "/reply",
		CorrelationData: []byte{0, 1, 2, 0xff, '\r', '\n'},
		User:            users,
	}
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte(`{"a":1}`), Properties: sent})
	got := sub.publish()
	p := got.Properties
	if string(got.Payload) != `{"a":1}` {
		t.Fatalf("payload %q", got.Payload)
	}
	if p.PayloadFormat == nil || *p.PayloadFormat != 1 {
		t.Fatalf("payload format %v", p.PayloadFormat)
	}
	if p.ContentType != sent.ContentType || p.ResponseTopic != sent.ResponseTopic || !bytes.Equal(p.CorrelationData, sent.CorrelationData) {
		t.Fatalf("properties %s", p)
	}
	if fmt.Sprint(p.User) != fmt.Sprint(users) {
		t.Fatalf("user properties %v, want %v in order", p.User, users)
	}
	if p.MessageExpiry != nil || p.TopicAlias != nil || p.SubscriptionIdentifier != nil {
		t.Fatalf("unexpected properties %s", p)
	}
	sub.ack(got)

	// The same for QoS 0 and for a retained message
	pub.pub(&packets.Publish{Topic: topic, QoS: 0, Retain: true, Payload: []byte("r"), Properties: sent})
	if got := sub.publish(); got.Properties.ContentType != sent.ContentType || fmt.Sprint(got.Properties.User) != fmt.Sprint(users) {
		t.Fatalf("QoS 0 publish %s", got)
	}
	late, _ := connectV5(t, broker, uniq("late"), true, nil)
	late.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	got = late.publish()
	if !got.Retain || got.Properties.ResponseTopic != sent.ResponseTopic || !bytes.Equal(got.Properties.CorrelationData, sent.CorrelationData) ||
		fmt.Sprint(got.Properties.User) != fmt.Sprint(users) {
		t.Fatalf("retained %s", got)
	}
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Retain: true})
}

func TestMQTT5_RequestResponse(t *testing.T) {
	requireTier(t, "mqtt5")
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	topic := uniq("svc/")
	dial := func(id string, handler func(paho.PublishReceived) (bool, error)) *paho.Client {
		conn, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", broker.MQTTPort))
		if err != nil {
			t.Fatal(err)
		}
		c := paho.NewClient(paho.ClientConfig{Conn: conn, OnPublishReceived: []func(paho.PublishReceived) (bool, error){handler}})
		if _, err := c.Connect(ctx, &paho.Connect{ClientID: id, CleanStart: true, KeepAlive: 30}); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = c.Disconnect(&paho.Disconnect{}) })
		return c
	}
	var responder *paho.Client
	responder = dial(uniq("responder"), func(r paho.PublishReceived) (bool, error) {
		req := r.Packet
		_, err := responder.Publish(ctx, &paho.Publish{
			Topic: req.Properties.ResponseTopic, QoS: 1, Payload: append([]byte("re: "), req.Payload...),
			Properties: &paho.PublishProperties{CorrelationData: req.Properties.CorrelationData},
		})
		return true, err
	})
	if _, err := responder.Subscribe(ctx, &paho.Subscribe{Subscriptions: []paho.SubscribeOptions{{Topic: topic + "/req", QoS: 1}}}); err != nil {
		t.Fatal(err)
	}
	replies := make(chan *paho.Publish, 4)
	requester := dial(uniq("requester"), func(r paho.PublishReceived) (bool, error) {
		replies <- r.Packet
		return true, nil
	})
	if _, err := requester.Subscribe(ctx, &paho.Subscribe{Subscriptions: []paho.SubscribeOptions{{Topic: topic + "/resp", QoS: 1}}}); err != nil {
		t.Fatal(err)
	}
	if _, err := requester.Publish(ctx, &paho.Publish{Topic: topic + "/req", QoS: 1, Payload: []byte("ping"),
		Properties: &paho.PublishProperties{ResponseTopic: topic + "/resp", CorrelationData: []byte("id-42")}}); err != nil {
		t.Fatal(err)
	}
	select {
	case r := <-replies:
		if string(r.Payload) != "re: ping" || string(r.Properties.CorrelationData) != "id-42" {
			t.Fatalf("reply %q correlation %q", r.Payload, r.Properties.CorrelationData)
		}
	case <-ctx.Done():
		t.Fatal("no reply")
	}
}

func TestMQTT5_ReasonCodes(t *testing.T) {
	requireTier(t, "mqtt5")
	c, _ := connectV5(t, broker, uniq("rc"), true, nil)
	topic := uniq("rc/")

	if rc := c.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("x")}); rc != packets.PubackNoMatchingSubscribers {
		t.Fatalf("PUBACK without subscribers: %#x", rc)
	}
	// mosquitto reports it for QoS 1 only; both are allowed.
	if rc := c.pub(&packets.Publish{Topic: topic, QoS: 2, PacketID: 2, Payload: []byte("x")}); rc != 0 && rc != packets.PubrecNoMatchingSubscribers {
		t.Fatalf("PUBREC without subscribers: %#x", rc)
	}
	if rc := c.subscribe(3, nil, packets.SubOptions{Topic: topic, QoS: 2}, packets.SubOptions{Topic: topic + "/+", QoS: 1}); !bytes.Equal(rc, []byte{2, 1}) {
		t.Fatalf("SUBACK %v", rc)
	}
	if rc := c.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 4, Payload: []byte("x")}); rc != 0 {
		t.Fatalf("PUBACK with a subscriber: %#x", rc)
	}
	c.ack(c.publish())

	c.send(&packets.Unsubscribe{PacketID: 5, Topics: []string{topic, uniq("never/")}, Properties: &packets.Properties{}})
	unsub, ok := c.nextAck().Content.(*packets.Unsuback)
	if !ok || !bytes.Equal(unsub.Reasons, []byte{packets.UnsubackSuccess, packets.UnsubackNoSubscriptionFound}) {
		t.Fatalf("UNSUBACK %v", unsub)
	}

	// PUBREL for a packet id the broker does not know
	c.send(&packets.Pubrel{PacketID: 77, Properties: &packets.Properties{}})
	comp, ok := c.nextAck().Content.(*packets.Pubcomp)
	// The specification suggests 0x92; mosquitto answers 0.
	if !ok || comp.PacketID != 77 || (comp.ReasonCode != packets.PubcompPacketIdentifierNotFound && comp.ReasonCode != 0) {
		t.Fatalf("PUBCOMP %v", comp)
	}
}

func TestMQTT5_InvalidPacketsAreRefusedWithAReason(t *testing.T) {
	requireTier(t, "mqtt5")
	// A topic alias of 0
	c, _ := connectV5(t, broker, uniq("bad"), true, nil)
	c.send(&packets.Publish{Topic: "a", Payload: []byte("x"), Properties: &packets.Properties{TopicAlias: u16(0)}})
	// The specification asks for 0x94, mosquitto sends 0x82.
	if rc := c.disconnected(); rc != packets.DisconnectTopicAliasInvalid && rc != packets.DisconnectProtocolError {
		t.Fatalf("DISCONNECT %#x for topic alias 0", rc)
	}
	// An alias that was never set
	c, _ = connectV5(t, broker, uniq("bad"), true, nil)
	c.send(&packets.Publish{Payload: []byte("x"), Properties: &packets.Properties{TopicAlias: u16(1)}})
	if rc := c.disconnected(); rc != packets.DisconnectProtocolError {
		t.Fatalf("DISCONNECT %#x for an unknown topic alias", rc)
	}
	// A session expiry set at DISCONNECT after connecting with none
	c, _ = connectV5(t, broker, uniq("bad"), true, nil)
	c.send(&packets.Disconnect{ReasonCode: 0, Properties: &packets.Properties{SessionExpiryInterval: u32(60)}})
	if rc := c.disconnected(); rc != packets.DisconnectProtocolError {
		t.Fatalf("DISCONNECT %#x for a session expiry set at disconnect", rc)
	}
}

func TestMQTT5_EnhancedAuthenticationIsRefused(t *testing.T) {
	requireTier(t, "mqtt5")
	_, ack := connectV5(t, broker, uniq("auth"), true, &packets.Properties{AuthMethod: "SCRAM-SHA-1", AuthData: []byte("x")})
	if ack.ReasonCode != packets.ConnackBadAuthenticationMethod {
		t.Fatalf("CONNACK %#x", ack.ReasonCode)
	}
}

func TestMQTT5_SessionTakeoverSendsDisconnect(t *testing.T) {
	requireTier(t, "mqtt5")
	id := uniq("takeover")
	first, _ := connectV5(t, broker, id, true, nil)
	_, ack := connectV5(t, broker, id, true, nil)
	if ack.ReasonCode != 0 {
		t.Fatalf("CONNACK %#x", ack.ReasonCode)
	}
	if rc := first.disconnected(); rc != packets.DisconnectSessionTakenOver {
		t.Fatalf("DISCONNECT %#x", rc)
	}
}

func TestMQTT5_SessionExpiry(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("sess/")
	id := uniq("sess")
	c, ack := connectV5(t, broker, id, true, &packets.Properties{SessionExpiryInterval: u32(60)})
	if ack.SessionPresent {
		t.Fatal("session present")
	}
	c.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	c.disconnect(0, nil)

	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("queued")})

	// Resumed: the session and the message queued for it are kept.
	c, ack = connectV5(t, broker, id, false, &packets.Properties{SessionExpiryInterval: u32(1)})
	if !ack.SessionPresent {
		t.Fatal("session not resumed")
	}
	if got := c.publish(); string(got.Payload) != "queued" {
		t.Fatalf("got %q", got.Payload)
	}
	// This time the session ends one second after the disconnect.
	c.disconnect(0, nil)
	time.Sleep(2500 * time.Millisecond)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Payload: []byte("late")})
	c, ack = connectV5(t, broker, id, false, nil)
	if ack.SessionPresent {
		t.Fatal("expired session resumed")
	}
	c.none(300 * time.Millisecond)
	c.disconnect(0, nil)

	// Without a session expiry interval the session ends with the connection.
	c, ack = connectV5(t, broker, id, false, nil)
	if ack.SessionPresent {
		t.Fatal("session present after a session with expiry 0")
	}
	c.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	c.disconnect(0, nil)
	c, ack = connectV5(t, broker, id, false, nil)
	if ack.SessionPresent {
		t.Fatal("session present after a session with expiry 0")
	}

	// DISCONNECT can shorten the interval to 0.
	c.disconnect(0, nil)
	c, _ = connectV5(t, broker, id, false, &packets.Properties{SessionExpiryInterval: u32(60)})
	c.disconnect(0, &packets.Properties{SessionExpiryInterval: u32(0)})
	time.Sleep(200 * time.Millisecond)
	_, ack = connectV5(t, broker, id, false, nil)
	if ack.SessionPresent {
		t.Fatal("session present after DISCONNECT with expiry 0")
	}
}

func TestMQTT5_CleanStartDiscardsTheSession(t *testing.T) {
	requireTier(t, "mqtt5")
	topic, id := uniq("clean/"), uniq("clean")
	c, _ := connectV5(t, broker, id, true, &packets.Properties{SessionExpiryInterval: u32(60)})
	c.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	c.disconnect(0, nil)
	c, ack := connectV5(t, broker, id, true, &packets.Properties{SessionExpiryInterval: u32(60)})
	if ack.SessionPresent {
		t.Fatal("clean start resumed the session")
	}
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	if rc := pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("x")}); rc != packets.PubackNoMatchingSubscribers {
		t.Fatalf("old subscription still there: PUBACK %#x", rc)
	}
	c.none(200 * time.Millisecond)
}

func TestMQTT5_MessageExpiry(t *testing.T) {
	requireTier(t, "mqtt5")
	topic, id := uniq("exp/"), uniq("exp")
	c, _ := connectV5(t, broker, id, true, &packets.Properties{SessionExpiryInterval: u32(60)})
	c.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
	c.disconnect(0, nil)

	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic + "/short", QoS: 1, PacketID: 1, Payload: []byte("short"),
		Properties: &packets.Properties{MessageExpiry: u32(1)}})
	pub.pub(&packets.Publish{Topic: topic + "/long", QoS: 1, PacketID: 2, Payload: []byte("long"),
		Properties: &packets.Properties{MessageExpiry: u32(100)}})
	pub.pub(&packets.Publish{Topic: topic + "/retained", QoS: 1, PacketID: 3, Retain: true, Payload: []byte("r"),
		Properties: &packets.Properties{MessageExpiry: u32(1)}})
	time.Sleep(2200 * time.Millisecond)

	// The queued message that expired is dropped; the other one carries
	// what is left of its lifetime.
	c, _ = connectV5(t, broker, id, false, &packets.Properties{SessionExpiryInterval: u32(60)})
	got := c.publish()
	if string(got.Payload) != "long" {
		t.Fatalf("got %q (%s)", got.Payload, got.Topic)
	}
	if e := got.Properties.MessageExpiry; e == nil || *e > 98 || *e < 90 {
		t.Fatalf("message expiry %v, want what is left of 100 seconds", e)
	}
	c.ack(got)
	c.none(300 * time.Millisecond)

	// An expired retained message is not sent to new subscribers.
	late, _ := connectV5(t, broker, uniq("late"), true, nil)
	late.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
	late.none(300 * time.Millisecond)
}

// A message expiry interval of 0 is no expiry: the message is delivered and
// a retained one stays.
func TestMQTT5_MessageExpiryOfZeroNeverExpires(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("exp0/")
	sub, _ := connectV5(t, broker, uniq("sub"), true, nil)
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic + "/zero", QoS: 1, PacketID: 1, Payload: []byte("zero"),
		Properties: &packets.Properties{MessageExpiry: u32(0)}})
	pub.pub(&packets.Publish{Topic: topic + "/none", QoS: 1, PacketID: 2, Payload: []byte("none")})
	pub.pub(&packets.Publish{Topic: topic + "/retained", QoS: 1, PacketID: 3, Retain: true, Payload: []byte("r"),
		Properties: &packets.Properties{MessageExpiry: u32(0)}})
	for _, want := range []string{"zero", "none", "r"} {
		got := sub.publish()
		if string(got.Payload) != want {
			t.Fatalf("got %q (%s), want %q", got.Payload, got.Topic, want)
		}
		if e := got.Properties.MessageExpiry; e != nil && *e != 0 {
			t.Fatalf("%q: message expiry %d", want, *e)
		}
		sub.ack(got)
	}

	// The retained message is still there for later subscribers, twice.
	for i := 0; i < 2; i++ {
		late, _ := connectV5(t, broker, uniq("late"), true, nil)
		late.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
		got := late.publish()
		if string(got.Payload) != "r" || !got.Retain {
			t.Fatalf("subscriber %d got %q retained=%t", i, got.Payload, got.Retain)
		}
		late.ack(got)
	}
	pub.pub(&packets.Publish{Topic: topic + "/retained", QoS: 1, PacketID: 4, Retain: true})
}

func TestMQTT5_TopicAliasesFromTheClient(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("alias/")
	sub, _ := connectV5(t, broker, uniq("sub"), true, nil)
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 0})
	pub, ack := connectV5(t, broker, uniq("pub"), true, nil)
	max := ack.Properties.TopicAliasMaximum
	if max == nil || *max == 0 {
		t.Fatal("the broker accepts no topic aliases")
	}
	pub.pub(&packets.Publish{Topic: topic + "/a", Payload: []byte("1"), Properties: &packets.Properties{TopicAlias: u16(1)}})
	pub.pub(&packets.Publish{Payload: []byte("2"), Properties: &packets.Properties{TopicAlias: u16(1)}})
	// Remapped to another topic
	pub.pub(&packets.Publish{Topic: topic + "/b", Payload: []byte("3"), Properties: &packets.Properties{TopicAlias: u16(1)}})
	pub.pub(&packets.Publish{Payload: []byte("4"), QoS: 1, PacketID: 9, Properties: &packets.Properties{TopicAlias: u16(1)}})
	for _, want := range []string{"a1", "a2", "b3", "b4"} {
		got := sub.publish()
		if got.Topic != topic+"/"+want[:1] || string(got.Payload) != want[1:] || got.Properties.TopicAlias != nil {
			t.Fatalf("got %s %q, want %s", got.Topic, got.Payload, want)
		}
	}
	// One above the maximum
	pub.send(&packets.Publish{Topic: topic + "/c", Payload: []byte("x"), Properties: &packets.Properties{TopicAlias: u16(*max + 1)}})
	if rc := pub.disconnected(); rc != packets.DisconnectTopicAliasInvalid {
		t.Fatalf("DISCONNECT %#x", rc)
	}
}

func TestMQTT5_TopicAliasesToTheClient(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("toalias/")
	// The client takes up to 2 aliases; the broker may use them or not, but
	// the topics must come out right either way.
	sub, _ := connectV5(t, broker, uniq("sub"), true, &packets.Properties{TopicAliasMaximum: u16(2)})
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	aliases := map[uint16]string{}
	for i := 0; i < 12; i++ {
		want := fmt.Sprintf("%s/%d", topic, i%4)
		pub.pub(&packets.Publish{Topic: want, QoS: 1, PacketID: uint16(i + 1), Payload: []byte("x")})
		got := sub.publish()
		name := got.Topic
		if a := got.Properties.TopicAlias; a != nil {
			if *a == 0 || *a > 2 {
				t.Fatalf("topic alias %d beyond the client's maximum", *a)
			}
			if name != "" {
				aliases[*a] = name
			} else {
				name = aliases[*a]
			}
		}
		if name != want {
			t.Fatalf("message %d on %q, want %q", i, name, want)
		}
		sub.ack(got)
	}
}

func TestMQTT5_ReceiveMaximumOfTheClient(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("recvmax/")
	sub, _ := connectV5(t, broker, uniq("sub"), true, &packets.Properties{ReceiveMaximum: u16(2)})
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	for i := 1; i <= 5; i++ {
		pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: uint16(i), Payload: []byte{byte('0' + i)}})
	}
	first, second := sub.publish(), sub.publish()
	sub.none(300 * time.Millisecond)
	sub.ack(first)
	third := sub.publish()
	sub.none(300 * time.Millisecond)
	sub.ack(second)
	sub.ack(third)
	fourth, fifth := sub.publish(), sub.publish()
	if got := string(bytes.Join([][]byte{first.Payload, second.Payload, third.Payload, fourth.Payload, fifth.Payload}, nil)); got != "12345" {
		t.Fatalf("order %q", got)
	}
}

func TestMQTT5_MaximumPacketSizeOfTheClient(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("small/")
	sub, _ := connectV5(t, broker, uniq("sub"), true, &packets.Properties{MaximumPacketSize: u32(200)})
	sub.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: bytes.Repeat([]byte("x"), 300)})
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Payload: []byte("fits")})
	if got := sub.publish(); string(got.Payload) != "fits" {
		t.Fatalf("got %d bytes", len(got.Payload))
	}
}

func TestMQTT5_MaximumPacketSizeOfTheBroker(t *testing.T) {
	requireTier(t, "mqtt5")
	// tedge-broker derives the limit from max_payload.
	b := startMQTT5Broker(t, "max_packet_size 1000", "max_payload: 1000\n", "")
	c, ack := connectV5(t, b, uniq("big"), true, nil)
	m := ack.Properties.MaximumPacketSize
	if m == nil || *m < 1000 {
		t.Fatalf("maximum packet size %v", m)
	}
	c.pub(&packets.Publish{Topic: "big", QoS: 1, PacketID: 1, Payload: bytes.Repeat([]byte("x"), 500)})
	c.send(&packets.Publish{Topic: "big", QoS: 1, PacketID: 2, Payload: bytes.Repeat([]byte("x"), int(*m)), Properties: &packets.Properties{}})
	if rc := c.disconnected(); rc != packets.DisconnectPacketTooLarge {
		t.Fatalf("DISCONNECT %#x", rc)
	}
}

func TestMQTT5_ServerKeepAlive(t *testing.T) {
	requireTier(t, "mqtt5")
	b := startMQTT5Broker(t, "max_keepalive 10", "", "max_keepalive: 10\n")
	c := dialV5(t, b)
	ack := c.connect(&packets.Connect{ClientID: uniq("ka"), CleanStart: true, KeepAlive: 60})
	if k := ack.Properties.ServerKeepAlive; k == nil || *k != 10 {
		t.Fatalf("server keep alive %v", k)
	}
	c = dialV5(t, b)
	ack = c.connect(&packets.Connect{ClientID: uniq("ka"), CleanStart: true, KeepAlive: 5})
	if k := ack.Properties.ServerKeepAlive; k != nil && *k != 5 {
		t.Fatalf("server keep alive %d for a client asking for 5", *k)
	}
}

func TestMQTT5_NoLocal(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("nolocal/")
	c, _ := connectV5(t, broker, uniq("self"), true, nil)
	c.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1, NoLocal: true})
	other, _ := connectV5(t, broker, uniq("other"), true, nil)
	c.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("mine")})
	other.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("theirs")})
	if got := c.publish(); string(got.Payload) != "theirs" {
		t.Fatalf("got %q", got.Payload)
	}
}

func TestMQTT5_RetainAsPublished(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("rap/")
	keep, _ := connectV5(t, broker, uniq("keep"), true, nil)
	keep.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1, RetainAsPublished: true})
	clear, _ := connectV5(t, broker, uniq("clear"), true, nil)
	clear.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Retain: true, Payload: []byte("r")})
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Payload: []byte("n")})
	if a, b := keep.publish(), keep.publish(); !a.Retain || b.Retain {
		t.Fatalf("retain as published: %t %t", a.Retain, b.Retain)
	}
	if a, b := clear.publish(), clear.publish(); a.Retain || b.Retain {
		t.Fatalf("without retain as published: %t %t", a.Retain, b.Retain)
	}
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 3, Retain: true})
}

func TestMQTT5_RetainHandling(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("rh/")
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Retain: true, Payload: []byte("r")})
	defer pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Retain: true})

	c, _ := connectV5(t, broker, uniq("rh"), true, nil)
	// 0: on every subscribe
	for i := 0; i < 2; i++ {
		c.subscribe(uint16(1+i), nil, packets.SubOptions{Topic: topic, QoS: 1, RetainHandling: 0})
		got := c.publish()
		if !got.Retain || string(got.Payload) != "r" {
			t.Fatalf("retain handling 0: %s", got)
		}
		c.ack(got)
	}
	// 1: only for a new subscription
	other := uniq("rh/") + "/x"
	pub.pub(&packets.Publish{Topic: other, QoS: 1, PacketID: 3, Retain: true, Payload: []byte("o")})
	defer pub.pub(&packets.Publish{Topic: other, QoS: 1, PacketID: 4, Retain: true})
	c.subscribe(3, nil, packets.SubOptions{Topic: other, QoS: 1, RetainHandling: 1})
	c.ack(c.publish())
	c.subscribe(4, nil, packets.SubOptions{Topic: other, QoS: 1, RetainHandling: 1})
	c.none(300 * time.Millisecond)
	// 2: never
	d, _ := connectV5(t, broker, uniq("rh"), true, nil)
	d.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1, RetainHandling: 2})
	d.none(300 * time.Millisecond)
}

func TestMQTT5_SubscriptionIdentifiers(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("subid/")
	c, _ := connectV5(t, broker, uniq("subid"), true, nil)
	c.subscribe(1, &packets.Properties{SubscriptionIdentifier: intp(7)}, packets.SubOptions{Topic: topic + "/+", QoS: 1})
	c.subscribe(2, &packets.Properties{SubscriptionIdentifier: intp(300000)}, packets.SubOptions{Topic: topic + "/b", QoS: 1})
	c.subscribe(3, nil, packets.SubOptions{Topic: topic + "/c", QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic + "/a", QoS: 1, PacketID: 1, Payload: []byte("a")})
	if got := c.publish(); got.Properties.SubscriptionIdentifier == nil || *got.Properties.SubscriptionIdentifier != 7 {
		t.Fatalf("a: subscription identifier %v", got.Properties.SubscriptionIdentifier)
	}
	// Matches both subscriptions: either one message per subscription with
	// its identifier, or one message with both.
	pub.pub(&packets.Publish{Topic: topic + "/b", QoS: 1, PacketID: 2, Payload: []byte("b")})
	var ids []int
	first := c.publish()
	ids = append(ids, *first.Properties.SubscriptionIdentifier)
	select {
	case p := <-c.in:
		ids = append(ids, *p.Content.(*packets.Publish).Properties.SubscriptionIdentifier)
	case <-time.After(500 * time.Millisecond):
		t.Skip("one message for both subscriptions: paho keeps only one of its identifiers")
	}
	sort.Ints(ids)
	if fmt.Sprint(ids) != "[7 300000]" {
		t.Fatalf("b: subscription identifiers %v", ids)
	}
	pub.pub(&packets.Publish{Topic: topic + "/c", QoS: 1, PacketID: 3, Payload: []byte("c")})
	got := c.publish()
	for got.Topic != topic+"/c" {
		got = c.publish()
	}
	if got.Properties.SubscriptionIdentifier != nil && *got.Properties.SubscriptionIdentifier != 7 {
		t.Fatalf("c: subscription identifier %v", *got.Properties.SubscriptionIdentifier)
	}
}

func TestMQTT5_SubscriptionIdentifierOnRetainedMessages(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("subidr/")
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Retain: true, Payload: []byte("r")})
	defer pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 2, Retain: true})
	c, _ := connectV5(t, broker, uniq("subid"), true, nil)
	c.subscribe(1, &packets.Properties{SubscriptionIdentifier: intp(42)}, packets.SubOptions{Topic: topic, QoS: 1})
	if got := c.publish(); got.Properties.SubscriptionIdentifier == nil || *got.Properties.SubscriptionIdentifier != 42 {
		t.Fatalf("subscription identifier %v", got.Properties.SubscriptionIdentifier)
	}
}

func intp(v int) *int { return &v }

func TestMQTT5_SharedSubscriptions(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("shared/")
	group := uniq("g")
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	pub.pub(&packets.Publish{Topic: topic + "/x", QoS: 1, PacketID: 1, Retain: true, Payload: []byte("retained")})
	defer pub.pub(&packets.Publish{Topic: topic + "/x", QoS: 1, PacketID: 2, Retain: true})

	a, _ := connectV5(t, broker, uniq("a"), true, nil)
	b, _ := connectV5(t, broker, uniq("b"), true, nil)
	all, _ := connectV5(t, broker, uniq("all"), true, nil)
	share := "$share/" + group + "/" + topic + "/#"
	for _, c := range []*v5{a, b} {
		if rc := c.subscribe(1, nil, packets.SubOptions{Topic: share, QoS: 1}); rc[0] != 1 {
			t.Fatalf("SUBACK %#x", rc[0])
		}
	}
	all.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})
	all.ack(all.publish()) // the retained message
	// A shared subscription gets no retained messages.
	a.none(200 * time.Millisecond)
	b.none(10 * time.Millisecond)

	// MQTT 3.1.1 clients can share too.
	ch := make(chan mqtt.Message, 64)
	old := connectMQTT(t, uniq("v3share"))
	wait(t, old.Subscribe(share, 1, func(_ mqtt.Client, m mqtt.Message) { ch <- m }))

	const n = 60
	for i := 0; i < n; i++ {
		pub.pub(&packets.Publish{Topic: topic + "/x", QoS: 1, PacketID: uint16(10 + i), Payload: []byte(fmt.Sprint(i))})
	}
	seen := map[string]int{}
	count := map[string]int{}
	for i := 0; i < n; i++ {
		all.ack(all.publish())
	}
	deadline := time.After(5 * time.Second)
	for len(seen) < n {
		select {
		case p := <-a.in:
			m := p.Content.(*packets.Publish)
			a.ack(m)
			seen[string(m.Payload)]++
			count["a"]++
		case p := <-b.in:
			m := p.Content.(*packets.Publish)
			b.ack(m)
			seen[string(m.Payload)]++
			count["b"]++
		case m := <-ch:
			seen[string(m.Payload())]++
			count["v3"]++
		case <-deadline:
			t.Fatalf("%d of %d messages reached the group (%v)", len(seen), n, count)
		}
	}
	for m, k := range seen {
		if k != 1 {
			t.Fatalf("message %s delivered %d times in the group", m, k)
		}
	}
	if count["a"] == 0 || count["b"] == 0 || count["v3"] == 0 {
		t.Fatalf("not shared: %v", count)
	}
	a.none(200 * time.Millisecond)
	b.none(10 * time.Millisecond)

	// After an unsubscribe the others get everything.
	a.send(&packets.Unsubscribe{PacketID: 2, Topics: []string{share}, Properties: &packets.Properties{}})
	if u, ok := a.nextAck().Content.(*packets.Unsuback); !ok || u.Reasons[0] != 0 {
		t.Fatalf("UNSUBACK %v", u)
	}
	wait(t, old.Unsubscribe(share))
	for i := 0; i < 5; i++ {
		pub.pub(&packets.Publish{Topic: topic + "/x", QoS: 1, PacketID: uint16(100 + i), Payload: []byte("b")})
		b.ack(b.publish())
	}
	a.none(200 * time.Millisecond)
}

func TestMQTT5_SharedSubscriptionsAreSharedPerFilter(t *testing.T) {
	requireTier(t, "mqtt5")
	// One group name, two filters: two shared subscriptions, each of which
	// gets every message once.
	topic, group := uniq("pershare/"), uniq("g")
	a, _ := connectV5(t, broker, uniq("a"), true, nil)
	b, _ := connectV5(t, broker, uniq("b"), true, nil)
	a.subscribe(1, nil, packets.SubOptions{Topic: "$share/" + group + "/" + topic + "/#", QoS: 1})
	b.subscribe(1, nil, packets.SubOptions{Topic: "$share/" + group + "/" + topic + "/+", QoS: 1})
	pub, _ := connectV5(t, broker, uniq("pub"), true, nil)
	for i := 1; i <= 3; i++ {
		pub.pub(&packets.Publish{Topic: topic + "/x", QoS: 1, PacketID: uint16(i), Payload: []byte{byte('0' + i)}})
	}
	for _, c := range []*v5{a, b} {
		var got []byte
		for i := 0; i < 3; i++ {
			m := c.publish()
			c.ack(m)
			got = append(got, m.Payload...)
		}
		if string(got) != "123" {
			t.Fatalf("got %q", got)
		}
	}
}

func TestMQTT5_SharedSubscriptionErrors(t *testing.T) {
	requireTier(t, "mqtt5")
	// mosquitto 2.0 accepts the subscription and keeps the connection open
	skipKnownDeviationBefore(t, "it does not treat No Local on a shared subscription as a protocol error (MQTT-3.8.3-4)", KindMosquitto, 2, 1, 0)
	c, _ := connectV5(t, broker, uniq("shareerr"), true, nil)
	// No Local on a shared subscription is a protocol error.
	c.send(&packets.Subscribe{PacketID: 1, Properties: &packets.Properties{},
		Subscriptions: []packets.SubOptions{{Topic: "$share/g/a", QoS: 1, NoLocal: true}}})
	if rc := c.disconnected(); rc != packets.DisconnectProtocolError {
		t.Fatalf("DISCONNECT %#x", rc)
	}
}

func TestMQTT5_WillDelay(t *testing.T) {
	requireTier(t, "mqtt5")
	topic := uniq("will/")
	watcher, _ := connectV5(t, broker, uniq("watch"), true, nil)
	watcher.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})

	will := func(id, name string, delay uint32, clean bool) *v5 {
		c := dialV5(t, broker)
		ack := c.connect(&packets.Connect{ClientID: id, CleanStart: clean, KeepAlive: 30,
			Properties: &packets.Properties{SessionExpiryInterval: u32(60)},
			WillFlag:   true, WillTopic: topic + "/" + name, WillQOS: 1, WillMessage: []byte(name),
			WillProperties: &packets.Properties{WillDelayInterval: u32(delay), ContentType: "text/plain",
				User: []packets.User{{Key: "why", Value: "gone"}}}})
		if ack.ReasonCode != 0 {
			t.Fatalf("CONNACK %#x", ack.ReasonCode)
		}
		return c
	}

	// Reconnecting within the delay cancels the will.
	id := uniq("w1")
	c := will(id, "cancelled", 2, true)
	c.conn.Close()
	time.Sleep(300 * time.Millisecond)
	c = will(id, "cancelled", 2, false)
	c.disconnect(0, &packets.Properties{SessionExpiryInterval: u32(0)})

	// Otherwise it is sent once the delay has passed.
	start := time.Now()
	c = will(uniq("w2"), "delayed", 2, true)
	c.conn.Close()
	got := watcher.publish()
	if got.Topic != topic+"/delayed" {
		t.Fatalf("will %s", got.Topic)
	}
	// mosquitto checks wills once a second, so allow for that.
	if d := time.Since(start); d < 1000*time.Millisecond {
		t.Fatalf("will sent after %v, before its delay", d)
	}
	// mosquitto 2.1 drops the content type of a will, so only check the user properties.
	if fmt.Sprint(got.Properties.User) != "[{why gone}]" {
		t.Fatalf("will properties %s", got.Properties)
	}
	watcher.ack(got)

	// DISCONNECT with reason 0x04 sends the will at once.
	c = will(uniq("w3"), "asked", 0, true)
	c.disconnect(packets.DisconnectDisconnectWithWillMessage, &packets.Properties{SessionExpiryInterval: u32(0)})
	got = watcher.publish()
	if got.Topic != topic+"/asked" {
		t.Fatalf("will %s", got.Topic)
	}
	watcher.ack(got)
	watcher.none(1500 * time.Millisecond)
}

func TestMQTT5_PayloadFormatIsForwardedUnchecked(t *testing.T) {
	requireTier(t, "mqtt5")
	// Validating UTF-8 is optional; mosquitto does not, so neither does
	// tedge-broker: the message and its indicator are passed on.
	topic := uniq("utf8/")
	c, _ := connectV5(t, broker, uniq("utf8"), true, nil)
	c.subscribe(1, nil, packets.SubOptions{Topic: topic, QoS: 1})
	if rc := c.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte{0xff, 0xfe},
		Properties: &packets.Properties{PayloadFormat: u8(1)}}); rc != 0 {
		t.Fatalf("PUBACK %#x", rc)
	}
	got := c.publish()
	if !bytes.Equal(got.Payload, []byte{0xff, 0xfe}) || got.Properties.PayloadFormat == nil || *got.Properties.PayloadFormat != 1 {
		t.Fatalf("got %s", got)
	}
}

func TestMQTT5_SessionAndPropertiesSurviveARestart(t *testing.T) {
	requireTier(t, "mqtt5")
	testMQTT5Restart(t, false)
}

func TestMQTT5_SessionAndPropertiesSurviveACrash(t *testing.T) {
	requireTier(t, "mqtt5")
	skipKnownDeviation(t, "mosquitto writes its persistence file only on autosave or shutdown", KindMosquitto)
	testMQTT5Restart(t, true)
}

func testMQTT5Restart(t *testing.T, crash bool) {
	b := startMQTT5Broker(t, "", "", "")
	topic, id := uniq("restart5/"), uniq("restart5")
	// mosquitto saves only sessions that did not start clean.
	c, _ := connectV5(t, b, id, false, &packets.Properties{SessionExpiryInterval: u32(3600)})
	c.subscribe(1, &packets.Properties{SubscriptionIdentifier: intp(5)}, packets.SubOptions{Topic: topic, QoS: 1, NoLocal: true})
	c.disconnect(0, nil)
	pub, _ := connectV5(t, b, uniq("pub"), true, nil)
	props := &packets.Properties{ContentType: "text/plain", User: []packets.User{{Key: "k", Value: "v"}}, ResponseTopic: "r/t",
		CorrelationData: []byte("c"), MessageExpiry: u32(3600)}
	pub.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 1, Payload: []byte("queued"), Properties: props})
	pub.pub(&packets.Publish{Topic: topic + "/r", QoS: 1, PacketID: 2, Retain: true, Payload: []byte("retained"), Properties: props})
	if crash {
		// Acknowledged, so it must be kept.
		b.Kill()
	} else {
		time.Sleep(100 * time.Millisecond)
		b.Stop()
	}
	if err := b.Start(); err != nil {
		t.Fatal(err)
	}
	c, ack := connectV5(t, b, id, false, &packets.Properties{SessionExpiryInterval: u32(3600)})
	if !ack.SessionPresent {
		l, _ := os.ReadFile(filepath.Join(b.Dir, "broker.log"))
		t.Fatalf("session lost: %s", l)
	}
	check := func(got *packets.Publish, payload string) {
		t.Helper()
		p := got.Properties
		if string(got.Payload) != payload || p.ContentType != "text/plain" || fmt.Sprint(p.User) != "[{k v}]" ||
			p.ResponseTopic != "r/t" || string(p.CorrelationData) != "c" || p.MessageExpiry == nil || *p.MessageExpiry > 3600 {
			t.Fatalf("got %s", got)
		}
	}
	got := c.publish()
	check(got, "queued")
	if s := got.Properties.SubscriptionIdentifier; s == nil || *s != 5 {
		t.Fatalf("subscription identifier %v", s)
	}
	c.ack(got)
	// No Local is kept too.
	c.pub(&packets.Publish{Topic: topic, QoS: 1, PacketID: 3, Payload: []byte("own")})
	c.none(300 * time.Millisecond)

	late, _ := connectV5(t, b, uniq("late"), true, nil)
	late.subscribe(1, nil, packets.SubOptions{Topic: topic + "/r", QoS: 1})
	check(late.publish(), "retained")
}

func TestMQTT5_NATSHeadersCarryUserProperties(t *testing.T) {
	requireTier(t, "mqtt5")
	if broker.Port == 0 {
		t.Skip("needs a NATS listener")
	}
	nc := connectNATS(t)
	topic := uniq("hdr/")
	subject := strings.ReplaceAll(topic, "/", ".")
	sub, err := nc.SubscribeSync(subject + ".>")
	if err != nil {
		t.Fatal(err)
	}
	if err := nc.Flush(); err != nil {
		t.Fatal(err)
	}
	c, _ := connectV5(t, broker, uniq("hdr"), true, nil)
	c.subscribe(1, nil, packets.SubOptions{Topic: topic + "/#", QoS: 1})

	// MQTT 5 to NATS: user properties are headers, the response topic is
	// the reply subject.
	c.pub(&packets.Publish{Topic: topic + "/m", QoS: 1, PacketID: 1, Payload: []byte("m"), Properties: &packets.Properties{
		ContentType: "text/plain", ResponseTopic: topic + "/reply",
		User: []packets.User{{Key: "a", Value: "1"}, {Key: "a", Value: "2"}, {Key: "b", Value: "x"}}}})
	c.ack(c.publish())
	msg, err := sub.NextMsg(3 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if fmt.Sprint(msg.Header.Values("a")) != "[1 2]" || msg.Header.Get("b") != "x" || msg.Header.Get("Content-Type") != "text/plain" {
		t.Fatalf("headers %v", msg.Header)
	}
	if msg.Reply != subject+".reply" {
		t.Fatalf("reply %q", msg.Reply)
	}

	// NATS to MQTT 5: headers are user properties, the reply subject is the
	// response topic, so an MQTT 5 client can answer a NATS request.
	go func() {
		got := c.publish()
		c.pub(&packets.Publish{Topic: got.Properties.ResponseTopic, QoS: 0, Payload: append([]byte("re: "), got.Payload...),
			Properties: &packets.Properties{User: got.Properties.User}})
	}()
	req := nats.NewMsg(subject + ".svc")
	req.Header.Add("k", "v")
	req.Data = []byte("q")
	resp, err := nc.RequestMsg(req, 3*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if string(resp.Data) != "re: q" || resp.Header.Get("k") != "v" {
		t.Fatalf("response %q %v", resp.Data, resp.Header)
	}
}
