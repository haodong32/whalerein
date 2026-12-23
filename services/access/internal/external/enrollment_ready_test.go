package external

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// HostReady records the operation outcome as enrollment_ready while the
// enrollment moves to ready. The enrollment replay contract still requires an
// exact retry of the same authorization to return the recorded ready status and
// no second credential; it must not look like an unresolved pending operation.
func TestEnrollHostReplaysEnrollmentReadyAsCommitted(t *testing.T) {
	h := newHarness(t)
	request := h.data.request
	hostID := request.GetHostId()
	h.data.operations["op-1"] = store.ExternalOperation{
		OperationID:     "op-1",
		AuthorizationID: request.GetAuthorization().GetAuthorizationId(),
		PayloadDigest:   Digest(request),
		Outcome:         "enrollment_ready",
	}
	h.data.enrollments[hostID] = store.ExternalEnrollment{
		HostID:               hostID,
		WorkspaceID:          "ws-fixture-1",
		EnrollmentRevision:   "1",
		OperationID:          "op-1",
		State:                "enrollment_ready",
		HostSigningPublicKey: request.GetHostSigningPublicKey(),
	}

	response, err := h.service.EnrollHost(context.Background(), request)
	if err != nil {
		t.Fatalf("replaying a ready enrollment = %v, want recorded status", err)
	}
	if response.GetCredential() != nil {
		t.Fatal("a ready replay must not issue another credential")
	}
	if response.GetStatus().GetState() != whalereinv1.EnrollmentState_enrollment_ready {
		t.Fatalf("replay state = %v, want enrollment_ready", response.GetStatus().GetState())
	}
}

// The operation status wire outcome vocabulary is admitted, committed,
// refused, expired, fenced, absent or pending. An enrollment that recorded
// enrollment_ready after HostReady is committed, not pending.
func TestOperationStatusTreatsEnrollmentReadyAsCommitted(t *testing.T) {
	h := newHarness(t)
	h.data.operations["op-ready"] = store.ExternalOperation{
		OperationID: "op-ready",
		HostID:      "host-1",
		Outcome:     "enrollment_ready",
	}
	status, err := h.service.OperationStatus(context.Background(), "op-ready")
	if err != nil {
		t.Fatal(err)
	}
	if status.GetState() != whalereinv1.OperationState_operation_committed {
		t.Fatalf("ready operation state = %v, want committed", status.GetState())
	}
	if status.GetOutcome() != store.OperationCommitted {
		t.Fatalf("ready operation outcome = %q, want %q", status.GetOutcome(), store.OperationCommitted)
	}
}

// A removed Host records its enrollment operation as enrollment_disabled.
// Retrying that old authorization must report the disabled enrollment refusal
// and must never look like an unresolved pending operation.
func TestEnrollHostRefusesEnrollmentDisabledOutcome(t *testing.T) {
	h := newHarness(t)
	request := h.data.request
	hostID := request.GetHostId()
	h.data.operations["op-1"] = store.ExternalOperation{
		OperationID:     "op-1",
		AuthorizationID: request.GetAuthorization().GetAuthorizationId(),
		PayloadDigest:   Digest(request),
		Outcome:         "enrollment_disabled",
	}
	h.data.enrollments[hostID] = store.ExternalEnrollment{
		HostID:             hostID,
		WorkspaceID:        "ws-fixture-1",
		EnrollmentRevision: "1",
		OperationID:        "op-1",
		State:              "enrollment_disabled",
	}
	if _, err := h.service.EnrollHost(context.Background(), request); !errors.Is(err, ErrEnrollmentDisabled) {
		t.Fatalf("disabled enrollment replay = %v, want %v", err, ErrEnrollmentDisabled)
	}
}

func TestOperationStatusTreatsEnrollmentDisabledAsRefused(t *testing.T) {
	h := newHarness(t)
	h.data.operations["op-disabled"] = store.ExternalOperation{
		OperationID: "op-disabled",
		HostID:      "host-1",
		Outcome:     "enrollment_disabled",
	}
	status, err := h.service.OperationStatus(context.Background(), "op-disabled")
	if err != nil {
		t.Fatal(err)
	}
	if status.GetState() != whalereinv1.OperationState_operation_refused {
		t.Fatalf("disabled operation state = %v, want refused", status.GetState())
	}
	if status.GetOutcome() != store.OperationRefused {
		t.Fatalf("disabled operation outcome = %q, want %q", status.GetOutcome(), store.OperationRefused)
	}
	if status.GetReason() != "enrollment_disabled" {
		t.Fatalf("disabled operation reason = %q, want enrollment_disabled", status.GetReason())
	}
}

// An enrollment admission that committed before the mutation (crash or
// transient failure) must be recoverable by retrying the exact authorization.
// The retry completes the mutation and delivers the credential once; a later
// retry is a credential-free replay.
func TestEnrollHostRecoversAnAdmittedOperationOnRetry(t *testing.T) {
	h := newHarness(t)
	ctx := context.Background()
	request := h.data.request
	auth := request.GetAuthorization()
	operation := store.ExternalOperation{
		OperationID:                operationIDFor(auth),
		AuthorizationID:            auth.GetAuthorizationId(),
		Purpose:                    PurposeHostEnrollment,
		WorkspaceID:                auth.GetWorkspaceId(),
		RegionID:                   auth.GetRegionId(),
		HostID:                     request.GetHostId(),
		PayloadDigest:              Digest(request),
		State:                      "operation_admitted",
		EnrollmentRevision:         auth.GetEnrollmentRevision(),
		ExpectedWorkspaceID:        auth.GetWorkspaceId(),
		ExpectedEnrollmentRevision: auth.GetExpectedRevision(),
	}
	if _, admitted, err := h.data.AdmitOperation(ctx, operation); err != nil || !admitted {
		t.Fatalf("admit operation = admitted %v err %v", admitted, err)
	}

	response, err := h.service.EnrollHost(ctx, request)
	if err != nil {
		t.Fatalf("retrying an admitted operation = %v, want completion", err)
	}
	if response.GetCredential() == nil {
		t.Fatal("the completing retry must deliver the credential once")
	}
	if response.GetStatus().GetState() != whalereinv1.EnrollmentState_enrollment_pending {
		t.Fatalf("completed enrollment state = %v, want enrollment_pending", response.GetStatus().GetState())
	}

	replay, err := h.service.EnrollHost(ctx, request)
	if err != nil {
		t.Fatalf("replay after completion = %v", err)
	}
	if replay.GetCredential() != nil {
		t.Fatal("a replay after completion must not deliver a second credential")
	}
}
