// Package mqttraw is a minimal MQTT 3.1.1 client for load tests. A general
// client library (paho) tops out at about 60,000 messages/s, below what the
// brokers can do, so it measures itself. This one writes PUBLISH packets in
// large batches and only counts what it receives.
package mqttraw

import (
	"bufio"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"sync/atomic"
	"time"
)

// Conn is one MQTT connection. Use it from one reader and one writer.
type Conn struct {
	net.Conn
	r *bufio.Reader
}

// Disconnect tells the broker that the client leaves, and closes the connection.
// Without it, the broker may learn of that late or never, such as from the
// emulated network of a virtual device.
func (c *Conn) Disconnect() {
	_ = c.SetWriteDeadline(time.Now().Add(time.Second))
	_, _ = c.Write([]byte{0xe0, 0})
	_ = c.Close()
}

// Connect opens a connection with keep alive off
func Connect(addr, id string, clean bool) (*Conn, error) {
	nc, err := net.DialTimeout("tcp", addr, 5*time.Second)
	if err != nil {
		return nil, err
	}
	c := &Conn{Conn: nc, r: bufio.NewReaderSize(nc, 256*1024)}
	flags := byte(0)
	if clean {
		flags = 2
	}
	body := append([]byte{0, 4, 'M', 'Q', 'T', 'T', 4, flags, 0, 0}, str(id)...)
	if _, err := nc.Write(packet(0x10, body)); err != nil {
		return nil, err
	}
	first, ack, err := c.read()
	if err != nil {
		return nil, err
	}
	if first != 0x20 || len(ack) != 2 || ack[1] != 0 {
		return nil, fmt.Errorf("CONNACK %x %x", first, ack)
	}
	return c, nil
}

// Subscribe subscribes to one filter and waits for the SUBACK
func (c *Conn) Subscribe(filter string, qos byte) error {
	body := append([]byte{0, 1}, str(filter)...)
	if _, err := c.Write(packet(0x82, append(body, qos))); err != nil {
		return err
	}
	first, ack, err := c.read()
	if err != nil {
		return err
	}
	if first != 0x90 || len(ack) != 3 || ack[2] == 0x80 {
		return fmt.Errorf("SUBACK %x %x", first, ack)
	}
	return nil
}

// Receive counts PUBLISH packets in got, and acknowledges those with QoS 1,
// until the connection closes
func (c *Conn) Receive(got *atomic.Int64) error {
	var acks []byte
	for {
		first, body, err := c.read()
		if err != nil {
			return err
		}
		if first>>4 != 3 {
			continue
		}
		if first&6 != 0 {
			topic := int(binary.BigEndian.Uint16(body))
			acks = append(acks, 0x40, 2, body[2+topic], body[3+topic])
		}
		got.Add(1)
		// Acknowledge together what arrived together
		if len(acks) > 0 && c.r.Buffered() == 0 {
			if _, err := c.Write(acks); err != nil {
				return err
			}
			acks = acks[:0]
		}
	}
}

// Publish sends n messages. With QoS 1 at most window are unacknowledged;
// it returns once all are acknowledged.
func (c *Conn) Publish(topic string, n, size int, qos byte, window int) error {
	body := str(topic)
	pidAt := len(body)
	if qos > 0 {
		body = append(body, 0, 0)
	}
	body = append(body, make([]byte, size)...)
	one := packet(0x30|qos<<1, body)
	pidAt += len(one) - len(body)

	batch := max(1, 32*1024/len(one))
	if qos == 0 {
		buf := make([]byte, 0, batch*len(one))
		for range batch {
			buf = append(buf, one...)
		}
		for n > 0 {
			k := min(n, batch)
			if _, err := c.Write(buf[:k*len(one)]); err != nil {
				return err
			}
			n -= k
		}
		return nil
	}

	buf := make([]byte, 0, batch*len(one))
	pid, sent, acked := uint16(0), 0, 0
	for acked < n {
		buf = buf[:0]
		for sent < n && sent-acked < window && len(buf) < cap(buf) {
			if pid++; pid == 0 {
				pid = 1
			}
			at := len(buf)
			buf = append(buf, one...)
			binary.BigEndian.PutUint16(buf[at+pidAt:], pid)
			sent++
		}
		if len(buf) > 0 {
			if _, err := c.Write(buf); err != nil {
				return err
			}
		}
		if sent < n && sent-acked < window && c.r.Buffered() == 0 {
			continue
		}
		for {
			first, _, err := c.read()
			if err != nil {
				return err
			}
			if first != 0x40 {
				return fmt.Errorf("packet %x instead of a PUBACK", first)
			}
			acked++
			if c.r.Buffered() == 0 {
				break
			}
		}
	}
	return nil
}

// Run sends n messages of size bytes, split over pubs publishers, to subs
// subscribers of every message. It returns the rate at which one subscriber
// received them, and how many messages did not arrive. With persistent set,
// the subscribers have persistent sessions, for which a broker has to keep
// QoS 1 messages until they are acknowledged.
func Run(addr string, n, size int, qos byte, pubs, subs, window int, persistent bool) (float64, int64, error) {
	var got atomic.Int64
	for i := range subs {
		id := fmt.Sprintf("raw-sub-%d-%t", i, persistent)
		sub, err := Connect(addr, id, !persistent)
		if err != nil {
			return 0, 0, err
		}
		defer func() {
			sub.Close()
			// A clean session ends a persistent one: left behind, it would
			// collect the messages of the next run
			if again, err := Connect(addr, id, true); err == nil {
				again.Close()
			}
		}()
		if err := sub.Subscribe("raw/#", qos); err != nil {
			return 0, 0, err
		}
		go func() { _ = sub.Receive(&got) }()
	}
	errs := make(chan error, pubs)
	each := n / pubs
	start := time.Now()
	for i := range pubs {
		pub, err := Connect(addr, fmt.Sprintf("raw-pub-%d", i), true)
		if err != nil {
			return 0, 0, err
		}
		defer pub.Close()
		go func() { errs <- pub.Publish(fmt.Sprintf("raw/%d", i), each, size, qos, window) }()
	}
	for range pubs {
		if err := <-errs; err != nil {
			return 0, 0, err
		}
	}
	want := int64(each*pubs) * int64(subs)
	// The last messages may still be on their way, or dropped by the broker
	end, seen := time.Now(), got.Load()
	for seen < want {
		time.Sleep(time.Millisecond)
		if now := got.Load(); now != seen {
			end, seen = time.Now(), now
		} else if time.Since(end) > 2*time.Second {
			break
		}
	}
	if seen == 0 {
		return 0, want, errors.New("no message arrived")
	}
	return float64(seen) / float64(subs) / end.Sub(start).Seconds(), want - seen, nil
}

func (c *Conn) read() (byte, []byte, error) {
	first, err := c.r.ReadByte()
	if err != nil {
		return 0, nil, err
	}
	length, err := binary.ReadUvarint(c.r)
	if err != nil {
		return 0, nil, err
	}
	// Valid until the next read
	if int(length) <= c.r.Size() {
		body, err := c.r.Peek(int(length))
		if err != nil {
			return 0, nil, err
		}
		_, err = c.r.Discard(int(length))
		return first, body, err
	}
	body := make([]byte, length)
	_, err = io.ReadFull(c.r, body)
	return first, body, err
}

func str(s string) []byte {
	return append(binary.BigEndian.AppendUint16(nil, uint16(len(s))), s...)
}

func packet(first byte, body []byte) []byte {
	return append(binary.AppendUvarint([]byte{first}, uint64(len(body))), body...)
}
