package store_test

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestDeviceKeyFenceSurvivesMultipleRotationsAndRepeatedClears pins the
// monotonic rotation-fence contract across repeated client-key rotations: every
// older key generation stays fenced, repeating the clear of an older generation
// cannot lower the fence, and only the current generation can re-pair. (Actual
// revocation-log replay behavior is covered by external/rotation_replay_test.go.)
func TestDeviceKeyFenceSurvivesMultipleRotationsAndRepeatedClears(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-multi", now)

	// Rotation 1 clears at generation 2, rotation 2 at generation 3.
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("rotation 1 clear: %v", err)
	}
	for _, generation := range []int64{3, 1, 2} { // out-of-order repeated clears included
		if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, generation); err != nil {
			t.Fatalf("clear at generation %d: %v", generation, err)
		}
	}
	for _, generation := range []int64{0, 1, 2} {
		if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision,
			"claim-fenced-"+string(rune('0'+generation)), generation, now); committed || !errors.Is(err, store.ErrPairingFenced) {
			t.Fatalf("key generation %d after two rotations = committed=%v err=%v, want ErrPairingFenced", generation, committed, err)
		}
	}
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "claim-gen-3", 3, now); err != nil || !committed {
		t.Fatalf("current key generation 3 = committed=%v err=%v, want committed", committed, err)
	}
}

// TestDeviceKeyFenceSurvivesEvictionAndReenrollment proves the fence is not
// reset when the Host moves away and comes back to this node: a stale
// pre-rotation pairing stays fenced while the current generation re-pairs.
func TestDeviceKeyFenceSurvivesEvictionAndReenrollment(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-move", now)
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatalf("rotation clear: %v", err)
	}
	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d err=%v", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, revision, "enroll-move-back", now)
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "stale-after-move", 1, now); committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("stale generation after re-enrollment = committed=%v err=%v, want ErrPairingFenced", committed, err)
	}
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, device, revision, "current-after-move", 2, now); err != nil || !committed {
		t.Fatalf("current generation after re-enrollment = committed=%v err=%v, want committed", committed, err)
	}
}

// TestDeviceKeyFenceDoesNotAffectANewClientIdentity proves the fence is scoped
// to the installation the rotation cleared: a different Device identity pairing
// the same Host in the same workspace is not fenced by another Device's
// generation counter.
func TestDeviceKeyFenceDoesNotAffectANewClientIdentity(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, revision = "workspace", "host", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-identity", now)
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, "rotated-device", 4); err != nil {
		t.Fatalf("rotation clear: %v", err)
	}
	// Positive control: the rotated installation itself is fenced at an older
	// generation, so the new-identity assertion below proves fence scoping
	// rather than an absent fence.
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, "rotated-device", revision, "rotated-stale-claim", 3, now); committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("stale generation for the rotated installation = committed=%v err=%v, want ErrPairingFenced", committed, err)
	}
	// A fresh installation (new client id) starts its own generation counter.
	if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, "new-installation", revision, "new-installation-claim", 1, now); err != nil || !committed {
		t.Fatalf("new client identity = committed=%v err=%v, want committed", committed, err)
	}
}

// TestDeviceKeyFenceMissingGenerationIsRejectedFailClosed pins that a
// device_cleared entry without a positive key generation (minRevision <= 0) is
// rejected fail-closed so the tombstone is never cleared without recording a
// generation fence.
func TestDeviceKeyFenceMissingGenerationDocumentsTheGenerationlessEntryPolicy(t *testing.T) {
	const workspace, host, revision = "workspace", "host", "1"
	now := time.Now().UTC()

	t.Run("generation-less clear is rejected fail-closed", func(t *testing.T) {
		s, _ := storetest.NewSQLite(t)
		ctx := context.Background()
		enrollCloudHost(t, s, workspace, host, revision, "enroll-malformed", now)
		if _, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, "device-malformed", now); err != nil {
			t.Fatalf("record revocation fence: %v", err)
		}
		if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, "device-malformed", 0); err == nil {
			t.Fatal("generation-less clear succeeded, want fail-closed error")
		}
		// The tombstone remains installed, so the stale pre-rotation generation
		// cannot pair.
		if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, "device-malformed", revision, "malformed-clear-pairing", 1, now); committed || !errors.Is(err, store.ErrPairingFenced) {
			t.Fatalf("pairing after rejected generation-less clear = committed=%v err=%v, want ErrPairingFenced", committed, err)
		}
	})

	t.Run("well-formed clear fences older generations", func(t *testing.T) {
		s, _ := storetest.NewSQLite(t)
		ctx := context.Background()
		enrollCloudHost(t, s, workspace, host, revision, "enroll-valid", now)
		if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, "device-valid", 2); err != nil {
			t.Fatalf("well-formed clear: %v", err)
		}
		if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, "device-valid", revision, "stale-after-valid-clear", 1, now); committed || !errors.Is(err, store.ErrPairingFenced) {
			t.Fatalf("stale generation after a well-formed clear = committed=%v err=%v, want ErrPairingFenced", committed, err)
		}
		if committed, err := commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, host, "device-valid", revision, "current-after-valid-clear", 2, now); err != nil || !committed {
			t.Fatalf("current generation after a well-formed clear = committed=%v err=%v, want committed", committed, err)
		}
	})
}
