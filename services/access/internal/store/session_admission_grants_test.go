package store

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"
)

func sessionGrantExec(t *testing.T, db *Store, query string, args ...any) {
	t.Helper()
	if _, err := db.db.Exec(context.Background(), query, args...); err != nil {
		t.Fatalf("exec %q: %v", query, err)
	}
}

func insertSessionGrantSession(t *testing.T, db *Store, sessionID, workspaceID, deviceID string, expiresAt time.Time, credential byte) {
	t.Helper()
	sessionGrantExec(t, db, `INSERT INTO device_sessions
		(session_id, workspace_id, region_id, device_id, key_fingerprint, authority_revision,
		 credential_hash, revision, expires_at, revoked)
		VALUES (?1, ?2, 'region', ?3, 'fingerprint', 'authority', ?4, 1, ?5, 0)`,
		sessionID, workspaceID, deviceID, bytes.Repeat([]byte{credential}, 32), expiresAt.UnixMilli())
}

func seedSessionGrantPair(t *testing.T, db *Store, hostID, deviceID, workspaceID string, expiresAt time.Time, revoked bool, credential byte) {
	t.Helper()
	insertSessionGrantEnrollment(t, db, hostID, workspaceID)
	revokedValue := 0
	if revoked {
		revokedValue = 1
	}
	sessionGrantExec(t, db, `INSERT INTO device_sessions
		(session_id, workspace_id, region_id, device_id, key_fingerprint, authority_revision,
		 credential_hash, revision, expires_at, revoked)
		VALUES (?1, ?2, 'region', ?3, 'fingerprint', 'authority', ?4, 1, ?5, ?6)`,
		"session-"+deviceID, workspaceID, deviceID, bytes.Repeat([]byte{credential}, 32), expiresAt.UnixMilli(), revokedValue)
}

func insertSessionGrantEnrollment(t *testing.T, db *Store, hostID, workspaceID string) {
	t.Helper()
	sessionGrantExec(t, db, `INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
		 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES (?1, ?2, '1', 1, X'', X'', X'', ?3, 'enrollment_ready')`,
		hostID, workspaceID, "op-"+hostID)
}

