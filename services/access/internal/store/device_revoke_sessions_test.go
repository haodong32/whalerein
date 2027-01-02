package store

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"
)

// A session-only pair authorizes through the managed device session fallback
// instead of a local grants row. Global device revocation must terminate those
// sessions in the same transaction, recognize the live session as the device
// existing, and fence the device durably for the fallback, the session checks
// and the session-only ciphertext sweep. A sibling device in the same workspace
// keeps its authorization.
func TestRevokeDeviceSessionsAndFallbackForBothDeviceShapes(t *testing.T) {
	for _, shape := range []struct {
		name        string
		withRow     bool
		fingerprint string
	}{
		{name: "session-only without devices row"},
		{name: "session-only with devices row", withRow: true, fingerprint: "fingerprint"},
	} {
		t.Run(shape.name, func(t *testing.T) {
			db := openWorkspaceStore(t)
			ctx := context.Background()
			now := time.Now().UTC().Truncate(time.Millisecond)
			expires := now.Add(time.Hour)

			const (
				hostID    = "host-mig"
				deviceID  = "dev-mig"
				workspace = "ws-mig"
				sessionID = "session-dev-mig"
			)
			seedSessionGrantPair(t, db, hostID, deviceID, workspace, expires, false, 0x41)
			// A second live session for the same device must be revoked too.
			insertSessionGrantSession(t, db, "session-dev-mig-2", workspace, deviceID, expires, 0x43)
			if _, err := db.EnsureHost(ctx, hostID); err != nil {
				t.Fatalf("ensure host: %v", err)
			}
			if shape.withRow {
				sessionGrantExec(t, db, `INSERT INTO devices (device_id, public_key_fingerprint) VALUES (?1, ?2)`, deviceID, shape.fingerprint)
			}

			// A sibling session-only device in the same workspace must survive
			// the revocation untouched.
			const otherHost, otherDevice = "host-other", "dev-other"
			seedSessionGrantPair(t, db, otherHost, otherDevice, workspace, expires, false, 0x42)
			if _, err := db.EnsureHost(ctx, otherHost); err != nil {
				t.Fatalf("ensure other host: %v", err)
			}

			// A session-authorized attachment reservation whose ciphertext must
			// become stale when the device is revoked.
			const objectID = "0123456789abcdef0123456789abcdef"
			grant, err := db.AdmissionGrantFor(ctx, hostID, deviceID)
			if err != nil || !grant.Active {
				t.Fatalf("precondition AdmissionGrantFor = %+v, %v", grant, err)
			}
			length := int64(10)
			gen, rev, devRev := int64(grant.GrantGeneration), int64(grant.RevocationGeneration), int64(grant.DeviceRevocationGeneration)
			enrollment := int64(grant.EnrollmentGeneration)
			admission, err := db.ReservePayload(ctx, PayloadReservation{
				ObjectID: objectID, NodeID: "node", OwnerID: "node",
				HostID: hostID, DeviceID: deviceID,
				Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
				MessageID: "message-" + objectID,
				Length:    length, ReservedBytes: length, Digest: bytes.Repeat([]byte{7}, 32),
				ExpiresAt:       now.Add(time.Hour),
				GrantGeneration: &gen, RevocationGeneration: &rev, DeviceRevocationGeneration: &devRev,
				EnrollmentGeneration: &enrollment,
				AttachmentScope:      "conversation-1",
			}, PayloadLimits{MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024, MaxObjects: 8, MaxActiveUploads: 8})
			if err != nil || admission.Reason != "" {
				t.Fatalf("reserve session-only payload = %+v, %v", admission, err)
			}
			if admission.Object.AuthMode != "session" {
				t.Fatalf("reserved auth mode = %q, want session", admission.Object.AuthMode)
			}

			// Preconditions: every read/auth surface authorizes the live pair
			// and the sibling, and the ciphertext is not stale.
			session, err := db.ActiveDeviceSession(ctx, sessionID, now)
			if err != nil {
				t.Fatalf("precondition ActiveDeviceSession: %v", err)
			}
			if allows, err := db.DeviceSessionAllowsHost(ctx, session, hostID); err != nil || !allows {
				t.Fatalf("precondition DeviceSessionAllowsHost = %v, %v", allows, err)
			}
			if hosts, err := db.DeviceSessionHosts(ctx, session); err != nil || !hosts[hostID] {
				t.Fatalf("precondition DeviceSessionHosts = %v, %v", hosts, err)
			}
			if page, err := db.ListDeviceSessionHostsPage(ctx, session, 10, 0); err != nil || len(page) == 0 {
				t.Fatalf("precondition ListDeviceSessionHostsPage = %v, %v", page, err)
			}
			if stale := stalePayloadSet(t, db, ctx); stale[objectID] {
				t.Fatal("precondition: session-authorized ciphertext already stale")
			}

			hosts, exists, err := db.RevokeDeviceGrants(ctx, deviceID, now)
			if err != nil {
				t.Fatalf("RevokeDeviceGrants: %v", err)
			}
			if !exists {
				t.Fatal("RevokeDeviceGrants did not recognize the live session-only device")
			}
			if len(hosts) != 0 {
				t.Fatalf("RevokeDeviceGrants hosts = %v, want none (no local grants)", hosts)
			}

			// Both live sessions for the target are revoked; the device row is
			// materialized or advanced as the durable device fence while an
			// existing fingerprint is preserved.
			for _, id := range []string{sessionID, "session-dev-mig-2"} {
				var revoked int
				if err := db.db.QueryRow(ctx, `SELECT revoked FROM device_sessions WHERE session_id=?1`, id).Scan(&revoked); err != nil {
					t.Fatalf("read session %s revoked: %v", id, err)
				}
				if revoked != 1 {
					t.Fatalf("session %s revoked = %d, want 1", id, revoked)
				}
			}
			var fingerprint string
			var generation int64
			if err := db.db.QueryRow(ctx, `SELECT public_key_fingerprint, revocation_generation FROM devices WHERE device_id=?1`, deviceID).Scan(&fingerprint, &generation); err != nil {
				t.Fatalf("read device fence: %v", err)
			}
			if generation != 1 {
				t.Fatalf("device revocation_generation = %d, want 1", generation)
			}
			if shape.withRow && fingerprint != shape.fingerprint {
				t.Fatalf("existing device fingerprint = %q, want %q", fingerprint, shape.fingerprint)
			}

			// The fallback and every session authority check are inactive.
			if grant, err := db.AdmissionGrantFor(ctx, hostID, deviceID); !errors.Is(err, ErrNotFound) {
				t.Fatalf("post-revoke AdmissionGrantFor = %+v, %v; want ErrNotFound", grant, err)
			}
			if _, err := db.ActiveDeviceSession(ctx, sessionID, now); !errors.Is(err, ErrNotFound) {
				t.Fatalf("post-revoke ActiveDeviceSession = %v, want ErrNotFound", err)
			}
			if allows, err := db.DeviceSessionAllowsHost(ctx, session, hostID); err != nil || allows {
				t.Fatalf("post-revoke DeviceSessionAllowsHost = %v, %v; want false", allows, err)
			}
			if hosts, err := db.DeviceSessionHosts(ctx, session); err != nil || len(hosts) != 0 {
				t.Fatalf("post-revoke DeviceSessionHosts = %v, %v; want none", hosts, err)
			}
			if page, err := db.ListDeviceSessionHostsPage(ctx, session, 10, 0); err != nil || len(page) != 0 {
				t.Fatalf("post-revoke ListDeviceSessionHostsPage = %v, %v; want no hosts", page, err)
			}
			all, err := db.ListAdmissionGrants(ctx)
			if err != nil {
				t.Fatalf("ListAdmissionGrants: %v", err)
			}
			for _, grant := range all {
				if grant.DeviceID == deviceID {
					t.Fatalf("ListAdmissionGrants still includes revoked device: %+v", grant)
				}
			}
			listed, err := db.ListHostGrants(ctx, hostID)
			if err != nil {
				t.Fatalf("ListHostGrants: %v", err)
			}
			seenOther := false
			for _, grant := range listed {
				if grant.DeviceID == deviceID {
					t.Fatalf("ListHostGrants still includes revoked device: %+v", grant)
				}
				if grant.DeviceID == otherDevice {
					seenOther = true
				}
			}
			if !seenOther {
				t.Fatalf("ListHostGrants = %+v, sibling session-only device in the same workspace disappeared", listed)
			}
			if stale := stalePayloadSet(t, db, ctx); !stale[objectID] {
				t.Fatal("session-only ciphertext object was not fenced stale after device revocation")
			}

			// The sibling device and its session in the same workspace stay
			// authorized and unrevoked; no device row is created for it.
			otherGrant, err := db.AdmissionGrantFor(ctx, otherHost, otherDevice)
			if err != nil || !otherGrant.Active {
				t.Fatalf("sibling AdmissionGrantFor = %+v, %v; want active", otherGrant, err)
			}
			otherSession, err := db.ActiveDeviceSession(ctx, "session-"+otherDevice, now)
			if err != nil {
				t.Fatalf("sibling ActiveDeviceSession: %v", err)
			}
			if allows, err := db.DeviceSessionAllowsHost(ctx, otherSession, otherHost); err != nil || !allows {
				t.Fatalf("sibling DeviceSessionAllowsHost = %v, %v; want true", allows, err)
			}
			if hosts, err := db.DeviceSessionHosts(ctx, otherSession); err != nil || !hosts[otherHost] {
				t.Fatalf("sibling DeviceSessionHosts = %v, %v; want %s", hosts, err, otherHost)
			}

			// A repeated global revocation stays idempotent and succeeds even
			// when the first one materialized the device row for a session-only
			// device.
			if _, exists, err := db.RevokeDeviceGrants(ctx, deviceID, now.Add(time.Second)); err != nil || !exists {
				t.Fatalf("second RevokeDeviceGrants exists=%v err=%v, want true/nil", exists, err)
			}
			if _, err := db.ActiveDeviceSession(ctx, sessionID, now); !errors.Is(err, ErrNotFound) {
				t.Fatalf("second revoke revived session: %v", err)
			}

			// An unknown device still answers not-found, so idempotency does
			// not turn DELETE into a universal 204.
			if _, exists, err := db.RevokeDeviceGrants(ctx, "dev-never-seen", now); err != nil || exists {
				t.Fatalf("unknown device exists=%v err=%v, want false/nil", exists, err)
			}
		})
	}
}

