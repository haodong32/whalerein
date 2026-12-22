package store_test

import (
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

func TestForeignHostRemovalTombstoneCoverageAndBootstrapRefusal(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, workspace, originalOp = "host-removed-foreign", "workspace", "op-original-removed"
	target := &store.RemovalTarget{
		WorkspaceID: workspace, EnrollmentOperationID: originalOp, EnrollmentRevision: "2",
	}
	if err := s.RecordForeignHostRemoval(ctx, host, "rm-op-foreign", target, now); err != nil {
		t.Fatalf("record foreign host removal: %v", err)
	}
	// Replaying the same entry is idempotent; a divergent target under the
	// same removal operation id fails closed.
	if err := s.RecordForeignHostRemoval(ctx, host, "rm-op-foreign", target, now); err != nil {
		t.Fatalf("replay foreign host removal: %v", err)
	}
	if err := s.RecordForeignHostRemoval(ctx, host, "rm-op-foreign",
		&store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "other", EnrollmentRevision: "2"},
		now); !errors.Is(err, store.ErrTargetMismatch) {
		t.Fatalf("conflicting replay = %v, want ErrTargetMismatch", err)
	}
	for _, testCase := range []struct {
		name        string
		operation   string
		revision    string
		wantCovered bool
	}{
		{name: "same original operation and revision", operation: originalOp, revision: "2", wantCovered: true},
		{name: "same original operation even at higher revision", operation: originalOp, revision: "3", wantCovered: true},
		{name: "different operation at equal revision", operation: "op-other", revision: "2", wantCovered: true},
		{name: "different operation at lower revision", operation: "op-other", revision: "1", wantCovered: true},
		{name: "different operation and unparseable revision", operation: "op-other", revision: "later", wantCovered: true},
		{name: "new operation at higher revision", operation: "op-readd", revision: "3", wantCovered: false},
	} {
		t.Run(testCase.name, func(t *testing.T) {
			covered, err := s.TargetBootstrapRemovalCover(ctx, host, testCase.operation, testCase.revision)
			if err != nil || covered != testCase.wantCovered {
				t.Fatalf("coverage = %v, %v; want %v", covered, err, testCase.wantCovered)
			}
		})
	}

	// A legacy bodyless removal has no revision to prove a newer re-add and
	// must fence target bootstraps for that Host.
	if err := s.RecordForeignHostRemoval(ctx, "host-removed-bodyless", "rm-op-bodyless", nil, now); err != nil {
		t.Fatalf("record bodyless foreign removal: %v", err)
	}
	if covered, err := s.TargetBootstrapRemovalCover(ctx, "host-removed-bodyless", "op-readd", "9"); err != nil || !covered {
		t.Fatalf("bodyless coverage = %v, %v; want true", covered, err)
	}

	// The store-level guard closes the check-to-insert race: admit the delayed
	// recovery operation, then bootstrap must refuse and leave no enrollment.
	operation := bootstrapRecoveryOperation("op-delayed-recovery", "auth-delayed", host, "2")
	if _, admitted, err := s.AdmitOperation(ctx, operation); err != nil || !admitted {
		t.Fatalf("admit delayed recovery = admitted=%v err=%v", admitted, err)
	}
	if _, credential, err := s.BootstrapHostCredential(ctx, operation,
		bootstrapEnrollment(host, originalOp, "2", 4)); !errors.Is(err, store.ErrEnrollmentDisabled) || credential != "" {
		t.Fatalf("bootstrap under foreign removal = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
	}
	if _, err := s.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("refused bootstrap created an enrollment: %v", err)
	}
	recorded, err := s.Operation(ctx, operation.OperationID)
	if err != nil || recorded.Outcome != store.OperationRefused || recorded.Reason != "host_removed" {
		t.Fatalf("refused operation = %+v err=%v", recorded, err)
	}

	// A newer re-add (new original operation, higher revision) is not covered
	// and bootstraps normally in the same store.
	readd := bootstrapRecoveryOperation("op-readd-recovery", "auth-readd", host, "3")
	if _, admitted, err := s.AdmitOperation(ctx, readd); err != nil || !admitted {
		t.Fatalf("admit readd = admitted=%v err=%v", admitted, err)
	}
	enrollment, credential, err := s.BootstrapHostCredential(ctx, readd,
		bootstrapEnrollment(host, "op-readd-original", "3", 6))
	if err != nil || credential == "" {
		t.Fatalf("newer readd bootstrap = credential=%q err=%v", credential, err)
	}
	if enrollment.EnrollmentRevision != "3" || enrollment.OperationID != "op-readd-original" {
		t.Fatalf("re-added enrollment = %+v", enrollment)
	}
}

