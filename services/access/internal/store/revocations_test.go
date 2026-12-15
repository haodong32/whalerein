package store_test

import (
	"bytes"
	"context"
	"errors"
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