// A confirmed repair pairing writes a new active grant for the revoked Device.
// That active grant re-admits a newly issued managed session while the revoked
// old session stays dead, and a reservation created under the new grant tuple
// is not stale.
func TestRepairedDeviceWithActiveGrantLiftsSessionRevocationFence(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	expires := now.Add(time.Hour)
	const hostID, deviceID, workspace = "host-repair", "dev-repair", "ws-repair"
	seedSessionGrantPair(t, db, hostID, deviceID, workspace, expires, false, 0x51)
	if _, err := db.EnsureHost(ctx, hostID); err != nil {
		t.Fatal(err)
	}
	// A second ready Host in the same workspace, authorized only through the
	// session fallback, holds session-only ciphertext reserved before revoke.
	const siblingHost = "host-repair-sibling"
	insertSessionGrantEnrollment(t, db, siblingHost, workspace)
	if _, err := db.EnsureHost(ctx, siblingHost); err != nil {
		t.Fatal(err)
	}
	const oldObjectID = "0123456789abcdef0123456789abcdef"
	siblingGrant, err := db.AdmissionGrantFor(ctx, siblingHost, deviceID)
	if err != nil || !siblingGrant.Active {
		t.Fatalf("precondition sibling AdmissionGrantFor = %+v, %v", siblingGrant, err)
	}
	length := int64(8)
	gen, rev, devRev := int64(siblingGrant.GrantGeneration), int64(siblingGrant.RevocationGeneration), int64(siblingGrant.DeviceRevocationGeneration)
	enrollment := int64(siblingGrant.EnrollmentGeneration)
	if admission, err := db.ReservePayload(ctx, PayloadReservation{
		ObjectID: oldObjectID, NodeID: "node", OwnerID: "node",
		HostID: siblingHost, DeviceID: deviceID,
		Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		MessageID: "message-" + oldObjectID, Length: length, ReservedBytes: length,
		Digest: bytes.Repeat([]byte{6}, 32), ExpiresAt: now.Add(time.Hour),
		GrantGeneration: &gen, RevocationGeneration: &rev, DeviceRevocationGeneration: &devRev,
		EnrollmentGeneration: &enrollment, AttachmentScope: "conversation-sibling",
	}, PayloadLimits{MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024, MaxObjects: 8, MaxActiveUploads: 8}); err != nil || admission.Reason != "" {
		t.Fatalf("reserve pre-revoke sibling payload = %+v, %v", admission, err)
	}
	if _, exists, err := db.RevokeDeviceGrants(ctx, deviceID, now); err != nil || !exists {
		t.Fatalf("revoke session-only device exists=%v err=%v", exists, err)
	}
	if _, err := db.ActiveDeviceSession(ctx, "session-"+deviceID, now); !errors.Is(err, ErrNotFound) {
		t.Fatalf("revoked session still active: %v", err)
	}

	// Repair: an active local grant (generation 2, enrollment 1) plus a newly
	// admitted managed session for the same Device.
	sessionGrantExec(t, db, `INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 2, 0, 1)`, hostID, deviceID)
	insertSessionGrantSession(t, db, "session-repaired", workspace, deviceID, expires, 0x52)

	grant, err := db.AdmissionGrantFor(ctx, hostID, deviceID)
	if err != nil || !grant.Active || grant.GrantGeneration != 2 || grant.DeviceRevocationGeneration != 1 {
		t.Fatalf("repaired AdmissionGrantFor = %+v, %v; want active gen 2 device gen 1", grant, err)
	}
	repaired, err := db.ActiveDeviceSession(ctx, "session-repaired", now)
	if err != nil {
		t.Fatalf("repaired ActiveDeviceSession: %v", err)
	}
	if allows, err := db.DeviceSessionAllowsHost(ctx, repaired, hostID); err != nil || !allows {
		t.Fatalf("repaired DeviceSessionAllowsHost = %v, %v; want true", allows, err)
	}
	// The repair on hostID must not lift the device fence for the sibling Host
	// in the same workspace: the lift is host-scoped to an active grant for
	// that exact Host.
	if allows, err := db.DeviceSessionAllowsHost(ctx, repaired, siblingHost); err != nil || allows {
		t.Fatalf("repaired DeviceSessionAllowsHost(sibling) = %v, %v; want false (repair grant exists only for %s)", allows, err, hostID)
	}
	repairedHosts, err := db.DeviceSessionHosts(ctx, repaired)
	if err != nil || !repairedHosts[hostID] || repairedHosts[siblingHost] {
		t.Fatalf("repaired DeviceSessionHosts = %v, %v; want only %s", repairedHosts, err, hostID)
	}
	repairedPage, err := db.ListDeviceSessionHostsPage(ctx, repaired, 10, 0)
	if err != nil {
		t.Fatalf("repaired ListDeviceSessionHostsPage: %v", err)
	}
	for _, host := range repairedPage {
		if host.HostID == siblingHost {
			t.Fatalf("ListDeviceSessionHostsPage after repair on %s exposed sibling Host %s: %+v", hostID, siblingHost, repairedPage)
		}
	}
	if len(repairedPage) != 1 || repairedPage[0].HostID != hostID {
		t.Fatalf("repaired ListDeviceSessionHostsPage = %+v, want only %s", repairedPage, hostID)
	}
	if _, err := db.ActiveDeviceSession(ctx, "session-"+deviceID, now); !errors.Is(err, ErrNotFound) {
		t.Fatalf("revoked old session revived by repair: %v", err)
	}
	// The pre-revoke session-only object for another Host in the workspace
	// stays fenced after the repair; the new active grant re-admits only the
	// grant path, never the session fallback for sibling Hosts.
	if grant, err := db.AdmissionGrantFor(ctx, siblingHost, deviceID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("sibling AdmissionGrantFor after repair = %+v, %v; want ErrNotFound", grant, err)
	}
	if stale := stalePayloadSet(t, db, ctx); !stale[oldObjectID] {
		t.Fatal("pre-revoke session-only ciphertext for a sibling Host was revived by the repair")
	}

	// A fresh reservation under the repaired grant's tuple (including the
	// device revocation generation) stays live for the stale sweep.
	const objectID = "fedcba9876543210fedcba9876543210"
	length = 8
	gen, rev, devRev = int64(grant.GrantGeneration), int64(grant.RevocationGeneration), int64(grant.DeviceRevocationGeneration)
	enrollment = int64(grant.EnrollmentGeneration)
	admission, err := db.ReservePayload(ctx, PayloadReservation{
		ObjectID: objectID, NodeID: "node", OwnerID: "node",
		HostID: hostID, DeviceID: deviceID,
		Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		MessageID: "message-" + objectID, Length: length, ReservedBytes: length,
		Digest: bytes.Repeat([]byte{8}, 32), ExpiresAt: now.Add(time.Hour),
		GrantGeneration: &gen, RevocationGeneration: &rev, DeviceRevocationGeneration: &devRev,
		EnrollmentGeneration: &enrollment, AttachmentScope: "conversation-repaired",
	}, PayloadLimits{MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024, MaxObjects: 8, MaxActiveUploads: 8})
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve repaired payload = %+v, %v", admission, err)
	}
	if stale := stalePayloadSet(t, db, ctx); stale[objectID] {
		t.Fatal("reservation under the repaired active grant was classified stale")
	}

	// A confirmed repair on the sibling Host too writes its own active grant;
	// with both active grants the host-scoped lift authorizes both Hosts again.
	sessionGrantExec(t, db, `INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 2, 0, 1)`, siblingHost, deviceID)
	if siblingGrant, err := db.AdmissionGrantFor(ctx, siblingHost, deviceID); err != nil || !siblingGrant.Active || siblingGrant.GrantGeneration != 2 {
		t.Fatalf("both-granted sibling AdmissionGrantFor = %+v, %v; want active gen 2", siblingGrant, err)
	}
	for _, host := range []string{hostID, siblingHost} {
		if allows, err := db.DeviceSessionAllowsHost(ctx, repaired, host); err != nil || !allows {
			t.Fatalf("both-granted DeviceSessionAllowsHost(%s) = %v, %v; want true", host, allows, err)
		}
	}
	bothHosts, err := db.DeviceSessionHosts(ctx, repaired)
	if err != nil || !bothHosts[hostID] || !bothHosts[siblingHost] {
		t.Fatalf("both-granted DeviceSessionHosts = %v, %v; want both %s and %s", bothHosts, err, hostID, siblingHost)
	}
	bothPage, err := db.ListDeviceSessionHostsPage(ctx, repaired, 10, 0)
	if err != nil || len(bothPage) != 2 {
		t.Fatalf("both-granted ListDeviceSessionHostsPage = %+v, %v; want both Hosts", bothPage, err)
	}
	if stale := stalePayloadSet(t, db, ctx); !stale[oldObjectID] {
		t.Fatal("pre-revoke session-only ciphertext for the sibling Host became readable after its own repair grant")
	}
}

