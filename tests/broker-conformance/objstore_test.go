package conformance

// The objstore tier checks the object store of the nats.go jetstream
// package: objects are chunked into a stream with rollups, direct get and
// purges by subject, so it exercises those features end to end.

import (
	"bytes"
	"crypto/rand"
	"errors"
	"io"
	"testing"
	"time"

	"github.com/nats-io/nats.go/jetstream"
)

func init() {
	RegisterTier(Tier{
		Name:        "objstore",
		Prefix:      "TestObjStore_",
		Kinds:       NATSKinds,
		Description: "JetStream object store (nats.go jetstream): put, get, metadata, links, delete, list, watch, seal and status",
	})
}

func newObjectStore(t *testing.T, cfg jetstream.ObjectStoreConfig) (jetstream.JetStream, jetstream.ObjectStore) {
	t.Helper()
	js, ctx := newJS(t, connectNATS(t))
	if cfg.Bucket == "" {
		cfg.Bucket = uniq("OBJ")
	}
	if cfg.Storage == 0 {
		cfg.Storage = jetstream.FileStorage
	}
	os, err := js.CreateObjectStore(ctx, cfg)
	if err != nil {
		t.Fatalf("create object store: %v", err)
	}
	t.Cleanup(func() { js.DeleteObjectStore(bg(t), cfg.Bucket) })
	return js, os
}

func randomBytes(t *testing.T, n int) []byte {
	t.Helper()
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		t.Fatal(err)
	}
	return b
}

func TestObjStore_PutGetLargeObject(t *testing.T) {
	requireTier(t, "objstore")
	_, os := newObjectStore(t, jetstream.ObjectStoreConfig{})
	ctx := bg(t)
	// Several chunks, the last one partial.
	data := randomBytes(t, 3*128*1024+1000)
	info, err := os.Put(ctx, jetstream.ObjectMeta{Name: "big.bin", Description: "random", Headers: map[string][]string{"X-Kind": {"test"}}}, bytes.NewReader(data))
	if err != nil {
		t.Fatal(err)
	}
	if info.Size != uint64(len(data)) || info.Chunks != 4 || info.Digest == "" {
		t.Fatalf("put info: %+v", info)
	}
	res, err := os.Get(ctx, "big.bin")
	if err != nil {
		t.Fatal(err)
	}
	got, err := io.ReadAll(res)
	res.Close()
	if err != nil {
		t.Fatalf("read (digest checked by nats.go): %v", err)
	}
	if !bytes.Equal(got, data) {
		t.Fatal("object read back differs")
	}
	gi, err := os.GetInfo(ctx, "big.bin")
	if err != nil || gi.Description != "random" || gi.Headers.Get("X-Kind") != "test" || gi.NUID != info.NUID {
		t.Fatalf("info: %+v %v", gi, err)
	}

	// Empty objects work too.
	if _, err := os.PutBytes(ctx, "empty", nil); err != nil {
		t.Fatal(err)
	}
	if b, err := os.GetBytes(ctx, "empty"); err != nil || len(b) != 0 {
		t.Fatalf("empty object: %q %v", b, err)
	}
}

func TestObjStore_ReplaceAndDelete(t *testing.T) {
	requireTier(t, "objstore")
	js, os := newObjectStore(t, jetstream.ObjectStoreConfig{})
	ctx := bg(t)
	if _, err := os.PutBytes(ctx, "a", randomBytes(t, 300*1024)); err != nil {
		t.Fatal(err)
	}
	if _, err := os.PutString(ctx, "a", "small"); err != nil {
		t.Fatal(err)
	}
	if s, err := os.GetString(ctx, "a"); err != nil || s != "small" {
		t.Fatalf("replaced object: %q %v", s, err)
	}
	status, err := os.Status(ctx)
	if err != nil {
		t.Fatal(err)
	}
	// The chunks of the replaced object are purged: one chunk and one
	// metadata message remain.
	stream, err := js.Stream(ctx, "OBJ_"+status.Bucket())
	if err != nil {
		t.Fatal(err)
	}
	waitMsgs(t, stream, 2, "after replacing the object")

	if err := os.Delete(ctx, "a"); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Get(ctx, "a"); !errors.Is(err, jetstream.ErrObjectNotFound) {
		t.Fatalf("get a deleted object: %v", err)
	}
	if info, err := os.GetInfo(ctx, "a", jetstream.GetObjectInfoShowDeleted()); err != nil || !info.Deleted {
		t.Fatalf("deleted object info: %+v %v", info, err)
	}
	// Only the delete marker is left.
	waitMsgs(t, stream, 1, "after deleting the object")
	if err := os.Delete(ctx, "nope"); !errors.Is(err, jetstream.ErrObjectNotFound) {
		t.Fatalf("delete a missing object: %v", err)
	}
}

