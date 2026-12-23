package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// commitCloudPairingAttempt runs one Cloud pairing COMMIT with a fresh
// invitation and claim. Callers use it to observe whether a fence refuses the
// pairing intent without needing to confirm the resulting grant.
func commitCloudPairingAttempt(t *testing.T, s *store.Store, workspace, hostID, deviceID, revision, claimID string, now time.Time) (bool, error) {
	t.Helper()
	return commitCloudPairingAttemptWithKeyGeneration(t, s, workspace, hostID, deviceID, revision, claimID, 0, now)
}

func commitCloudPairingAttemptWithKeyGeneration(t *testing.T, s *store.Store, workspace, hostID, deviceID, revision, claimID string, keyGeneration int64, now time.Time) (bool, error) {
	t.Helper()
	ctx := context.Background()
	digest := sha256.Sum256([]byte(claimID))
	hash := append([]byte{store.CloudPairingHashTag}, digest[:]...)
	if err := s.CreatePairingToken(ctx, hash, hostID, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := fixturePairingOperation(t, s, hash, hostID, deviceID, claimID, now, nil)
	op.CloudWorkspaceID, op.CloudEnrollmentRevision = workspace, revision
	op.CloudDeviceKeyGeneration = keyGeneration
	op.CloudAuthorizationExpiry = now.Add(time.Hour)
	return s.CommitPairing(ctx, hash, hostID, deviceID, fixtureKeyPin(3), bytes.Repeat([]byte{8}, 32), now, notice, &op)
}

func grantSnapshotsFor(snapshots []store.CloudDeviceGrantSnapshot, hostID, deviceID string) []store.CloudDeviceGrantSnapshot {
	out := make([]store.CloudDeviceGrantSnapshot, 0)
	for _, snapshot := range snapshots {
		if snapshot.HostID == hostID && snapshot.DeviceID == deviceID {
			out = append(out, snapshot)
		}
	}
	return out
}

// A foreign generation-0 tombstone recorded while a Host is evicted fences the
// old grant row after the Host re-enrolls with the same revision: admission,
// status, snapshots, Client projection and pairing all agree.
func TestForeignTombstoneFencesReenrolledHostsOldGrantAndPairing(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-a", now)
	confirmCloudGrant(t, s, workspace, host, device, revision, "claim-a", now)

	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	if err := s.RecordForeignDeviceRevocation(ctx, host, device, now); err != nil {
		t.Fatal(err)
	}
	enrollCloudHost(t, s, workspace, host, revision, "enroll-b", now)

	grant, err := s.AdmissionGrantFor(ctx, host, device)
	if err != nil {
		t.Fatalf("admission grant error = %v", err)
	}
	if grant.Active {
		t.Fatalf("foreign tombstone did not fence the re-enrolled Host's old grant: %+v", grant)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("HasActiveGrant = %v, err=%v, want false", active, err)
	}
	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "revoked" {
		t.Fatalf("CloudDeviceGrantStatus = %q, err=%v, want revoked", state, err)
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found := grantSnapshotsFor(snapshots, host, device)
	if len(found) != 1 || found[0].State != "revoked" || found[0].Confirmed {
		t.Fatalf("snapshots for tombstoned grant = %+v, want one revoked unconfirmed row", found)
	}
	if ids, err := s.HostClientIDs(ctx, workspace, host, revision); err != nil || len(ids) != 0 {
		t.Fatalf("HostClientIDs = %v, err=%v, want empty", ids, err)
	}
	if hosts, err := s.ListAuthorizedHosts(ctx, device); err != nil || len(hosts) != 0 {
		t.Fatalf("ListAuthorizedHosts = %v, err=%v, want empty", hosts, err)
	}
	if _, err := s.ActiveDeviceByAuthHash(ctx, bytes.Repeat([]byte{8}, 32)); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("tombstoned grant still authorized the Device credential: %v", err)
	}
	if granted, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-b", now); granted || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("pairing commit after foreign tombstone = %v, err=%v, want ErrPairingFenced", granted, err)
	}
}