// Grant-backed devices keep their existing global revocation behavior: every
// live grant row is revoked, the device credential is deleted, the device
// generation advances and the affected hosts are reported for fencing/notices.
func TestRevokeDeviceGrantBackedFlowStaysConsistent(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	seedWorkspaceGrant(t, db, "host-g", "dev-g", "ws-g", false)
	sessionGrantExec(t, db, `INSERT INTO devices (device_id, public_key_fingerprint) VALUES ('dev-g', 'fp-g')`)
	sessionGrantExec(t, db, `INSERT INTO device_credentials (auth_hash, device_id) VALUES (X'01020304', 'dev-g')`)

	hosts, exists, err := db.RevokeDeviceGrants(ctx, "dev-g", now)
	if err != nil || !exists {
		t.Fatalf("RevokeDeviceGrants hosts=%v exists=%v err=%v", hosts, exists, err)
	}
	if len(hosts) != 1 || hosts[0] != "host-g" {
		t.Fatalf("affected hosts = %v, want [host-g]", hosts)
	}
	grant, err := db.AdmissionGrantFor(ctx, "host-g", "dev-g")
	if err != nil {
		t.Fatalf("AdmissionGrantFor after revoke: %v", err)
	}
	if grant.Active || grant.DeviceRevocationGeneration != 1 {
		t.Fatalf("grant-backed revoke left AdmissionGrantFor = %+v, want inactive device gen 1", grant)
	}
	listed, err := db.ListAdmissionGrants(ctx)
	if err != nil || len(listed) != 1 || listed[0].Active {
		t.Fatalf("ListAdmissionGrants = %+v, %v; want the inactive grant row", listed, err)
	}
	var credentials int
	if err := db.db.QueryRow(ctx, `SELECT COUNT(*) FROM device_credentials WHERE device_id='dev-g'`).Scan(&credentials); err != nil || credentials != 0 {
		t.Fatalf("device_credentials after revoke = %d, %v; want 0", credentials, err)
	}
	var fingerprint string
	var generation int64
	if err := db.db.QueryRow(ctx, `SELECT public_key_fingerprint, revocation_generation FROM devices WHERE device_id='dev-g'`).Scan(&fingerprint, &generation); err != nil {
		t.Fatalf("read revoked device row: %v", err)
	}
	if fingerprint != "fp-g" || generation != 1 {
		t.Fatalf("revoked device row fingerprint=%q gen=%d, want fp-g/1", fingerprint, generation)
	}
}

func stalePayloadSet(t *testing.T, db *Store, ctx context.Context) map[string]bool {
	t.Helper()
	objects, err := db.StalePayloadScopes(ctx, 20)
	if err != nil {
		t.Fatalf("StalePayloadScopes: %v", err)
	}
	ids := make(map[string]bool, len(objects))
	for _, object := range objects {
		ids[object.ObjectID] = true
	}
	return ids
}
