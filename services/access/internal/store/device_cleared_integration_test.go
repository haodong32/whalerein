package store_test

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A rotation clear removes the Host-scoped Device tombstone that fenced
// pairing, so the rotated installation can re-pair the same Host.
func TestClearCloudDeviceRevocationRemovesTombstoneAndAdmitsPairing(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-clear", now)
	if _, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil {
		t.Fatalf("record revocation fence: %v", err)
	}
	if committed, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-before-clear", now); committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("pairing before clear = %v, err=%v, want ErrPairingFenced", committed, err)
	}
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device); err != nil {
		t.Fatalf("clear tombstone: %v", err)
	}
	// Clearing again is idempotent and never frees or blocks another pair.
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device); err != nil {
		t.Fatalf("repeat clear: %v", err)
	}
	if committed, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-after-clear", now); err != nil || !committed {
		t.Fatalf("pairing after clear = %v, err=%v, want committed", committed, err)
	}
}

// A generation-0 foreign tombstone (recorded while the Host was absent) is
// cleared by rotation even before the Host is enrolled on this node.
func TestClearCloudDeviceRevocationClearsGenerationZeroForeignTombstone(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-foreign", now)
	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	if err := s.RecordForeignDeviceRevocation(ctx, host, device, now); err != nil {
		t.Fatal(err)
	}
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device); err != nil {
		t.Fatalf("clear foreign tombstone: %v", err)
	}
	enrollCloudHost(t, s, workspace, host, revision, "enroll-reenroll", now)
	if committed, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-after-foreign-clear", now); err != nil || !committed {
		t.Fatalf("pairing after foreign clear = %v, err=%v, want committed", committed, err)
	}
}

// A device_cleared entry for a Host enrolled under another workspace must not
// erase that workspace's fence.
func TestClearCloudDeviceRevocationWorkspaceMismatchLeavesFence(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-mismatch", now)
	if _, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil {
		t.Fatalf("record revocation fence: %v", err)
	}
	if err := s.ClearCloudDeviceRevocation(ctx, "another-workspace", host, device); err != nil {
		t.Fatalf("clear with foreign workspace: %v", err)
	}
	if committed, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-mismatch", now); committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("pairing after workspace mismatch = %v, err=%v, want ErrPairingFenced", committed, err)
	}
}

// Clearing a pair with no tombstone anywhere is a no-op success.
func TestClearCloudDeviceRevocationIsIdempotentWithoutTombstone(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace", "unknown-host", "unknown-device"); err != nil {
		t.Fatalf("clear without enrollment or tombstone: %v", err)
	}
	enrollCloudHost(t, s, "workspace", "host", "1", "enroll-idempotent", now)
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace", "host", "device"); err != nil {
		t.Fatalf("clear without tombstone: %v", err)
	}
}
