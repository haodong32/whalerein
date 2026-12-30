package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"google.golang.org/protobuf/proto"
)

const generationFenceAuthority = "authority"

func admitGenerationFenceSession(t *testing.T, s *store.Store, ctx context.Context, workspace, device, id string, now time.Time) store.DeviceSession {
	t.Helper()
	digest := sha256.Sum256([]byte(id))
	session := store.DeviceSession{
		ID: id, WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: fixtureKeyPin(3), AuthorityRevision: generationFenceAuthority,
		CredentialHash: digest[:], Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatalf("admit session %s: %v", id, err)
	}
	return session
}

// confirmSessionCloudPairing commits and Host-confirms one session-bound Cloud
// pairing for the exact enrollment revision. It returns the claim id and
// evidence request id of the confirmed pairing.
func confirmSessionCloudPairing(t *testing.T, s *store.Store, ctx context.Context, workspace, host, device, revision, claimID, sessionID, seed string, now time.Time) (string, string) {
	t.Helper()
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{seed[0]}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, revision, claimID, sessionID, generationFenceAuthority, now)
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	if committed, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{8}, 32), now, notice, &op); err != nil || !committed {
		t.Fatalf("commit %s = %v, err=%v", claimID, committed, err)
	}
	body, err := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: device})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.ApplyHostResult(scoped, store.HostResultUpdate{
		RequestID: notice.RequestId, HostID: host, DeviceID: device,
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: now,
	}); err != nil {
		t.Fatalf("apply result %s: %v", claimID, err)
	}
	if confirmed, err := s.ConfirmPairingHost(scoped, op.ClaimID, host, device, notice.RequestId, "", now); err != nil || !confirmed {
		t.Fatalf("confirm %s = %v, err=%v", claimID, confirmed, err)
	}
	return op.ClaimID, notice.RequestId
}

// Evicting a managed Host must fence its old enrollment generation's grants
// everywhere an authorization or a grant report is derived. The authority view
// already refuses a grant whose generation is not the current ready one; the
// control-plane snapshot and status queries must agree, because Cloud scopes
// its device list and device status to the enrollment revision the node
// reports (Cloud nodestate.go: "a superseded generation's grant is absent";
// TestDeviceStatusIgnoresASupersededGrantRevision).
func TestEvictionGenerationFenceCoversSnapshotAndStatus(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host-evicted", "device", "1"

	enrollCloudHost(t, s, workspace, host, revision, "enroll-a", now)
	confirmCloudGrant(t, s, workspace, host, device, revision, "claim-a", now)
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || !active {
		t.Fatalf("initial grant active = %v, err=%v, want true", active, err)
	}

	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v, want 1", evicted, err)
	}
	// While evicted, no authority path may admit the old grant.
	if grant, err := s.AdmissionGrantFor(ctx, host, device); err != nil || grant.Active {
		t.Fatalf("evicted admission grant = %+v, err=%v, want inactive", grant, err)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("evicted HasActiveGrant = %v, err=%v, want false", active, err)
	}
	if hosts, err := s.ListAuthorizedHostsPage(ctx, device, 10, 0); err != nil || len(hosts) != 0 {
		t.Fatalf("evicted authorized hosts = %+v, err=%v, want empty", hosts, err)
	}
	if _, err := s.ActiveDeviceByAuthHash(ctx, bytes.Repeat([]byte{8}, 32)); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("evicted device credential usable: err=%v, want ErrNotFound", err)
	}

	// Re-enroll the same Host id under a strictly higher revision. The old
	// generation's grant is durable but must not authorize or report as current.
	enrollCloudHost(t, s, workspace, host, "2", "enroll-b", now.Add(time.Second))

	if grant, err := s.AdmissionGrantFor(ctx, host, device); err != nil || grant.Active || grant.EnrollmentGeneration != 1 {
		t.Fatalf("re-enrolled admission grant = %+v, err=%v, want inactive generation 1", grant, err)
	}
	if active, err := s.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("re-enrolled HasActiveGrant = %v, err=%v, want false", active, err)
	}
	if hosts, err := s.ListAuthorizedHostsPage(ctx, device, 10, 0); err != nil || len(hosts) != 0 {
		t.Fatalf("re-enrolled authorized hosts = %+v, err=%v, want empty", hosts, err)
	}
	if _, err := s.ActiveDeviceByAuthHash(ctx, bytes.Repeat([]byte{8}, 32)); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("re-enrolled device credential usable: err=%v, want ErrNotFound", err)
	}
	if ids, err := s.HostClientIDs(ctx, workspace, host, "2"); err != nil || len(ids) != 0 {
		t.Fatalf("HostClientIDs(rev 2) = %v, err=%v, want empty", ids, err)
	}

	// The control-plane snapshot and status must agree with the authority view:
	// a superseded generation's grant may not be reported ready/confirmed under
	// the new enrollment revision.
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatalf("list grant snapshots: %v", err)
	}
	for _, snapshot := range grantSnapshotsFor(snapshots, host, device) {
		if snapshot.State == "ready" || snapshot.Confirmed {
			t.Fatalf("superseded grant reported to Cloud as ready/confirmed: %+v", snapshot)
		}
	}
	state, statusErr := s.CloudDeviceGrantStatus(ctx, workspace, host, device)
	if statusErr == nil && state == "ready" {
		t.Fatalf("superseded grant status = %q, want absent or non-ready", state)
	}
	if statusErr != nil && !errors.Is(statusErr, store.ErrCloudGrantMissing) {
		t.Fatalf("superseded grant status error = %v, want ErrCloudGrantMissing or non-ready state", statusErr)
	}
}

