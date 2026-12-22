package store_test

import (
	"bytes"
	"context"
	"errors"
	"reflect"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestRevocationFenceWinsOverLaterPermits proves the local fence is durable:
// once a session is revoked, a newer signed permit for it cannot re-admit the
// session, and the cursor records the applied page.
func TestRevocationFenceWinsOverLaterPermits(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	permission := store.DeviceSession{
		ID: "session-a", WorkspaceID: "workspace", RegionID: "region", DeviceID: "device",
		KeyFingerprint: "key", AuthorityRevision: "revision",
		CredentialHash: bytes.Repeat([]byte{1}, 32), ProofPublicKey: bytes.Repeat([]byte{2}, 32),
		Revision: 3, ExpiresAt: now.Add(time.Minute),
	}
	if err := s.AdmitDeviceSession(ctx, permission, now); err != nil {
		t.Fatal(err)
	}
	if _, err := s.ActiveDeviceSession(ctx, "session-a", now); err != nil {
		t.Fatal(err)
	}

	seq, syncedAt, err := s.RevocationCursor(ctx)
	if err != nil || seq != 0 || syncedAt.UnixMilli() != 0 {
		t.Fatalf("initial cursor = %d at %v, %v", seq, syncedAt, err)
	}
	if err := s.FenceRevocations(ctx, []store.RevocationEntry{
		{Seq: 7, Kind: "session_revoked", TargetID: "session-a", MinRevision: 4},
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := s.ActiveDeviceSession(ctx, "session-a", now); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("revoked session stayed active: %v", err)
	}
	newer := permission
	newer.Revision = 5
	newer.CredentialHash = bytes.Repeat([]byte{3}, 32)
	if err := s.AdmitDeviceSession(ctx, newer, now); !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("revoked session was re-admitted: %v", err)
	}

	at := now.Add(2 * time.Second)
	if err := s.AdvanceRevocationCursor(ctx, 7, at); err != nil {
		t.Fatal(err)
	}
	seq, syncedAt, err = s.RevocationCursor(ctx)
	if err != nil || seq != 7 || !syncedAt.Equal(at) {
		t.Fatalf("cursor = %d at %v, %v", seq, syncedAt, err)
	}
	// The cursor only moves forward.
	if err := s.AdvanceRevocationCursor(ctx, 3, at.Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	if seq, _, _ := s.RevocationCursor(ctx); seq != 7 {
		t.Fatalf("cursor rewound to %d", seq)
	}
	if err := s.FenceRevocations(ctx, []store.RevocationEntry{
		{Seq: 8, Kind: "device_revoked", TargetID: "device"},
	}); err == nil {
		t.Fatal("an unsupported revocation kind was applied")
	}
}

// The applied-command ledger persists command sequences, returns only entries
// inside the requested overlap floor, and prunes older entries on read.
func TestAppliedCommandSequenceLedgerPersistsAndPrunes(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	if got, err := s.AppliedCommandSequences(ctx, 0); err != nil || len(got) != 0 {
		t.Fatalf("empty ledger = %v err=%v", got, err)
	}
	for _, seq := range []int64{1, 3, 1} {
		if err := s.MarkCommandSequence(ctx, seq); err != nil {
			t.Fatalf("mark %d: %v", seq, err)
		}
	}
	got, err := s.AppliedCommandSequences(ctx, 2)
	if err != nil {
		t.Fatalf("load with floor 2: %v", err)
	}
	if want := []int64{3}; !reflect.DeepEqual(got, want) {
		t.Fatalf("ledger at floor 2 = %v, want %v", got, want)
	}
	// Sequence 1 was below the floor and is gone; 3 was retained.
	got, err = s.AppliedCommandSequences(ctx, 0)
	if err != nil {
		t.Fatalf("load after prune: %v", err)
	}
	if want := []int64{3}; !reflect.DeepEqual(got, want) {
		t.Fatalf("ledger after prune = %v, want %v", got, want)
	}
	if err := s.MarkCommandSequence(ctx, 4); err != nil {
		t.Fatalf("mark 4: %v", err)
	}
	got, err = s.AppliedCommandSequences(ctx, 0)
	if err != nil || !reflect.DeepEqual(got, []int64{3, 4}) {
		t.Fatalf("ledger after append = %v err=%v, want [3 4]", got, err)
	}
	// Raising the overlap floor prunes every older entry.
	if got, err := s.AppliedCommandSequences(ctx, 10); err != nil || len(got) != 0 {
		t.Fatalf("ledger at floor 10 = %v err=%v, want empty", got, err)
	}
	if got, err := s.AppliedCommandSequences(ctx, 0); err != nil || len(got) != 0 {
		t.Fatalf("ledger after full prune = %v err=%v, want empty", got, err)
	}
}

// TestAdmissionRejectsExpiredOrUnboundPermits covers the checks that keep a
// locally verified permit from becoming a long-lived credential.
func TestAdmissionRejectsExpiredOrUnboundPermits(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	base := store.DeviceSession{
		ID: "session-a", WorkspaceID: "workspace", RegionID: "region", DeviceID: "device",
		KeyFingerprint: "key", AuthorityRevision: "revision",
		CredentialHash: bytes.Repeat([]byte{1}, 32), Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	expired := base
	expired.ExpiresAt = now.Add(-time.Second)
	if err := s.AdmitDeviceSession(ctx, expired, now); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("expired permit = %v", err)
	}
	short := base
	short.CredentialHash = []byte{1}
	if err := s.AdmitDeviceSession(ctx, short, now); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("short credential digest = %v", err)
	}
	foreign := base
	foreign.DeviceID = "other-device"
	if err := s.AdmitDeviceSession(ctx, base, now); err != nil {
		t.Fatal(err)
	}
	if err := s.AdmitDeviceSession(ctx, foreign, now); !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("permit bound to another Device changed the row: %v", err)
	}
}