// TestBulkAdmissionGrantListsMatchSessionFallbackParity proves that the bulk
// readers used by Warm, Reconcile and ReconcileHost return exactly the grants
// AdmissionGrantFor resolves: live session-only fallback rows are included,
// while revoked, expired, disabled, pending, tombstoned and cross-workspace
// sessions are excluded. Any real grant row stays authoritative over fallback.
func TestBulkAdmissionGrantListsMatchSessionFallbackParity(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	expires := now.Add(time.Hour)

	// Each case uses its own workspace so only the intended Host/Device pairs
	// share readiness and session liveness; a session in workspace W does
	// authorize every ready Host in W, matching AdmissionGrantFor.
	// Session-only fallback pairs. Each session needs its own credential hash.
	seedSessionGrantPair(t, db, "host-live", "dev-live", "ws-live", expires, false, 0x21)
	// A second live session for the same pair must not duplicate the row.
	insertSessionGrantSession(t, db, "session-live-2", "ws-live", "dev-live", expires, 0x2a)

	seedSessionGrantPair(t, db, "host-revoked-session", "dev-revoked-session", "ws-revoked-session", expires, true, 0x22)

	seedSessionGrantPair(t, db, "host-expired-session", "dev-expired-session", "ws-expired-session", now.Add(-time.Second), false, 0x23)

	seedSessionGrantPair(t, db, "host-disabled", "dev-disabled", "ws-disabled", expires, false, 0x24)
	sessionGrantExec(t, db, `UPDATE external_enrollments SET disabled_at = ?1 WHERE host_id = 'host-disabled'`, now.UnixMilli())

	seedSessionGrantPair(t, db, "host-pending", "dev-pending", "ws-pending", expires, false, 0x25)
	sessionGrantExec(t, db, `UPDATE external_enrollments SET state = 'enrollment_pending' WHERE host_id = 'host-pending'`)

	// A generation-0 tombstone fences every enrollment generation.
	seedSessionGrantPair(t, db, "host-tombstone-zero", "dev-tombstone-zero", "ws-tombstone-zero", expires, false, 0x26)
	sessionGrantExec(t, db, `INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES ('host-tombstone-zero', 'dev-tombstone-zero', ?1, 0)`, now.UnixMilli())

	// A tombstone for the current enrollment generation fences the pair, while
	// a tombstone for a different nonzero generation does not.
	seedSessionGrantPair(t, db, "host-tombstone-current", "dev-tombstone-current", "ws-tombstone-current", expires, false, 0x27)
	sessionGrantExec(t, db, `INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES ('host-tombstone-current', 'dev-tombstone-current', ?1, 1)`, now.UnixMilli())
	seedSessionGrantPair(t, db, "host-tombstone-other", "dev-tombstone-other", "ws-tombstone-other", expires, false, 0x28)
	sessionGrantExec(t, db, `INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES ('host-tombstone-other', 'dev-tombstone-other', ?1, 2)`, now.UnixMilli())

	// A ready enrollment without any live session authorizes nobody.
	insertSessionGrantEnrollment(t, db, "host-no-session", "ws-no-session")

	// A live session in another workspace does not match the host enrollment.
	insertSessionGrantEnrollment(t, db, "host-wrong-ws", "ws-wrong-enroll")
	insertSessionGrantSession(t, db, "session-wrong-ws", "ws-wrong-session", "dev-wrong-ws", expires, 0x2b)

	// A pair with a real grant row uses the grant row, never a synthetic
	// fallback row, even while a live workspace session also exists.
	sessionGrantExec(t, db, `INSERT INTO devices (device_id) VALUES ('dev-granted')`)
	seedWorkspaceGrant(t, db, "host-granted", "dev-granted", "ws-granted", false)
	sessionGrantExec(t, db, `UPDATE grants SET grant_generation = 4 WHERE host_id = 'host-granted' AND device_id = 'dev-granted'`)
	insertSessionGrantSession(t, db, "session-granted", "ws-granted", "dev-granted", expires, 0x2c)

	// A revoked grant row is authoritative and must not be masked by a live
	// session, nor be replaced by a synthetic active fallback row.
	sessionGrantExec(t, db, `INSERT INTO devices (device_id) VALUES ('dev-revoked-grant')`)
	seedWorkspaceGrant(t, db, "host-revoked-grant", "dev-revoked-grant", "ws-revoked-grant", true)
	insertSessionGrantSession(t, db, "session-revoked-grant", "ws-revoked-grant", "dev-revoked-grant", expires, 0x2d)

	// One Host with both an explicit grant and a session-only pair: the host
	// scoped list returns both, ordered by device id.
	sessionGrantExec(t, db, `INSERT INTO devices (device_id) VALUES ('dev-mixed-a')`)
	seedWorkspaceGrant(t, db, "host-mixed", "dev-mixed-a", "ws-mixed", false)
	sessionGrantExec(t, db, `UPDATE grants SET grant_generation = 7 WHERE host_id = 'host-mixed' AND device_id = 'dev-mixed-a'`)
	insertSessionGrantSession(t, db, "session-mixed-b", "ws-mixed", "dev-mixed-b", expires, 0x2e)

	type pair struct{ host, device string }
	key := func(host, device string) string { return host + "\x00" + device }
	synthetic := func(host, device string) AdmissionGrant {
		return AdmissionGrant{
			HostID: host, DeviceID: device, Active: true,
			GrantGeneration: 1, RevocationGeneration: 0,
			DeviceRevocationGeneration: 0, EnrollmentGeneration: 1,
		}
	}
	expected := map[string]AdmissionGrant{
		key("host-live", "dev-live"):                       synthetic("host-live", "dev-live"),
		key("host-tombstone-other", "dev-tombstone-other"): synthetic("host-tombstone-other", "dev-tombstone-other"),
		key("host-granted", "dev-granted"): {
			HostID: "host-granted", DeviceID: "dev-granted", Active: true,
			GrantGeneration: 4, EnrollmentGeneration: 1,
		},
		key("host-revoked-grant", "dev-revoked-grant"): {
			HostID: "host-revoked-grant", DeviceID: "dev-revoked-grant", Active: false,
			GrantGeneration: 1, EnrollmentGeneration: 1,
		},
		key("host-mixed", "dev-mixed-a"): {
			HostID: "host-mixed", DeviceID: "dev-mixed-a", Active: true,
			GrantGeneration: 7, EnrollmentGeneration: 1,
		},
		key("host-mixed", "dev-mixed-b"): synthetic("host-mixed", "dev-mixed-b"),
	}
	excluded := []pair{
		{"host-revoked-session", "dev-revoked-session"},
		{"host-expired-session", "dev-expired-session"},
		{"host-disabled", "dev-disabled"},
		{"host-pending", "dev-pending"},
		{"host-tombstone-zero", "dev-tombstone-zero"},
		{"host-tombstone-current", "dev-tombstone-current"},
		{"host-no-session", "dev-no-session"},
		{"host-wrong-ws", "dev-wrong-ws"},
	}

	// Every included pair must agree with the single-row authoritative read.
	for k, want := range expected {
		grant, err := db.AdmissionGrantFor(ctx, want.HostID, want.DeviceID)
		if err != nil {
			t.Fatalf("AdmissionGrantFor(%s) = %+v, %v", k, grant, err)
		}
		if grant != want {
			t.Fatalf("AdmissionGrantFor(%s) = %+v, want %+v", k, grant, want)
		}
	}
	// Every excluded pair must be absent from the bulk list and not found by
	// the single-row read.
	for _, item := range excluded {
		if grant, err := db.AdmissionGrantFor(ctx, item.host, item.device); !errors.Is(err, ErrNotFound) {
			t.Fatalf("AdmissionGrantFor(%s/%s) = %+v, %v; want ErrNotFound", item.host, item.device, grant, err)
		}
	}

	all, err := db.ListAdmissionGrants(ctx)
	if err != nil {
		t.Fatalf("ListAdmissionGrants: %v", err)
	}
	if len(all) != len(expected) {
		t.Fatalf("ListAdmissionGrants returned %d rows, want %d: %+v", len(all), len(expected), all)
	}
	got := make(map[string]AdmissionGrant, len(all))
	for _, grant := range all {
		k := key(grant.HostID, grant.DeviceID)
		if _, duplicate := got[k]; duplicate {
			t.Fatalf("ListAdmissionGrants duplicated pair %s", k)
		}
		got[k] = grant
	}
	for k, want := range expected {
		if grant, ok := got[k]; !ok || grant != want {
			t.Fatalf("ListAdmissionGrants[%s] = %+v (present=%v), want %+v", k, grant, ok, want)
		}
	}
	for _, item := range excluded {
		if grant, ok := got[key(item.host, item.device)]; ok {
			t.Fatalf("ListAdmissionGrants included excluded pair %s/%s: %+v", item.host, item.device, grant)
		}
	}
	// Deterministic order: Host, then Device.
	for i := 1; i < len(all); i++ {
		if all[i-1].HostID > all[i].HostID ||
			(all[i-1].HostID == all[i].HostID && all[i-1].DeviceID >= all[i].DeviceID) {
			t.Fatalf("ListAdmissionGrants order is not ascending at %d: %+v", i, all)
		}
	}

	// Host-scoped parity for the mixed Host: one explicit grant plus one
	// session-only fallback for the same Host.
	mixed, err := db.ListHostGrants(ctx, "host-mixed")
	if err != nil {
		t.Fatalf("ListHostGrants(host-mixed): %v", err)
	}
	if len(mixed) != 2 || mixed[0].DeviceID != "dev-mixed-a" || mixed[1].DeviceID != "dev-mixed-b" {
		t.Fatalf("ListHostGrants(host-mixed) = %+v, want dev-mixed-a then dev-mixed-b", mixed)
	}
	if mixed[0] != expected[key("host-mixed", "dev-mixed-a")] || mixed[1] != expected[key("host-mixed", "dev-mixed-b")] {
		t.Fatalf("ListHostGrants(host-mixed) = %+v, does not match authoritative grants", mixed)
	}
	for k, want := range expected {
		listed, err := db.ListHostGrants(ctx, want.HostID)
		if err != nil {
			t.Fatalf("ListHostGrants(%s): %v", want.HostID, err)
		}
		found := false
		for _, grant := range listed {
			if grant == want {
				found = true
			}
		}
		if !found {
			t.Fatalf("ListHostGrants(%s) = %+v, missing %s", want.HostID, listed, k)
		}
	}
	// Excluded fallback pairs must not appear in the Host-scoped list either.
	for _, item := range excluded {
		listed, err := db.ListHostGrants(ctx, item.host)
		if err != nil {
			t.Fatalf("ListHostGrants(%s): %v", item.host, err)
		}
		if len(listed) != 0 {
			t.Fatalf("ListHostGrants(%s) = %+v, want no grants for excluded pair %s", item.host, listed, item.device)
		}
	}
}