// Positive control: a same-generation re-enrollment (the Host migrated away
// and returned without a new revision) keeps the grant bound to that
// generation, so authority and reporting still agree on ready.
func TestSameGenerationReenrollmentKeepsGrantActive(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device, revision = "workspace", "host-returned", "device", "1"

	enrollCloudHost(t, s, workspace, host, revision, "enroll-a", now)
	confirmCloudGrant(t, s, workspace, host, device, revision, "claim-a", now)
	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v, want 1", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, revision, "enroll-return", now.Add(time.Second))

	if grant, err := s.AdmissionGrantFor(ctx, host, device); err != nil || !grant.Active || grant.EnrollmentGeneration != 1 {
		t.Fatalf("returned admission grant = %+v, err=%v, want active generation 1", grant, err)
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
		t.Fatalf("returned grant snapshot = %+v, want one ready confirmed row", found)
	}
}

// After a Host is evicted and re-enrolled under a strictly higher revision,
// the old generation's grant is inactive but still stored. A new Cloud pairing
// for the same Device and session must be allowed to replace it; otherwise the
// Device is reported ready by the snapshot yet cannot establish a current
// generation grant.
func TestSupersededGenerationGrantDoesNotBlockRepairPairing(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-repair", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-a", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-repair", now)
	confirmSessionCloudPairing(t, s, ctx, workspace, host, device, "1", "claim-a", session.ID, "\x05", now)

	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, "2", "enroll-b", now.Add(time.Second))

	// The Device still presents a valid App session and a fresh Cloud
	// authorization for the new enrollment revision.
	hash2 := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{6}, 32)...)
	if err := s.CreatePairingToken(ctx, hash2, host, now.Add(time.Hour), now.Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	op2, notice2 := boundCloudOperation(t, s, hash2, workspace, host, device, "2", "claim-b", session.ID, generationFenceAuthority, now.Add(time.Second))
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	committed, err := s.CommitPairing(scoped, hash2, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{9}, 32), now.Add(time.Second), notice2, &op2)
	if err != nil || !committed {
		t.Fatalf("repair pairing for new revision = committed=%v err=%v, want committed", committed, err)
	}
}

