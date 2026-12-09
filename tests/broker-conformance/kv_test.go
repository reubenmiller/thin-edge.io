package conformance

import (
	"testing"

	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "kv",
		Prefix:      "TestKV_",
		Kinds:       NATSKinds,
		Description: "Key/value buckets through the nats.go client",
	})
}

// KV is implemented client-side on top of streams, but it needs server
// support for max_msgs_per_subject, rollup headers, direct get and
// last-per-subject delivery. It is a cheap, high-value tier for device config.
func TestKV_PutGetHistory(t *testing.T) {
	requireTier(t, "kv")
	js, ctx := newJS(t, connectNATS(t))
	kv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: uniq("cfg"), History: 3})
	if err != nil {
		t.Fatal(err)
	}
	rev, err := kv.Put(ctx, "dev1.interval", []byte("10"))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := kv.Update(ctx, "dev1.interval", []byte("20"), rev); err != nil {
		t.Fatalf("CAS update: %v", err)
	}
	if _, err := kv.Update(ctx, "dev1.interval", []byte("30"), rev); err == nil {
		t.Fatal("CAS update with stale revision succeeded")
	}
	e, err := kv.Get(ctx, "dev1.interval")
	if err != nil || string(e.Value()) != "20" {
		t.Fatalf("get: %v %v", e, err)
	}
	for i := 0; i < 5; i++ {
		kv.Put(ctx, "dev1.interval", []byte("v"))
	}
	h, err := kv.History(ctx, "dev1.interval")
	if err != nil {
		t.Fatal(err)
	}
	if len(h) != 3 {
		t.Fatalf("history len %d, want 3", len(h))
	}
	if err := kv.Delete(ctx, "dev1.interval"); err != nil {
		t.Fatal(err)
	}
	if _, err := kv.Get(ctx, "dev1.interval"); err != jetstream.ErrKeyNotFound {
		t.Fatalf("get after delete: %v", err)
	}
}

func TestKV_Watch(t *testing.T) {
	requireTier(t, "kv")
	js, ctx := newJS(t, connectNATS(t))
	kv, err := js.CreateKeyValue(ctx, jetstream.KeyValueConfig{Bucket: uniq("watch")})
	if err != nil {
		t.Fatal(err)
	}
	kv.Put(ctx, "a", []byte("1"))
	w, err := kv.WatchAll(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Stop()
	first := <-w.Updates()
	if first == nil || first.Key() != "a" {
		t.Fatalf("initial value not replayed: %v", first)
	}
	if nilMarker := <-w.Updates(); nilMarker != nil {
		t.Fatal("expected end-of-initial-values marker")
	}
	kv.Put(ctx, "b", []byte("2"))
	if u := <-w.Updates(); u == nil || u.Key() != "b" {
		t.Fatalf("live update missing: %v", u)
	}
}