// TestRevocationCursorProgressAndFreshnessInvalidation proves a partial drain
// and a compaction gap keep the durable freshness marker cleared without
// rewinding cursor progress, while a complete advance restores freshness.
func TestRevocationCursorProgressAndFreshnessInvalidation(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)

	if err := s.AdvanceRevocationCursor(ctx, 5, now); err != nil {
		t.Fatal(err)
	}
	if seq, syncedAt, err := s.RevocationCursor(ctx); err != nil || seq != 5 || !syncedAt.Equal(now) {
		t.Fatalf("complete cursor = %d at %v, %v", seq, syncedAt, err)
	}

	// Partial-drain progress moves the cursor forward and clears freshness.
	if err := s.AdvanceRevocationCursorProgress(ctx, 9); err != nil {
		t.Fatal(err)
	}
	if seq, syncedAt, err := s.RevocationCursor(ctx); err != nil || seq != 9 || syncedAt.UnixMilli() > 0 {
		t.Fatalf("after progress: cursor = %d at %v, %v", seq, syncedAt, err)
	}
	// Progress never rewinds the durable cursor.
	if err := s.AdvanceRevocationCursorProgress(ctx, 3); err != nil {
		t.Fatal(err)
	}
	if seq, _, _ := s.RevocationCursor(ctx); seq != 9 {
		t.Fatalf("progress rewound cursor to %d", seq)
	}

	// Completing the drain restores a fresh cursor.
	if err := s.AdvanceRevocationCursor(ctx, 9, now); err != nil {
		t.Fatal(err)
	}
	if _, syncedAt, err := s.RevocationCursor(ctx); err != nil || !syncedAt.Equal(now) {
		t.Fatalf("complete advance did not restore freshness: %v, %v", syncedAt, err)
	}

	// A compaction gap clears freshness without touching the cursor.
	if err := s.InvalidateRevocationFreshness(ctx); err != nil {
		t.Fatal(err)
	}
	if seq, syncedAt, err := s.RevocationCursor(ctx); err != nil || seq != 9 || syncedAt.UnixMilli() > 0 {
		t.Fatalf("after invalidation: cursor = %d at %v, %v", seq, syncedAt, err)
	}
}