// A repair pairing after eviction and higher-revision re-enrollment may rotate
// the installation's Device key. The superseded generation's unrevoked grant is
// no longer live authority, so it must not pin the Device ID to the old
// public-key fingerprint and reject the rotated key.
func TestSupersededGenerationGrantDoesNotBlockRepairPairingWithARotatedDeviceKey(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-repair-rotated", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-a", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-repair-old", now)
	confirmSessionCloudPairing(t, s, ctx, workspace, host, device, "1", "claim-a", session.ID, "\x05", now)
	original, err := s.DeviceByID(ctx, device)
	if err != nil || original.PublicKeyFingerprint != fixtureKeyPin(3) {
		t.Fatalf("initial device fingerprint = %q err=%v, want fixture key 3", original.PublicKeyFingerprint, err)
	}

	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, "2", "enroll-b", now.Add(time.Second))

	rotatedDigest := sha256.Sum256([]byte("session-repair-rotated"))
	rotated := store.DeviceSession{
		ID: "session-repair-rotated", WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: fixtureKeyPin(4), AuthorityRevision: generationFenceAuthority,
		CredentialHash: rotatedDigest[:], Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := s.AdmitDeviceSession(ctx, rotated, now.Add(time.Second)); err != nil {
		t.Fatalf("admit rotated session: %v", err)
	}
	hash2 := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{6}, 32)...)
	if err := s.CreatePairingToken(ctx, hash2, host, now.Add(time.Hour), now.Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	op2, notice2 := boundCloudOperationWithKey(t, s, hash2, workspace, host, device, "2", "claim-b", rotated.ID, generationFenceAuthority, 4, now.Add(time.Second))
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	committed, err := s.CommitPairing(scoped, hash2, host, device, fixtureKeyPin(4), bytes.Repeat([]byte{9}, 32), now.Add(time.Second), notice2, &op2)
	if err != nil || !committed {
		t.Fatalf("rotated-key repair pairing = committed=%v err=%v, want committed", committed, err)
	}
	replaced, err := s.DeviceByID(ctx, device)
	if err != nil || replaced.PublicKeyFingerprint != fixtureKeyPin(4) {
		t.Fatalf("rotated device fingerprint = %q err=%v, want fixture key 4", replaced.PublicKeyFingerprint, err)
	}
	if confirmed, err := s.ConfirmPairingHost(scoped, op2.ClaimID, host, device, notice2.RequestId, "grant_rotated", now.Add(2*time.Second)); err != nil || !confirmed {
		t.Fatalf("confirm rotated pairing = %v err=%v, want confirmed", confirmed, err)
	}
	grant, err := s.AdmissionGrantFor(ctx, host, device)
	if err != nil || !grant.Active || grant.EnrollmentGeneration != 2 {
		t.Fatalf("replacement grant = %+v err=%v, want active generation 2", grant, err)
	}
}

// Positive control for the generation-aware fingerprint guard: an unrevoked
// grant that is still live authority (here standalone generation zero) keeps
// pinning the Device ID to its original public key.
func TestLiveGrantStillPinsTheDeviceKey(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := s.EnsureHost(ctx, "host-pin"); err != nil {
		t.Fatal(err)
	}
	if err := s.CreatePairedDevice(ctx, "host-pin", "device-pin", fixtureKeyPin(3), bytes.Repeat([]byte{8}, 32), now); err != nil {
		t.Fatalf("initial paired device: %v", err)
	}
	if err := s.CreatePairedDevice(ctx, "host-pin", "device-pin", fixtureKeyPin(4), bytes.Repeat([]byte{9}, 32), now); !errors.Is(err, store.ErrConflict) {
		t.Fatalf("live grant allowed device key rebinding: err=%v, want ErrConflict", err)
	}
	device, err := s.DeviceByID(ctx, "device-pin")
	if err != nil || device.PublicKeyFingerprint != fixtureKeyPin(3) {
		t.Fatalf("pinned device fingerprint = %q err=%v, want fixture key 3", device.PublicKeyFingerprint, err)
	}
}

// Positive control for the enrollment-generation branch: a grant bound to the
// current ready enrollment generation still pins the Device key.
func TestLiveEnrollmentGrantStillPinsTheDeviceKey(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace = "workspace"
	enrollCloudHost(t, s, workspace, "host-cloud-pin", "1", "enroll-cloud-pin", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, "device-cloud-pin", "session-cloud-pin", now)
	confirmSessionCloudPairing(t, s, ctx, workspace, "host-cloud-pin", "device-cloud-pin", "1", "claim-cloud-pin", session.ID, "\x0b", now)
	if err := s.CreatePairedDevice(ctx, "host-cloud-pin", "device-cloud-pin", fixtureKeyPin(4), bytes.Repeat([]byte{9}, 32), now); !errors.Is(err, store.ErrConflict) {
		t.Fatalf("current-generation grant allowed device key rebinding: err=%v, want ErrConflict", err)
	}
	if device, err := s.DeviceByID(ctx, "device-cloud-pin"); err != nil || device.PublicKeyFingerprint != fixtureKeyPin(3) {
		t.Fatalf("current-generation pinned fingerprint = %q err=%v, want fixture key 3", device.PublicKeyFingerprint, err)
	}
}

