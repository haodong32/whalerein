//go:build unix

package payload

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"os"
	"testing"
	"time"

	"github.com/whalerein/whalerein/access/internal/store"
)

func TestStatReportsCommittedFileLengthWithoutAReadLease(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	object := objectFixture(now)
	object.State = store.PayloadReady
	root := t.TempDir()
	lookup := object
	db := &fakeStore{t: t, getFn: func(context.Context, string) (store.PayloadObject, error) {
		return lookup, nil
	}}
	service := newTestService(t, db, testConfig(root), now)
	path := service.finalPath(object.ObjectID)
	mustWriteFile(t, path, []byte("body"))
	ref := Ref{
		ObjectID: object.ObjectID, HostID: object.HostID, DeviceID: object.DeviceID,
		ChannelID: object.ChannelID, Purpose: object.Purpose,
	}

	stat, err := service.Stat(context.Background(), ref)
	if err != nil || !stat.Found || stat.Length != object.Length {
		t.Fatalf("stat = %+v %v", stat, err)
	}
	want := sha256.Sum256([]byte("body"))
	if !bytes.Equal(stat.SHA256, want[:]) {
		t.Fatalf("stat digest = %x, want %x", stat.SHA256, want)
	}
	// The first verification of an object written before digests were recorded
	// creates the sidecar so a repeat does not stream the ciphertext again.
	sidecar, ok := readDigestSidecar(service.digestSidecarPath(object.ObjectID))
	if !ok || !bytes.Equal(sidecar, want[:]) {
		t.Fatalf("sidecar = %x %v, want %x", sidecar, ok, want)
	}

	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	stat, err = service.Stat(context.Background(), ref)
	if err != nil || stat.Found || stat.Length != 0 {
		t.Fatalf("missing file stat = %+v %v", stat, err)
	}

	// A reserved row is not a readable reference even if a file is present.
	lookup.State = store.PayloadReserved
	mustWriteFile(t, path, []byte("body"))
	stat, err = service.Stat(context.Background(), ref)
	if err != nil || stat.Found || stat.Length != 0 {
		t.Fatalf("reserved stat = %+v %v", stat, err)
	}

	lookup.State = store.PayloadReady
	mismatched := ref
	mismatched.HostID = "other-host"
	if _, err := service.Stat(context.Background(), mismatched); !errors.Is(err, ErrForbidden) {
		t.Fatalf("scope mismatch = %v, want ErrForbidden", err)
	}

	db.getFn = func(context.Context, string) (store.PayloadObject, error) {
		return store.PayloadObject{}, store.ErrNotFound
	}
	if _, err := service.Stat(context.Background(), ref); !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing row = %v, want ErrNotFound", err)
	}
}

// TestStatDetectsSameLengthContentChange proves the provider digest is what
// verification compares: a rewritten file of the exact reserved length reports
// a digest that no longer matches the reservation.
func TestStatDetectsSameLengthContentChange(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	object := objectFixture(now)
	object.State = store.PayloadReady
	root := t.TempDir()
	lookup := object
	db := &fakeStore{t: t, getFn: func(context.Context, string) (store.PayloadObject, error) {
		return lookup, nil
	}}
	service := newTestService(t, db, testConfig(root), now)
	ref := Ref{
		ObjectID: object.ObjectID, HostID: object.HostID, DeviceID: object.DeviceID,
		ChannelID: object.ChannelID, Purpose: object.Purpose,
	}
	path := service.finalPath(object.ObjectID)
	mustWriteFile(t, path, []byte("body"))

	first, err := service.Stat(context.Background(), ref)
	if err != nil || !first.Found {
		t.Fatalf("stat = %+v %v", first, err)
	}

	// Replacing the file with the same number of different bytes and dropping
	// the sidecar forces a fresh provider read, exactly like a legacy object.
	mustWriteFile(t, path, []byte("evil"))
	if err := os.Remove(service.digestSidecarPath(object.ObjectID)); err != nil {
		t.Fatal(err)
	}
	changed, err := service.Stat(context.Background(), ref)
	if err != nil || !changed.Found || changed.Length != first.Length {
		t.Fatalf("changed stat = %+v %v", changed, err)
	}
	if bytes.Equal(changed.SHA256, first.SHA256) {
		t.Fatal("same-length content change did not change the provider digest")
	}
	if bytes.Equal(changed.SHA256, object.Digest) {
		t.Fatal("corrupted bytes still match the reservation digest")
	}
}

func TestStatRejectsInvalidAndDisabledServices(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	db := &fakeStore{t: t}
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	if _, err := service.Stat(context.Background(), Ref{ObjectID: "not-an-object-id"}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("invalid ref = %v, want ErrInvalid", err)
	}

	disabled := testConfig(t.TempDir())
	disabled.Enabled = false
	disabledService, err := New(Dependencies{Store: db, Config: disabled, Now: func() time.Time { return now }})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := disabledService.Stat(context.Background(), Ref{ObjectID: objectFixture(now).ObjectID}); !errors.Is(err, ErrDisabled) {
		t.Fatalf("disabled stat = %v, want ErrDisabled", err)
	}
}
