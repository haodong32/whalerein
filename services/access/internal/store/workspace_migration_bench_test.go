package store

import (
	"context"
	"crypto/sha256"
	"fmt"
	"testing"
	"time"
)

func BenchmarkWorkspaceSessionAuthMigratedHost(b *testing.B) {
	ctx := context.Background()
	data, err := Open(ctx, b.TempDir()+"/access.db")
	if err != nil {
		b.Fatal(err)
	}
	defer data.Close()
	if err := data.MigrateSQLite(ctx); err != nil {
		b.Fatal(err)
	}

	now := time.Now().UTC().Truncate(time.Millisecond)
	for i := 0; i < 100; i++ {
		hostID := fmt.Sprintf("host-%03d", i)
		wsID := fmt.Sprintf("ws-%02d", i%10)
		if _, err := data.EnsureHost(ctx, hostID); err != nil {
			b.Fatal(err)
		}
		if _, err := data.db.Exec(ctx, `
			INSERT INTO external_enrollments
				(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
				 host_pq_public_key, relay_credential_hash, operation_id, state)
			VALUES (?1, ?2, '1', 1, X'', X'', X'', ?1, 'enrollment_ready')`,
			hostID, wsID); err != nil {
			b.Fatal(err)
		}
	}

	digest := sha256.Sum256([]byte("permit-token"))
	perm := DeviceSession{
		ID: "sess-1", WorkspaceID: "ws-00", RegionID: "ap-east-1",
		DeviceID: "dev-1", KeyFingerprint: "fp-1", AuthorityRevision: "rev-1",
		CredentialHash: digest[:], Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := data.AdmitDeviceSession(ctx, perm, now); err != nil {
		b.Fatal(err)
	}

	b.Run("DeviceSessionHosts_100Hosts", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			hosts, err := data.DeviceSessionHosts(ctx, perm)
			if err != nil || len(hosts) != 10 {
				b.Fatalf("hosts=%d err=%v", len(hosts), err)
			}
		}
	})

	b.Run("DeviceSessionAllowsHost_PointCheck", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			ok, err := data.DeviceSessionAllowsHost(ctx, perm, "host-000")
			if err != nil || !ok {
				b.Fatalf("ok=%v err=%v", ok, err)
			}
		}
	})

	b.Run("ListEnrollments_100Hosts", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			list, err := data.ListEnrollments(ctx)
			if err != nil || len(list) != 100 {
				b.Fatalf("len=%d err=%v", len(list), err)
			}
		}
	})

	b.Run("AdmissionGrantFor_MigratedFallback", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			grant, err := data.AdmissionGrantFor(ctx, "host-000", "dev-1")
			if err != nil || !grant.Active {
				b.Fatalf("grant=%+v err=%v", grant, err)
			}
		}
	})
}
