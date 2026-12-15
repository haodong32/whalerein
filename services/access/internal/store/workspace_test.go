package store

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"
)

func openWorkspaceStore(t *testing.T) *Store {
	t.Helper()
	ctx := context.Background()
	db, err := Open(ctx, filepath.Join(t.TempDir(), "workspace.db"))
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatalf("migrate store: %v", err)
	}
	t.Cleanup(db.Close)
	return db
}

func seedWorkspaceGrant(t *testing.T, db *Store, hostID, deviceID, workspace string, revoked bool) {
	t.Helper()
	ctx := context.Background()
	if _, err := db.EnsureHost(ctx, hostID); err != nil {
		t.Fatal(err)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, host_signing_public_key, host_pq_public_key,
		 relay_credential_hash, operation_id, state)
		VALUES (?1, ?2, '1', X'', X'', X'', ?1, 'enrollment_ready')`, hostID, workspace); err != nil {
		t.Fatal(err)
	}
	revokedAt := any(nil)
	if revoked {
		revokedAt = int64(1_700_000_000_000)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO grants
		(host_id, device_id, grant_generation, enrollment_generation, revoked_at)
		VALUES (?1, ?2, 1, 1, ?3)`, hostID, deviceID, revokedAt); err != nil {
		t.Fatal(err)
	}
}

func TestWorkspaceForDeviceResolvesAnActiveGrant(t *testing.T) {
	db := openWorkspaceStore(t)
	seedWorkspaceGrant(t, db, "host-1", "device-1", "workspace-1", false)
	workspace, err := db.WorkspaceForDevice(context.Background(), "host-1", "device-1")
	if err != nil || workspace != "workspace-1" {
		t.Fatalf("workspace = %q err = %v", workspace, err)
	}
	workspace, err = db.WorkspaceForDevice(context.Background(), "", "device-1")
	if err != nil || workspace != "workspace-1" {
		t.Fatalf("unfiltered workspace = %q err = %v", workspace, err)
	}
}

func TestWorkspaceForDeviceRejectsMismatchedOrRevokedGrants(t *testing.T) {
	db := openWorkspaceStore(t)
	seedWorkspaceGrant(t, db, "host-1", "device-1", "workspace-1", false)
	seedWorkspaceGrant(t, db, "host-2", "device-2", "workspace-2", true)
	ctx := context.Background()
	cases := []struct {
		name         string
		host, device string
	}{
		{"wrong host", "host-2", "device-1"},
		{"revoked grant", "host-2", "device-2"},
		{"unknown device", "host-1", "device-9"},
		{"empty device", "host-1", ""},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := db.WorkspaceForDevice(ctx, tc.host, tc.device); !errors.Is(err, ErrNotFound) {
				t.Fatalf("err = %v", err)
			}
		})
	}
}

func TestWorkspaceForDeviceIgnoresAGrantOfAnOlderEnrollmentGeneration(t *testing.T) {
	db := openWorkspaceStore(t)
	ctx := context.Background()
	seedWorkspaceGrant(t, db, "host-1", "device-1", "workspace-1", false)
	if _, err := db.db.Exec(ctx, `UPDATE grants SET enrollment_generation = 2 WHERE host_id = 'host-1'`); err != nil {
		t.Fatal(err)
	}
	if _, err := db.WorkspaceForDevice(ctx, "host-1", "device-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("err = %v", err)
	}
}

func seedMigratedSession(t *testing.T, db *Store, sessionID, hostID, deviceID, workspace string, expires time.Time, revoked bool) {
	t.Helper()
	ctx := context.Background()
	if hostID != "" {
		if _, err := db.EnsureHost(ctx, hostID); err != nil {
			t.Fatal(err)
		}
		if _, err := db.db.Exec(ctx, `INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state)
			VALUES (?1, ?2, '1', 1, X'', X'', X'', ?1, 'enrollment_ready')`, hostID, workspace); err != nil {
			t.Fatal(err)
		}
	}
	revokedAt := 0
	if revoked {
		revokedAt = 1
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO device_sessions
		(session_id, workspace_id, device_id, revision, expires_at, revoked)
		VALUES (?1, ?2, ?3, 1, ?4, ?5)`,
		sessionID, workspace, deviceID, expires.UnixMilli(), revokedAt); err != nil {
		t.Fatal(err)
	}
}

// A permit-authorized Device on a migrated Host has no local grant_authority
// row. Attribution must fall back to its live device session instead of
// reporting nothing.
func TestWorkspaceForDeviceFallsBackToAMigratedDeviceSession(t *testing.T) {
	db := openWorkspaceStore(t)
	now := time.Now().UTC()
	seedMigratedSession(t, db, "session-1", "host-1", "device-1", "workspace-migrated", now.Add(time.Hour), false)

	workspace, err := db.WorkspaceForDevice(context.Background(), "host-1", "device-1")
	if err != nil || workspace != "workspace-migrated" {
		t.Fatalf("workspace = %q err = %v", workspace, err)
	}
	// An unbound connection resolves the same session.
	workspace, err = db.WorkspaceForDevice(context.Background(), "", "device-1")
	if err != nil || workspace != "workspace-migrated" {
		t.Fatalf("unbound workspace = %q err = %v", workspace, err)
	}
}

func TestWorkspaceForDeviceIgnoresExpiredAndRevokedSessions(t *testing.T) {
	db := openWorkspaceStore(t)
	now := time.Now().UTC()
	seedMigratedSession(t, db, "session-expired", "host-1", "device-1", "workspace-1", now.Add(-time.Hour), false)
	seedMigratedSession(t, db, "session-revoked", "host-2", "device-2", "workspace-2", now.Add(time.Hour), true)
	ctx := context.Background()
	for _, device := range []string{"device-1", "device-2"} {
		if _, err := db.WorkspaceForDevice(ctx, "", device); !errors.Is(err, ErrNotFound) {
			t.Fatalf("device %q error = %v", device, err)
		}
	}
}

func TestActiveWorkspaceDeviceIDsIncludesMigratedSessions(t *testing.T) {
	db := openWorkspaceStore(t)
	now := time.Now().UTC()
	seedWorkspaceGrant(t, db, "host-1", "device-grant", "workspace-1", false)
	seedMigratedSession(t, db, "session-1", "host-2", "device-session", "workspace-1", now.Add(time.Hour), false)
	seedMigratedSession(t, db, "session-expired", "host-3", "device-expired", "workspace-1", now.Add(-time.Hour), false)
	seedMigratedSession(t, db, "session-other", "host-4", "device-other", "workspace-2", now.Add(time.Hour), false)

	devices, err := db.ActiveWorkspaceDeviceIDs(context.Background(), "workspace-1")
	if err != nil {
		t.Fatal(err)
	}
	if len(devices) != 2 || devices[0] != "device-grant" || devices[1] != "device-session" {
		t.Fatalf("devices = %#v", devices)
	}
}