// A local removal row remains authoritative after the enrollment is evicted;
// the same bootstrap guard must fence a delayed recovery of that enrollment.
func TestLocalRemovalTombstoneFencesBootstrapAfterEviction(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, workspace, originalOp = "host-removed-local", "workspace", "op-original-local"

	enroll := bootstrapRecoveryOperation("op-local-enroll-recovery", "auth-local-enroll", host, "1")
	if _, admitted, err := s.AdmitOperation(ctx, enroll); err != nil || !admitted {
		t.Fatalf("admit initial bootstrap = admitted=%v err=%v", admitted, err)
	}
	if _, _, err := s.BootstrapHostCredential(ctx, enroll,
		bootstrapEnrollment(host, originalOp, "1", 7)); err != nil {
		t.Fatalf("initial bootstrap: %v", err)
	}
	target := &store.RemovalTarget{
		WorkspaceID: workspace, EnrollmentOperationID: originalOp, EnrollmentRevision: "1",
	}
	if _, err := s.DisableEnrollmentWithTarget(ctx, host, "rm-op-local", target, now); err != nil {
		t.Fatalf("local removal: %v", err)
	}
	if _, err := s.EvictEnrollments(ctx, []string{host}); err != nil {
		t.Fatalf("evict local enrollment: %v", err)
	}
	if _, err := s.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("evicted enrollment still present: %v", err)
	}
	if covered, err := s.TargetBootstrapRemovalCover(ctx, host, originalOp, "1"); err != nil || !covered {
		t.Fatalf("local removal coverage after eviction = %v, %v; want true", covered, err)
	}
	delayed := bootstrapRecoveryOperation("op-local-delayed", "auth-local-delayed", host, "1")
	if _, admitted, err := s.AdmitOperation(ctx, delayed); err != nil || !admitted {
		t.Fatalf("admit delayed recovery = admitted=%v err=%v", admitted, err)
	}
	if _, credential, err := s.BootstrapHostCredential(ctx, delayed,
		bootstrapEnrollment(host, originalOp, "1", 8)); !errors.Is(err, store.ErrEnrollmentDisabled) || credential != "" {
		t.Fatalf("delayed bootstrap after local eviction = credential=%q err=%v", credential, err)
	}
	if _, err := s.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("delayed bootstrap recreated evicted enrollment: %v", err)
	}
}

func TestDisableEnrollmentWithTargetDeletesOrphanedDeviceCredentialsInSQLite(t *testing.T) {
	s, db := storetest.NewSQLite(t)
	pool, err := sql.Open("sqlite", db.SQLitePath)
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	t.Cleanup(func() { _ = pool.Close() })
	ctx := context.Background()
	now := time.Now().UTC()
	const host, otherHost, orphanDevice, sharedDevice = "host-remove-sql", "host-other-sql", "dev-orphan", "dev-shared"

	enroll := bootstrapRecoveryOperation("op-remove-sql-enroll", "auth-remove-sql", host, "1")
	if _, admitted, err := s.AdmitOperation(ctx, enroll); err != nil || !admitted {
		t.Fatalf("admit enroll = admitted=%v err=%v", admitted, err)
	}
	if _, _, err := s.BootstrapHostCredential(ctx, enroll,
		bootstrapEnrollment(host, "op-remove-sql-orig", "1", 9)); err != nil {
		t.Fatalf("bootstrap host: %v", err)
	}

	if _, err := pool.ExecContext(ctx, `INSERT INTO hosts(host_id, created_at) VALUES (?1, ?2)`, otherHost, now); err != nil {
		t.Fatalf("insert other host: %v", err)
	}
	for _, dev := range []string{orphanDevice, sharedDevice} {
		if _, err := pool.ExecContext(ctx, `INSERT INTO devices(device_id, public_key_fingerprint, created_at) VALUES (?1, ?2, ?3)`, dev, "fp-"+dev, now); err != nil {
			t.Fatalf("insert device %s: %v", dev, err)
		}
		if _, err := pool.ExecContext(ctx, `INSERT INTO device_credentials(auth_hash, device_id, created_at) VALUES (?1, ?2, ?3)`, []byte("hash-"+dev), dev, now); err != nil {
			t.Fatalf("insert credential %s: %v", dev, err)
		}
		if _, err := pool.ExecContext(ctx, `INSERT INTO grants(host_id, device_id, created_at) VALUES (?1, ?2, ?3)`, host, dev, now); err != nil {
			t.Fatalf("insert grant %s: %v", dev, err)
		}
	}
	if _, err := pool.ExecContext(ctx, `INSERT INTO grants(host_id, device_id, created_at) VALUES (?1, ?2, ?3)`, otherHost, sharedDevice, now); err != nil {
		t.Fatalf("insert other grant: %v", err)
	}

	target := &store.RemovalTarget{
		WorkspaceID: "workspace", EnrollmentOperationID: "op-remove-sql-orig", EnrollmentRevision: "1",
	}
	disabled, err := s.DisableEnrollmentWithTarget(ctx, host, "rm-op-sql", target, now)
	if err != nil {
		t.Fatalf("DisableEnrollmentWithTarget failed in SQLite: %v", err)
	}
	if len(disabled.Revocations) != 2 {
		t.Fatalf("revocations = %v, want 2 devices", disabled.Revocations)
	}

	var orphanCount, sharedCount int
	if err := pool.QueryRowContext(ctx, `SELECT count(*) FROM device_credentials WHERE device_id = ?1`, orphanDevice).Scan(&orphanCount); err != nil {
		t.Fatalf("count orphan credential: %v", err)
	}
	if err := pool.QueryRowContext(ctx, `SELECT count(*) FROM device_credentials WHERE device_id = ?1`, sharedDevice).Scan(&sharedCount); err != nil {
		t.Fatalf("count shared credential: %v", err)
	}
	if orphanCount != 0 || sharedCount != 1 {
		t.Fatalf("credentials after removal: orphan=%d shared=%d, want 0 and 1", orphanCount, sharedCount)
	}
}