// A generation-0 tombstone fences a brand-new Cloud pairing even when no old
// grant row exists, and only the revoked Device is refused.
func TestForeignTombstoneRefusesNewCloudPairingWithoutOldGrant(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "2"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-a", now)
	if err := s.RecordForeignDeviceRevocation(ctx, host, device, now); err != nil {
		t.Fatal(err)
	}

	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "revoked" {
		t.Fatalf("CloudDeviceGrantStatus = %q, err=%v, want revoked", state, err)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("HasActiveGrant = %v, err=%v, want false", active, err)
	}
	if _, err := s.AdmissionGrantFor(ctx, host, device); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("AdmissionGrantFor for a tombstoned pair = %v, want ErrNotFound", err)
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found := grantSnapshotsFor(snapshots, host, device)
	if len(found) != 1 || found[0].State != "revoked" || found[0].Confirmed {
		t.Fatalf("snapshots for new tombstone = %+v, want one revoked unconfirmed row", found)
	}
	committed, err := commitCloudPairingAttempt(t, s, workspace, host, device, revision, "claim-tombstone", now)
	if committed || !errors.Is(err, store.ErrPairingFenced) {
		t.Fatalf("new pairing commit = %v, err=%v, want ErrPairingFenced", committed, err)
	}
	if _, err := s.AdmissionGrantFor(ctx, host, device); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("refused pairing created a grant: %v", err)
	}

	// The tombstone is Device-scoped: another Device can still pair normally.
	other := "device-other"
	if committed, err := commitCloudPairingAttempt(t, s, workspace, host, other, revision, "claim-other", now); err != nil || !committed {
		t.Fatalf("normal sibling pairing = %v, err=%v, want committed", committed, err)
	}
}

