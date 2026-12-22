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

func bootstrapRecoveryOperation(operationID, authorizationID, hostID, revision string) store.ExternalOperation {
	return store.ExternalOperation{
		OperationID: operationID, AuthorizationID: authorizationID,
		Purpose: "host_credential_recovery", WorkspaceID: "workspace", RegionID: "region",
		HostID: hostID, PayloadDigest: []byte("recovery-payload"),
		State: "operation_admitted", EnrollmentRevision: revision,
		ExpectedWorkspaceID: "workspace", ExpectedEnrollmentRevision: revision,
	}
}

func bootstrapEnrollment(hostID, originalOperationID, revision string, key byte) store.ExternalEnrollment {
	return store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: "workspace", EnrollmentRevision: revision,
		OperationID:          originalOperationID,
		HostSigningPublicKey: bytes.Repeat([]byte{key}, 32),
		HostPqPublicKey:      bytes.Repeat([]byte{key + 1}, 64),
	}
}

// A target recovery bootstrap must install one credential and keep the original
// enrollment operation id while keying the credential and operation fencing by
// the fresh recovery operation. Replays and conflicting bootstrap attempts must
// never mint a second credential or overwrite a different binding.
func TestBootstrapHostCredentialPreservesOriginalOperationAndFencesConflicts(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, revision = "host-target", "2"
	// A revocation that arrived while the Host was only enrolled on another
	// node is stored as a generation-0 foreign tombstone. Bootstrapping the
	// target enrollment must preserve it so the revoked Device stays fenced.
	if err := s.RecordForeignDeviceRevocation(ctx, host, "device-revoked", now); err != nil {
		t.Fatalf("record foreign device revocation: %v", err)
	}

	operation := bootstrapRecoveryOperation("op-recovery-1", "auth-recovery-1", host, revision)
	if _, admitted, err := s.AdmitOperation(ctx, operation); err != nil || !admitted {
		t.Fatalf("admit recovery operation = admitted=%v err=%v", admitted, err)
	}
	bootstrap := bootstrapEnrollment(host, "op-original-enrollment", revision, 3)
	enrollment, credential, err := s.BootstrapHostCredential(ctx, operation, bootstrap)
	if err != nil {
		t.Fatalf("bootstrap target credential: %v", err)
	}
	if credential == "" {
		t.Fatal("bootstrap delivered no credential")
	}
	if enrollment.OperationID != "op-original-enrollment" ||
		enrollment.CurrentCredentialOperationID != "op-recovery-1" ||
		enrollment.EnrollmentRevision != revision ||
		enrollment.CredentialGeneration != 1 || enrollment.State != "enrollment_pending" {
		t.Fatalf("unexpected bootstrapped enrollment: %+v", enrollment)
	}
	relay, err := s.HostRelayCredential(ctx, host)
	if err != nil {
		t.Fatalf("load relay credential: %v", err)
	}
	if want := sha256.Sum256([]byte(credential)); !bytes.Equal(relay.RelayCredentialHash, want[:]) {
		t.Fatal("bootstrap did not persist the delivered credential hash")
	}
	snapshots, err := s.ListCloudDeviceGrantSnapshots(ctx)
	if err != nil {
		t.Fatalf("list grant snapshots: %v", err)
	}
	fenced := 0
	for _, snapshot := range snapshots {
		if snapshot.HostID == host && snapshot.DeviceID == "device-revoked" {
			fenced++
			if snapshot.State != "revoked" || snapshot.Confirmed {
				t.Fatalf("foreign tombstone did not survive bootstrap: %+v", snapshot)
			}
		}
	}
	if fenced != 1 {
		t.Fatalf("foreign tombstone snapshots = %d, want 1", fenced)
	}
	if state, err := s.CloudDeviceGrantStatus(ctx, "workspace", host, "device-revoked"); err != nil || state != "revoked" {
		t.Fatalf("foreign tombstone after bootstrap = %q err=%v, want revoked", state, err)
	}
	recorded, err := s.Operation(ctx, "op-recovery-1")
	if err != nil {
		t.Fatalf("load recovery operation: %v", err)
	}
	if recorded.Outcome != store.OperationCommitted || !recorded.CredentialIssued ||
		recorded.CredentialGeneration != 1 || recorded.CredentialOperationID != "op-recovery-1" {
		t.Fatalf("unexpected committed recovery operation: %+v", recorded)
	}

	// Same-operation replay returns the recorded enrollment and no credential.
	replayed, replayCredential, err := s.BootstrapHostCredential(ctx, operation, bootstrap)
	if err != nil || replayCredential != "" || replayed.OperationID != enrollment.OperationID {
		t.Fatalf("bootstrap replay = enrollment=%+v credential=%q err=%v", replayed, replayCredential, err)
	}
	if replayed.CredentialGeneration != 1 {
		t.Fatalf("bootstrap replay rotated the credential generation to %d", replayed.CredentialGeneration)
	}

	// A different recovery operation for the same original binding may rotate
	// the credential under the Host lock, preserving the original operation.
	next := bootstrapRecoveryOperation("op-recovery-2", "auth-recovery-2", host, revision)
	next.PayloadDigest = []byte("recovery-payload-2")
	if _, admitted, err := s.AdmitOperation(ctx, next); err != nil || !admitted {
		t.Fatalf("admit second recovery operation = admitted=%v err=%v", admitted, err)
	}
	rotated, rotatedCredential, err := s.BootstrapHostCredential(ctx, next, bootstrap)
	if err != nil || rotatedCredential == "" {
		t.Fatalf("rotate bootstrapped credential = credential=%q err=%v", rotatedCredential, err)
	}
	if rotated.OperationID != "op-original-enrollment" ||
		rotated.CurrentCredentialOperationID != "op-recovery-2" ||
		rotated.CredentialGeneration != 2 {
		t.Fatalf("unexpected rotated bootstrap enrollment: %+v", rotated)
	}

	// A recovery authorization naming another original operation must never
	// overwrite the existing binding; the refusal is journaled.
	conflict := bootstrapRecoveryOperation("op-recovery-3", "auth-recovery-3", host, revision)
	conflict.PayloadDigest = []byte("recovery-payload-3")
	if _, admitted, err := s.AdmitOperation(ctx, conflict); err != nil || !admitted {
		t.Fatalf("admit conflicting recovery operation = admitted=%v err=%v", admitted, err)
	}
	other := bootstrapEnrollment(host, "op-original-other", revision, 3)
	if _, credential, err := s.BootstrapHostCredential(ctx, conflict, other); !errors.Is(err, store.ErrConflict) || credential != "" {
		t.Fatalf("conflicting bootstrap = credential=%q err=%v, want ErrConflict", credential, err)
	}
	recorded, err = s.Operation(ctx, "op-recovery-3")
	if err != nil || recorded.Outcome != store.OperationRefused {
		t.Fatalf("conflicting recovery operation was not refused: %+v err=%v", recorded, err)
	}
	if current, err := s.Enrollment(ctx, host); err != nil ||
		current.OperationID != "op-original-enrollment" ||
		current.CurrentCredentialOperationID != "op-recovery-2" ||
		current.CredentialGeneration != 2 {
		t.Fatalf("conflicting bootstrap changed the binding: %+v err=%v", current, err)
	}

	// A disabled enrollment cannot be bootstrapped over.
	disabledHost := "host-target-disabled"
	first := bootstrapEnrollment(disabledHost, "op-disabled-original", "1", 5)
	disabledOp := bootstrapRecoveryOperation("op-disabled-recovery", "auth-disabled-recovery", disabledHost, "1")
	if _, admitted, err := s.AdmitOperation(ctx, disabledOp); err != nil || !admitted {
		t.Fatalf("admit disabled-host recovery = admitted=%v err=%v", admitted, err)
	}
	if _, _, err := s.BootstrapHostCredential(ctx, disabledOp, first); err != nil {
		t.Fatalf("bootstrap disabled-host enrollment: %v", err)
	}
	if _, err := s.DisableEnrollmentWithTarget(ctx, disabledHost, "op-remove-disabled", nil, now); err != nil {
		t.Fatalf("disable bootstrapped enrollment: %v", err)
	}
	overDisabled := bootstrapRecoveryOperation("op-over-disabled", "auth-over-disabled", disabledHost, "1")
	if _, admitted, err := s.AdmitOperation(ctx, overDisabled); err != nil || !admitted {
		t.Fatalf("admit over-disabled recovery = admitted=%v err=%v", admitted, err)
	}
	if _, credential, err := s.BootstrapHostCredential(ctx, overDisabled, first); !errors.Is(err, store.ErrEnrollmentDisabled) || credential != "" {
		t.Fatalf("bootstrap over disabled enrollment = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
	}
}
