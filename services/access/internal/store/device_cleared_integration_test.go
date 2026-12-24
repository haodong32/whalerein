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
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("clear tombstone: %v", err)
	}
	// Clearing again is idempotent and never frees or blocks another pair.
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("repeat clear: %v", err)
	}
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-after-clear", 2, now); err != nil || !committed {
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
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("clear foreign tombstone: %v", err)
	}
	enrollCloudHost(t, s, workspace, host, revision, "enroll-reenroll", now)
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-after-foreign-clear", 2, now); err != nil || !committed {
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
	if err := s.ClearCloudDeviceRevocation(ctx, "another-workspace", host, device, 2); err != nil {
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
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace", "unknown-host", "unknown-device", 2); err != nil {
		t.Fatalf("clear without enrollment or tombstone: %v", err)
	}
	enrollCloudHost(t, s, "workspace", "host", "1", "enroll-idempotent", now)
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace", "host", "device", 2); err != nil {
		t.Fatalf("clear without tombstone: %v", err)
	}
}

// B-23: clearing a Host-scoped tombstone during client-key rotation records a
// monotonic key_generation fence so stale pre-rotation K1 pairings (both
// in-flight FINISH commits and fresh post-clear claims) are refused while K2
// succeeds.
func TestClearCloudDeviceRevocationFencesOlderKeyGenerations(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-rotate", now)
	if _, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil {
		t.Fatalf("record revocation fence: %v", err)
	}
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("clear tombstone at gen 2: %v", err)
	}
	// Lower generation (or legacy gen 0) is fenced.
	for _, gen := range []int64{0, 1} {
		if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-stale-"+string(rune('0'+gen)), gen, now); committed || !errors.Is(err, store.ErrPairingFenced) {
			t.Fatalf("stale key gen %d = committed=%v err=%v, want ErrPairingFenced", gen, committed, err)
		}
	}
	// A replay of an older clear (gen 1) must not lower the fence below 2.
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 1); err != nil {
		t.Fatalf("older clear replay: %v", err)
	}
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-stale-after-replay", 1, now); committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("stale key gen 1 after older clear replay = committed=%v err=%v, want ErrPairingFenced", committed, err)
	}
	// The rotated key generation 2 commits cleanly.
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-gen-2", 2, now); err != nil || !committed {
		t.Fatalf("rotated key gen 2 = committed=%v err=%v, want committed", committed, err)
	}
	// A fence recorded for workspace A must not affect another workspace that
	// later enrolls a Host with the same host_id/device_id.
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace-other", "host-other", device, 5); err != nil {
		t.Fatalf("record other workspace fence: %v", err)
	}
	enrollCloudHost(t, s, "workspace-b", "host-other", "1", "enroll-other-ws", now)
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, "workspace-b", "host-other", device, "1", "claim-other-ws", 1, now); err != nil || !committed {
		t.Fatalf("other workspace gen 1 = committed=%v err=%v, want committed", committed, err)
	}
}
