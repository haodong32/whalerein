package store

import (
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"
)

func TestWorkspaceSessionAuthorizesMigratedHostWithoutLocalGrants(t *testing.T) {
	ctx := context.Background()
	data, err := Open(ctx, t.TempDir()+"/access.db")
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}

	now := time.Now().UTC().Truncate(time.Millisecond)
	for _, host := range []struct {
		id, workspace, state string
	}{
		{"host-ready", "ws-1", "enrollment_ready"},
		{"host-pending", "ws-1", "enrollment_pending"},
		{"host-other-ws", "ws-2", "enrollment_ready"},
	} {
		if _, err := data.EnsureHost(ctx, host.id); err != nil {
			t.Fatal(err)
		}
		if _, err := data.db.Exec(ctx, `
			INSERT INTO external_enrollments
				(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
				 host_pq_public_key, relay_credential_hash, operation_id, state)
			VALUES (?1, ?2, '1', 1, X'', X'', X'', ?1, ?3)`,
			host.id, host.workspace, host.state); err != nil {
			t.Fatal(err)
		}
	}

	digest := sha256.Sum256([]byte("permit-token"))
	perm := DeviceSession{
		ID:                "sess-1",
		WorkspaceID:       "ws-1",
		RegionID:          "ap-east-1",
		DeviceID:          "dev-1",
		KeyFingerprint:    "fp-1",
		AuthorityRevision: "rev-1",
		CredentialHash:    digest[:],
		Revision:          1,
		ExpiresAt:         now.Add(time.Hour),
	}
	if err := data.AdmitDeviceSession(ctx, perm, now); err != nil {
		t.Fatal(err)
	}

	// DeviceSessionHosts authorizes only the ready host in the same workspace,
	// with zero rows in grants or pairing_outcomes.
	hosts, err := data.DeviceSessionHosts(ctx, perm)
	if err != nil {
		t.Fatalf("DeviceSessionHosts: %v", err)
	}
	if !hosts["host-ready"] || hosts["host-pending"] || hosts["host-other-ws"] {
		t.Fatalf("unexpected hosts: %+v", hosts)
	}

	// AdmissionGrantFor falls back to the active workspace session.
	grant, err := data.AdmissionGrantFor(ctx, "host-ready", "dev-1")
	if err != nil || !grant.Active || grant.EnrollmentGeneration != 1 {
		t.Fatalf("AdmissionGrantFor(host-ready) = %+v, err=%v", grant, err)
	}
	if _, err := data.AdmissionGrantFor(ctx, "host-other-ws", "dev-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound for other workspace, got %v", err)
	}

	// ListAuthorizedHosts includes the migrated workspace host.
	listed, err := data.ListAuthorizedHosts(ctx, "dev-1")
	if err != nil || len(listed) != 1 || listed[0].HostID != "host-ready" {
		t.Fatalf("ListAuthorizedHosts = %+v, err=%v", listed, err)
	}

	// Explicit external device revocation fences the migrated host immediately.
	if _, err := data.db.Exec(ctx, `
		INSERT INTO external_device_revocations (host_id, device_id, revoked_at, generation)
		VALUES ('host-ready', 'dev-1', 1, 1)`); err != nil {
		t.Fatal(err)
	}
	hosts, err = data.DeviceSessionHosts(ctx, perm)
	if err != nil {
		t.Fatalf("DeviceSessionHosts after revocation: %v", err)
	}
	if hosts["host-ready"] {
		t.Fatalf("revoked device must not be authorized: %+v", hosts)
	}
	if _, err := data.AdmissionGrantFor(ctx, "host-ready", "dev-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound after revocation, got %v", err)
	}

	// EvictEnrollments deletes migrated-away rows cleanly.
	evicted, err := data.EvictEnrollments(ctx, []string{"host-ready", "host-missing"})
	if err != nil || evicted != 1 {
		t.Fatalf("EvictEnrollments = %d, err=%v", evicted, err)
	}
	if _, err := data.Enrollment(ctx, "host-ready"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected evicted host to be removed, got %v", err)
	}

	// A foreign device revocation tombstone recorded BEFORE a Host migrates
	// onto this node fences the revoked device immediately once the Host enrolls.
	if err := data.RecordForeignDeviceRevocation(ctx, "host-future", "dev-1", now); err != nil {
		t.Fatalf("RecordForeignDeviceRevocation: %v", err)
	}
	if _, err := data.EnsureHost(ctx, "host-future"); err != nil {
		t.Fatal(err)
	}
	if _, err := data.db.Exec(ctx, `
		INSERT INTO external_enrollments
			(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
			 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES ('host-future', 'ws-1', '2', 2, X'', X'', X'', 'op-future', 'enrollment_ready')`); err != nil {
		t.Fatal(err)
	}
	allowed, err := data.DeviceSessionAllowsHost(ctx, perm, "host-future")
	if err != nil || allowed {
		t.Fatalf("foreign tombstone did not fence migrated host: allowed=%v err=%v", allowed, err)
	}
	if _, err := data.AdmissionGrantFor(ctx, "host-future", "dev-1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound for tombstoned migrated host, got %v", err)
	}
	if _, err := data.StalePayloadScopes(ctx, 10); err != nil {
		t.Fatalf("StalePayloadScopes failed on SQLite: %v", err)
	}
}