// TestBulkAdmissionGrantListsKeepGrantRowsForRevokedSessions pins the
// precedence rule directly: a real grant row remains visible (as inactive)
// even while a live session exists, and only pairs with no grant row may use
// the session fallback.
func TestBulkAdmissionGrantListsKeepGrantRowsForRevokedSessions(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	expires := now.Add(time.Hour)

	sessionGrantExec(t, db, `INSERT INTO devices (device_id) VALUES ('dev-a')`)
	seedWorkspaceGrant(t, db, "host-a", "dev-a", "ws-1", true)
	insertSessionGrantSession(t, db, "session-a", "ws-1", "dev-a", expires, 0x31)

	all, err := db.ListAdmissionGrants(ctx)
	if err != nil {
		t.Fatalf("ListAdmissionGrants: %v", err)
	}
	if len(all) != 1 || all[0].HostID != "host-a" || all[0].DeviceID != "dev-a" || all[0].Active {
		t.Fatalf("ListAdmissionGrants = %+v, want only the inactive grant row", all)
	}
	hostGrants, err := db.ListHostGrants(ctx, "host-a")
	if err != nil || len(hostGrants) != 1 || hostGrants[0].Active {
		t.Fatalf("ListHostGrants(host-a) = %+v, err=%v; want only the inactive grant row", hostGrants, err)
	}
	if grant, err := db.AdmissionGrantFor(ctx, "host-a", "dev-a"); err != nil || grant.Active || grant != all[0] {
		t.Fatalf("AdmissionGrantFor = %+v, err=%v; bulk row = %+v", grant, err, all[0])
	}
}
