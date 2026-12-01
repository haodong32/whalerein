//go:build unix

package payload

import (
	"context"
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

	length, found, err := service.Stat(context.Background(), ref)
	if err != nil || !found || length != object.Length {
		t.Fatalf("stat = %d %v %v", length, found, err)
	}

	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	length, found, err = service.Stat(context.Background(), ref)
	if err != nil || found || length != 0 {
		t.Fatalf("missing file stat = %d %v %v", length, found, err)
	}

	// A reserved row is not a readable reference even if a file is present.
	lookup.State = store.PayloadReserved
	mustWriteFile(t, path, []byte("body"))
	length, found, err = service.Stat(context.Background(), ref)
	if err != nil || found || length != 0 {
		t.Fatalf("reserved stat = %d %v %v", length, found, err)
	}

	lookup.State = store.PayloadReady
	mismatched := ref
	mismatched.HostID = "other-host"
	if _, _, err := service.Stat(context.Background(), mismatched); !errors.Is(err, ErrForbidden) {
		t.Fatalf("scope mismatch = %v, want ErrForbidden", err)
	}

	db.getFn = func(context.Context, string) (store.PayloadObject, error) {
		return store.PayloadObject{}, store.ErrNotFound
	}
	if _, _, err := service.Stat(context.Background(), ref); !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing row = %v, want ErrNotFound", err)
	}
}

func TestStatRejectsInvalidAndDisabledServices(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	db := &fakeStore{t: t}
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	if _, _, err := service.Stat(context.Background(), Ref{ObjectID: "not-an-object-id"}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("invalid ref = %v, want ErrInvalid", err)
	}

	disabled := testConfig(t.TempDir())
	disabled.Enabled = false
	disabledService, err := New(Dependencies{Store: db, Config: disabled, Now: func() time.Time { return now }})
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := disabledService.Stat(context.Background(), Ref{ObjectID: objectFixture(now).ObjectID}); !errors.Is(err, ErrDisabled) {
		t.Fatalf("disabled stat = %v, want ErrDisabled", err)
	}
}