// A pairing outcome from a superseded enrollment generation must not report
// its original grant as active or accept a late Host confirmation after the
// Host re-enrolls under a strictly higher revision. The authority view rejects
// the old grant; pairing recovery and confirmation must agree.
func TestPairingOutcomeFencesSupersededGenerationGrant(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-outcome", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-a", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-outcome", now)
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{5}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, "1", "claim-old", session.ID, generationFenceAuthority, now)
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	if committed, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{8}, 32), now, notice, &op); err != nil || !committed {
		t.Fatalf("commit = %v, err=%v", committed, err)
	}
	outcome, err := s.PairingOutcome(scoped, "claim-old", device)
	if err != nil || !outcome.Active {
		t.Fatalf("initial outcome active = %v, err=%v, want true", outcome.Active, err)
	}

	if evicted, err := s.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v", evicted, err)
	}
	enrollCloudHost(t, s, workspace, host, "2", "enroll-b", now.Add(time.Second))

	// The stored operation receipt must not call the superseded grant live
	// either; it verifies the exact committed grant, not just an unrevoked row.
	operation, err := s.PairingOperation(ctx, "claim-old")
	if err != nil || operation.Active {
		t.Fatalf("superseded pairing operation active=%v err=%v, want inactive", operation.Active, err)
	}

	outcome, err = s.PairingOutcome(scoped, "claim-old", device)
	if err != nil {
		t.Fatalf("outcome after supersession: %v", err)
	}
	if outcome.Active {
		t.Fatalf("superseded pairing outcome reported active (host=%s device=%s claim=%s)", outcome.HostID, outcome.DeviceID, outcome.ClaimID)
	}
	pairing, err := s.DeviceSessionPairingOutcome(scoped, session, host, "claim-old")
	if err != nil {
		t.Fatalf("pairing status after supersession: %v", err)
	}
	if pairing.State != "terminal" {
		t.Fatalf("superseded pairing status = %q grant=%q, want terminal", pairing.State, pairing.GrantID)
	}

	// The original Host COMMIT acknowledgement arriving after supersession
	// must not confirm the old outcome.
	body, err := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: device})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.ApplyHostResult(scoped, store.HostResultUpdate{
		RequestID: notice.RequestId, HostID: host, DeviceID: device,
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, At: now,
	}); err != nil {
		t.Fatalf("apply delayed host result: %v", err)
	}
	confirmed, err := s.ConfirmPairingHost(scoped, op.ClaimID, host, device, notice.RequestId, "", now)
	if err != nil || confirmed {
		t.Fatalf("late confirmation of superseded outcome = confirmed %v, err=%v, want refused", confirmed, err)
	}
}

