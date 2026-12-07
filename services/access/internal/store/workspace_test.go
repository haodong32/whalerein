package store

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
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
		(host_id, workspace_id, enrollment_revision, host_signing_public_key, host_noise_public_key,
		 broker_credential_hash, operation_id, state)
		VALUES ($1, $2, '1', X'', X'', X'', $1, 'enrollment_ready')`, hostID, workspace); err != nil {
		t.Fatal(err)
	}
	revokedAt := any(nil)
	if revoked {
		revokedAt = int64(1_700_000_000_000)
	}
	if _, err := db.db.Exec(ctx, `INSERT INTO grants
		(host_id, device_id, grant_generation, enrollment_generation, revoked_at)
		VALUES ($1, $2, 1, 1, $3)`, hostID, deviceID, revokedAt); err != nil {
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