// An old nonzero-generation tombstone fences only its own generation and must
// not block a newer enrollment revision or its pairing.
func TestOldNonzeroGenerationTombstoneDoesNotFenceNewerEnrollment(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host", "device"
	enrollCloudHost(t, s, workspace, host, "1", "enroll-v1", now)
	if frozen, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil || frozen.EnrollmentGeneration != 1 {
		t.Fatalf("BeginCloudDeviceRevocation = %+v, err=%v", frozen, err)
	}
	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, "2", "enroll-v2", now)

	if _, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); !errors.Is(err, store.ErrCloudGrantMissing) {
		t.Fatalf("old-generation tombstone produced a status for the new enrollment: %v", err)
	}
	confirmCloudGrant(t, s, workspace, host, device, "2", "claim-v2", now)
	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "ready" {
		t.Fatalf("new enrollment status = %q, err=%v, want ready", state, err)
	}
	grant, err := s.AdmissionGrantFor(ctx, host, device)
	if err != nil || !grant.Active {
		t.Fatalf("new enrollment grant = %+v, err=%v, want active", grant, err)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || !active {
		t.Fatalf("HasActiveGrant = %v, err=%v, want true", active, err)
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found := grantSnapshotsFor(snapshots, host, device)
	if len(found) != 1 || found[0].State != "ready" || !found[0].Confirmed {
		t.Fatalf("snapshots for newer enrollment = %+v, want one ready confirmed row", found)
	}
}

// Normal Cloud pairing keeps working without any tombstone and reports the same
// grant state through snapshots and status.
func TestNormalCloudPairingWithoutTombstone(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-normal", now)
	confirmCloudGrant(t, s, workspace, host, device, revision, "claim-normal", now)

	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "ready" {
		t.Fatalf("CloudDeviceGrantStatus = %q, err=%v, want ready", state, err)
	}
	grant, err := s.AdmissionGrantFor(ctx, host, device)
	if err != nil || !grant.Active {
		t.Fatalf("AdmissionGrantFor = %+v, err=%v, want active", grant, err)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || !active {
		t.Fatalf("HasActiveGrant = %v, err=%v, want true", active, err)
	}
	if ids, err := s.HostClientIDs(ctx, workspace, host, revision); err != nil || len(ids) != 1 || ids[0] != device {
		t.Fatalf("HostClientIDs = %v, err=%v, want [%s]", ids, err, device)
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found := grantSnapshotsFor(snapshots, host, device)
	if len(found) != 1 || found[0].State != "ready" || !found[0].Confirmed {
		t.Fatalf("snapshots = %+v, want one ready confirmed row", found)
	}
}

// A foreign tombstone must also make an in-flight management pairing status
// terminal, rather than leaving Central polling a claim that can never commit.
func TestForeignTombstoneMakesSessionPairingStatusTerminal(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	const workspace, host, device, revision = "workspace", "host", "device", "1"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-status", now)
	session := store.DeviceSession{
		ID: "session-status", WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256([]byte("claim-status"))
	hash := append([]byte{store.CloudPairingHashTag}, digest[:]...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	deviceGeneration, err := s.DeviceGeneration(ctx, device)
	if err != nil {
		t.Fatal(err)
	}
	hostGeneration, err := s.HostGeneration(ctx, host, device)
	if err != nil {
		t.Fatal(err)
	}
	op := store.PairingOperation{
		ClaimID: "claim-status", TokenHash: hash, HostID: host, DeviceID: device,
		HelloHash: bytes.Repeat([]byte{1}, 32), HelloResponse: []byte("hello"),
		ExpiresAt: now.Add(time.Minute), DeviceGeneration: deviceGeneration, HostGeneration: hostGeneration,
		CloudSessionID: session.ID, CloudWorkspaceID: workspace, CloudEnrollmentRevision: revision,
		CloudAuthorizationExpiry: now.Add(time.Hour),
	}
	if err := s.SavePairingOperation(ctx, op); err != nil {
		t.Fatal(err)
	}
	if state, err := s.DeviceSessionPairingStatus(ctx, session, host, op.ClaimID); err != nil || state != "pending" {
		t.Fatalf("session pairing status before tombstone = %q, err=%v, want pending", state, err)
	}
	if err := s.RecordForeignDeviceRevocation(ctx, host, device, now); err != nil {
		t.Fatal(err)
	}
	if state, err := s.DeviceSessionPairingStatus(ctx, session, host, op.ClaimID); err != nil || state != "terminal" {
		t.Fatalf("session pairing status after foreign tombstone = %q, err=%v, want terminal", state, err)
	}
}

// A foreign tombstone arriving for a newly paired generation fences that new
// grant as well, not only grant rows left over from an older enrollment.
func TestForeignTombstoneFencesNewGenerationGrant(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host", "device", "2"
	enrollCloudHost(t, s, workspace, host, revision, "enroll-new", now)
	confirmCloudGrant(t, s, workspace, host, device, revision, "claim-new", now)
	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "ready" {
		t.Fatalf("status before tombstone = %q, err=%v, want ready", state, err)
	}
	if err := s.RecordForeignDeviceRevocation(ctx, host, device, now.Add(time.Second)); err != nil {
		t.Fatal(err)
	}

	grant, err := s.AdmissionGrantFor(ctx, host, device)
	if err != nil {
		t.Fatalf("admission grant error = %v", err)
	}
	if grant.Active {
		t.Fatalf("foreign tombstone did not fence the new generation grant: %+v", grant)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("HasActiveGrant = %v, err=%v, want false", active, err)
	}
	if state, err := s.CloudDeviceGrantStatus(ctx, workspace, host, device); err != nil || state != "revoked" {
		t.Fatalf("status after tombstone = %q, err=%v, want revoked", state, err)
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatal(err)
	}
	found := grantSnapshotsFor(snapshots, host, device)
	if len(found) != 1 || found[0].State != "revoked" || found[0].Confirmed {
		t.Fatalf("snapshots after tombstone = %+v, want one revoked unconfirmed row", found)
	}
	if ids, err := s.HostClientIDs(ctx, workspace, host, revision); err != nil || len(ids) != 0 {
		t.Fatalf("HostClientIDs = %v, err=%v, want empty", ids, err)
	}
}