// Probe: after a device_revoked + device_cleared rotation cycle, the revoked
// grant row remains. A new session-bound pairing for the rotated installation
// must be able to replace it.
func TestRotationClearAllowsRepairPairingAfterRevokedGrant(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-rotation", "device"

	enrollCloudHost(t, s, workspace, host, "1", "enroll-a", now)
	session := admitGenerationFenceSession(t, s, ctx, workspace, device, "session-rotation", now)
	confirmSessionCloudPairing(t, s, ctx, workspace, host, device, "1", "claim-a", session.ID, "\x05", now)

	if _, err := s.BeginCloudDeviceRevocation(ctx, workspace, host, device, now); err != nil {
		t.Fatal(err)
	}
	if err := s.RevokeGrant(ctx, host, device, now); err != nil {
		t.Fatal(err)
	}
	if err := s.CompleteCloudDeviceRevocationAt(ctx, host, device, 1, nil, now); err != nil {
		t.Fatal(err)
	}
	if err := s.ClearCloudDeviceRevocation(ctx, workspace, host, device, 2); err != nil {
		t.Fatal(err)
	}

	digest := sha256.Sum256([]byte("session-rotated"))
	rotated := store.DeviceSession{
		ID: "session-rotated", WorkspaceID: workspace, RegionID: "region", DeviceID: device,
		KeyFingerprint: fixtureKeyPin(3), AuthorityRevision: generationFenceAuthority,
		CredentialHash: digest[:], Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := s.AdmitDeviceSession(ctx, rotated, now); err != nil {
		t.Fatal(err)
	}
	hash := append([]byte{store.CloudPairingHashTag}, bytes.Repeat([]byte{7}, 32)...)
	if err := s.CreatePairingToken(ctx, hash, host, now.Add(time.Hour), now); err != nil {
		t.Fatal(err)
	}
	op, notice := boundCloudOperation(t, s, hash, workspace, host, device, "1", "claim-rotation", rotated.ID, generationFenceAuthority, now)
	op.CloudDeviceKeyGeneration = 2
	scoped := store.WithDeviceSessionAuthority(ctx, generationFenceAuthority)
	committed, err := s.CommitPairing(scoped, hash, host, device, fixtureKeyPin(3), bytes.Repeat([]byte{9}, 32), now, notice, &op)
	if err != nil || !committed {
		t.Fatalf("rotation repair pairing = committed=%v err=%v, want committed", committed, err)
	}
}

// Evicting a managed Host removes its enrollment authority; the pinned hybrid
// authorization key must not keep accepting Host-signed HTTP requests through
// the Standalone legacy path. A returning Host re-pins on its next verified
// HostReady, while an unrelated managed Host keeps its key.
func TestEvictionClearsManagedHostAuthorizationKey(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	key := testHybridKey(7)

	enrollCloudHost(t, s, "workspace", "host-managed", "1", "enroll-managed", now)
	enrollCloudHost(t, s, "workspace", "host-other", "1", "enroll-other", now)
	if err := s.SetHostAuthorizationKey(ctx, "host-managed", key); err != nil {
		t.Fatalf("pin managed Host key: %v", err)
	}
	if err := s.SetHostAuthorizationKey(ctx, "host-other", key); err != nil {
		t.Fatalf("pin other Host key: %v", err)
	}
	if _, err := s.HostAuthorizationKey(ctx, "host-managed"); err != nil {
		t.Fatalf("pinned key not readable before eviction: %v", err)
	}

	if evicted, err := s.EvictEnrollments(ctx, []string{"host-managed"}); err != nil || evicted != 1 {
		t.Fatalf("evict = %d, err=%v, want 1", evicted, err)
	}
	if _, err := s.HostAuthorizationKey(ctx, "host-managed"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("evicted managed Host key = %v, want ErrNotFound", err)
	}
	if _, err := s.HostAuthorizationKey(ctx, "host-other"); err != nil {
		t.Fatalf("unrelated managed Host key was cleared: %v", err)
	}
	// A HostReady verification that observed the enrollment just before
	// eviction can reach RememberKey afterwards. Without a live enrollment it
	// must not resurrect the evicted Host's signing authority.
	if err := s.SetHostAuthorizationKey(ctx, "host-managed", key); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("late pin after eviction = %v, want ErrNotFound", err)
	}
	if _, err := s.HostAuthorizationKey(ctx, "host-managed"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("late pin resurrected evicted managed Host key: %v", err)
	}

	// A returning Host re-pins after a verified enrollment becomes ready.
	enrollCloudHost(t, s, "workspace", "host-managed", "2", "enroll-return", now.Add(time.Second))
	if _, err := s.HostAuthorizationKey(ctx, "host-managed"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("returning Host used a key before re-pinning: %v", err)
	}
	if err := s.SetHostAuthorizationKey(ctx, "host-managed", key); err != nil {
		t.Fatalf("returning Host re-pin: %v", err)
	}
	if got, err := s.HostAuthorizationKey(ctx, "host-managed"); err != nil || !bytes.Equal(got, key) {
		t.Fatalf("returning Host key = %v, err=%v", len(got), err)
	}
}
