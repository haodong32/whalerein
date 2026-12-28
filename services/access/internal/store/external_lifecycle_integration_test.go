package store_test

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A Host removed through the legacy bodyless entry keeps its identity: a fresh
// Cloud authorization with a strictly higher revision and the same binding
// re-enables the enrollment instead of creating a second generation.
func TestEnrollHostReenablesBodylessRemovedHostAtHigherRevision(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, workspace, originalOperation = "host-reenabled", "workspace", "op-enroll-original"

	enrollCloudHost(t, s, workspace, host, "1", originalOperation, now)
	if _, err := s.DisableEnrollment(ctx, host, now); err != nil {
		t.Fatalf("disable enrollment: %v", err)
	}
	disabled, err := s.Enrollment(ctx, host)
	if err != nil || disabled.DisabledAt == nil || disabled.State != "enrollment_disabled" {
		t.Fatalf("removal did not disable the enrollment: %+v err=%v", disabled, err)
	}

	// The re-enable must present the same workspace and Host keys; only the
	// revision may advance.
	reenroll := store.ExternalOperation{
		OperationID: "op-enroll-reenable", AuthorizationID: "auth-enroll-reenable",
		Purpose: "host_enrollment", WorkspaceID: workspace, RegionID: "region",
		HostID: host, PayloadDigest: []byte{2}, EnrollmentRevision: "2",
	}
	enrollment, credential, reenabled, err := s.EnrollHost(ctx, reenroll, store.ExternalEnrollment{
		HostID: host, WorkspaceID: workspace, EnrollmentRevision: "2",
		HostSigningPublicKey: bytes.Repeat([]byte{3}, 32), HostPqPublicKey: bytes.Repeat([]byte{1}, 32),
	})
	if err != nil || !reenabled || credential == "" {
		t.Fatalf("re-enable = enrollment=%+v credential=%q reenabled=%v err=%v",
			enrollment, credential, reenabled, err)
	}
	if enrollment.OperationID != "op-enroll-reenable" || enrollment.EnrollmentRevision != "2" ||
		enrollment.DisabledAt != nil || enrollment.State != "enrollment_pending" {
		t.Fatalf("re-enabled enrollment = %+v", enrollment)
	}
	if enrollment.CredentialGeneration != disabled.CredentialGeneration+1 {
		t.Fatalf("re-enable kept credential generation %d, want %d",
			enrollment.CredentialGeneration, disabled.CredentialGeneration+1)
	}
	recorded, err := s.Operation(ctx, "op-enroll-reenable")
	if err != nil || recorded.Outcome != store.OperationCommitted || !recorded.CredentialIssued {
		t.Fatalf("re-enable operation = %+v err=%v", recorded, err)
	}
}

// A targeted recovery bootstrap must not resurrect an enrollment that is still
// disabled: a higher revision starts a new generation only through a fresh
// Cloud enrollment, so the bootstrap is refused and journaled without mutating
// the existing binding.
func TestBootstrapHostCredentialRefusesDisabledEnrollment(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, workspace, originalOperation = "host-disabled", "workspace", "op-enroll-original"

	enrollCloudHost(t, s, workspace, host, "2", originalOperation, now)
	before, err := s.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("load enrollment: %v", err)
	}
	target := &store.RemovalTarget{
		WorkspaceID: workspace, EnrollmentOperationID: originalOperation, EnrollmentRevision: "2",
	}
	if _, err := s.DisableEnrollmentWithTarget(ctx, host, "rm-op-disabled", target, now); err != nil {
		t.Fatalf("targeted removal: %v", err)
	}

	operation := bootstrapRecoveryOperation("op-recovery-disabled", "auth-recovery-disabled", host, "3")
	if _, admitted, err := s.AdmitOperation(ctx, operation); err != nil || !admitted {
		t.Fatalf("admit recovery operation = admitted=%v err=%v", admitted, err)
	}
	if _, credential, err := s.BootstrapHostCredential(ctx, operation,
		bootstrapEnrollment(host, "op-original-readd", "3", 9)); !errors.Is(err, store.ErrEnrollmentDisabled) || credential != "" {
		t.Fatalf("bootstrap of disabled enrollment = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
	}
	recorded, err := s.Operation(ctx, "op-recovery-disabled")
	if err != nil || recorded.Outcome != store.OperationRefused || recorded.Reason != "enrollment_disabled" {
		t.Fatalf("refused bootstrap operation = %+v err=%v", recorded, err)
	}
	after, err := s.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("reload enrollment: %v", err)
	}
	if after.OperationID != before.OperationID ||
		after.CurrentCredentialOperationID != before.CurrentCredentialOperationID ||
		after.CredentialGeneration != before.CredentialGeneration ||
		after.DisabledAt == nil {
		t.Fatalf("refused bootstrap changed the binding: before=%+v after=%+v", before, after)
	}
}

// An exact-grant revocation for a Device that this node never admitted is an
// idempotent no-op: the missing row must not become a scan error, and the
// caller's fence must not run without a matched grant.
func TestRevokeExactGrantForUnknownDeviceIsANoOp(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()

	revoked, err := s.RevokeExactGrant(ctx, "host-missing", "device-missing", "grant-missing", 1, now, func() {
		t.Fatal("fence ran for an unmatched grant")
	})
	if err != nil || revoked {
		t.Fatalf("revoke unknown device = revoked=%v err=%v, want false nil", revoked, err)
	}
	if covered, err := s.TargetBootstrapRemovalCover(ctx, "", "op-missing", "1"); err != nil || covered {
		t.Fatalf("empty-host removal cover = covered=%v err=%v, want false nil", covered, err)
	}
}