func TestObjStore_MetaLinksAndList(t *testing.T) {
	requireTier(t, "objstore")
	js, os := newObjectStore(t, jetstream.ObjectStoreConfig{})
	ctx := bg(t)
	for _, name := range []string{"one", "two", "three"} {
		if _, err := os.PutString(ctx, name, name); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.UpdateMeta(ctx, "one", jetstream.ObjectMeta{Name: "uno", Description: "renamed"}); err != nil {
		t.Fatal(err)
	}
	if s, err := os.GetString(ctx, "uno"); err != nil || s != "one" {
		t.Fatalf("renamed object: %q %v", s, err)
	}
	if _, err := os.GetInfo(ctx, "one"); !errors.Is(err, jetstream.ErrObjectNotFound) {
		t.Fatalf("old name after rename: %v", err)
	}
	if err := os.UpdateMeta(ctx, "two", jetstream.ObjectMeta{Name: "three"}); !errors.Is(err, jetstream.ErrObjectAlreadyExists) {
		t.Fatalf("rename onto an existing object: %v", err)
	}

	two, _ := os.GetInfo(ctx, "two")
	if _, err := os.AddLink(ctx, "link", two); err != nil {
		t.Fatal(err)
	}
	if s, err := os.GetString(ctx, "link"); err != nil || s != "two" {
		t.Fatalf("read through a link: %q %v", s, err)
	}
	other, err := js.CreateObjectStore(ctx, jetstream.ObjectStoreConfig{Bucket: uniq("OBJL"), Storage: jetstream.FileStorage})
	if err != nil {
		t.Fatal(err)
	}
	defer js.DeleteObjectStore(ctx, mustStatus(t, other).Bucket())
	if _, err := other.AddBucketLink(ctx, "bucket", os); err != nil {
		t.Fatal(err)
	}

	list, err := os.List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	names := map[string]bool{}
	for _, o := range list {
		names[o.Name] = true
	}
	if len(list) != 4 || !names["uno"] || !names["two"] || !names["three"] || !names["link"] {
		t.Fatalf("list: %v", names)
	}

	var buckets []string
	lister := js.ObjectStoreNames(ctx)
	for name := range lister.Name() {
		buckets = append(buckets, name)
	}
	if lister.Error() != nil || !contains(buckets, mustStatus(t, os).Bucket()) {
		t.Fatalf("object store names: %v %v", buckets, lister.Error())
	}
}

func mustStatus(t *testing.T, os jetstream.ObjectStore) jetstream.ObjectStoreStatus {
	t.Helper()
	st, err := os.Status(bg(t))
	if err != nil {
		t.Fatal(err)
	}
	return st
}

func contains(list []string, s string) bool {
	for _, x := range list {
		if x == s {
			return true
		}
	}
	return false
}

func TestObjStore_Watch(t *testing.T) {
	requireTier(t, "objstore")
	_, os := newObjectStore(t, jetstream.ObjectStoreConfig{})
	ctx := bg(t)
	if _, err := os.PutString(ctx, "before", "x"); err != nil {
		t.Fatal(err)
	}
	w, err := os.Watch(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Stop()
	next := func() *jetstream.ObjectInfo {
		t.Helper()
		select {
		case info := <-w.Updates():
			return info
		case <-time.After(3 * time.Second):
			t.Fatal("no watch update")
			return nil
		}
	}
	if info := next(); info == nil || info.Name != "before" {
		t.Fatalf("initial value: %+v", info)
	}
	if info := next(); info != nil {
		t.Fatalf("end of initial values: %+v", info)
	}
	os.PutString(ctx, "after", "y")
	if info := next(); info == nil || info.Name != "after" {
		t.Fatalf("update: %+v", info)
	}
	os.Delete(ctx, "after")
	if info := next(); info == nil || info.Name != "after" || !info.Deleted {
		t.Fatalf("delete: %+v", info)
	}
}

func TestObjStore_SealAndStatus(t *testing.T) {
	requireTier(t, "objstore")
	js, os := newObjectStore(t, jetstream.ObjectStoreConfig{Description: "sealed bucket", MaxBytes: 1 << 20})
	ctx := bg(t)
	if _, err := os.PutString(ctx, "x", "data"); err != nil {
		t.Fatal(err)
	}
	st := mustStatus(t, os)
	if st.Description() != "sealed bucket" || st.Sealed() || st.Size() == 0 || st.BackingStore() != "JetStream" {
		t.Fatalf("status: %+v", st)
	}
	if err := os.Seal(ctx); err != nil {
		t.Fatal(err)
	}
	if !mustStatus(t, os).Sealed() {
		t.Fatal("not sealed after Seal")
	}
	if _, err := os.PutString(ctx, "y", "more"); err == nil {
		t.Fatal("put into a sealed bucket succeeded")
	}
	if s, err := os.GetString(ctx, "x"); err != nil || s != "data" {
		t.Fatalf("read from a sealed bucket: %q %v", s, err)
	}
	// Reopening finds the same bucket.
	again, err := js.ObjectStore(ctx, st.Bucket())
	if err != nil || !mustStatus(t, again).Sealed() {
		t.Fatalf("reopen: %v", err)
	}
}
