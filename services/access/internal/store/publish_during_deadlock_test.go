package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestPublishDuringDeviceSessionDoesNotDeadlockOnSingleConnSQLite proves that
// PublishDuringDeviceSession releases its SQLite transaction before invoking
// the publish callback. Because SQLite is pinned to SetMaxOpenConns(1), holding
// a transaction across network publish I/O freezes every other store call on
// the node and self-deadlocks if publish triggers a store read.
func TestPublishDuringDeviceSessionDoesNotDeadlockOnSingleConnSQLite(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	const workspace, host, device, revision, authority = "workspace", "host-deadlock", "device-deadlock", "1", "authority"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-deadlock", now)

	digest := sha256.Sum256([]byte("deadlock test session"))
	session := store.DeviceSession{
		ID: "session-deadlock", WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: fixtureKeyPin(4), AuthorityRevision: authority,
		CredentialHash: digest[:], Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	scoped := store.WithDeviceSessionAuthority(ctx, authority)
	req := store.Request{
		RequestID: "req-deadlock", HostID: host, DeviceID: device,
		DeviceSessionID: session.ID, CommandID: "cmd-deadlock",
		PayloadDigest: digest[:], Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		Status: whalereinv1.OnlineStatus_received, ProtocolVersion: 1,
		ExpiresAt: now.Add(time.Minute),
		Stamp:     &store.GrantStamp{GrantGeneration: 1, RevocationGeneration: 1, DeviceRevocationGeneration: 1, EnrollmentGeneration: 1, ResultLimitBytes: 16 << 20},
	}
	if _, err := s.CreateRequest(scoped, req); err != nil {
		t.Fatal(err)
	}

	err := s.PublishDuringDeviceSession(scoped, req.RequestID, func() error {
		done := make(chan error, 1)
		go func() {
			shortCtx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
			defer cancel()
			_, readErr := s.GetRequest(shortCtx, req.RequestID)
			done <- readErr
		}()
		return <-done
	})
	if err != nil {
		t.Fatalf("PublishDuringDeviceSession deadlocked/failed concurrent store read during publish: %v", err)
	}
}

// TestPublishDuringPairingEvidenceDoesNotDeadlockOnSingleConnSQLite proves the
// same invariant for the pairing evidence outbox fence.
func TestPublishDuringPairingEvidenceDoesNotDeadlockOnSingleConnSQLite(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	const workspace, host, device, revision, authority = "workspace", "host-pe-deadlock", "device-pe-deadlock", "1", "authority"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-pe-deadlock", now)

	digest := sha256.Sum256([]byte("deadlock pe session"))
	session := store.DeviceSession{
		ID: "session-pe-deadlock", WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: fixtureKeyPin(3), AuthorityRevision: authority,
		CredentialHash: digest[:], Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{7}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, revision, "claim-pe-deadlock", session.ID, authority, now)
	scoped := store.WithDeviceSessionAuthority(ctx, authority)
	if _, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{8}, 32), now, notice, &op); err != nil {
		t.Fatal(err)
	}

	err := s.PublishDuringPairingEvidence(scoped, notice.RequestId, func() error {
		done := make(chan error, 1)
		go func() {
			shortCtx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
			defer cancel()
			_, readErr := s.PairingEvidence(shortCtx, notice.RequestId)
			done <- readErr
		}()
		return <-done
	})
	if err != nil {
		t.Fatalf("PublishDuringPairingEvidence deadlocked/failed concurrent store read during publish: %v", err)
	}
}
