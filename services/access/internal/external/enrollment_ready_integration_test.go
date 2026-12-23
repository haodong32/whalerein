package external_test

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/json"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// A lost enrollment reply must be recoverable even after HostReady has
// advanced the enrollment. The same authorization and payload return the
// recorded ready status and no second credential; they must not degrade into
// an unresolved pending operation once readiness was recorded.
func TestEnrollmentReplayAfterHostReadyReturnsTheRecordedReadyStatus(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	const (
		host        = "host-ready-replay"
		workspace   = "ws-fixture-1"
		operationID = "op-ready-replay"
	)
	status, first := h.enroll(t, host, workspace, operationID, now, now.Add(5*time.Minute))
	if status != http.StatusOK || first.GetCredential() == nil {
		t.Fatalf("initial enrollment = %d credential=%v", status, first.GetCredential() != nil)
	}
	if _, advanced, err := h.data.MarkEnrollmentReady(context.Background(), host, now.Add(time.Second)); err != nil || !advanced {
		t.Fatalf("mark enrollment ready = advanced %v err %v", advanced, err)
	}

	status, replayed := h.enroll(t, host, workspace, operationID, now, now.Add(5*time.Minute))
	if status != http.StatusOK {
		t.Fatalf("replay after HostReady = HTTP %d, want 200", status)
	}
	if replayed == nil {
		t.Fatal("replay after HostReady returned no response")
	}
	if replayed.GetCredential() != nil {
		t.Fatal("replay after HostReady delivered a second credential")
	}
	if replayed.GetStatus().GetState() != whalereinv1.EnrollmentState_enrollment_ready {
		t.Fatalf("replay state = %v, want enrollment_ready", replayed.GetStatus().GetState())
	}

	status, payload := h.get(t, "/v1/operations/"+operationID, adminToken)
	if status != http.StatusOK {
		t.Fatalf("operation status = HTTP %d, want 200", status)
	}
	var progress map[string]any
	if err := json.Unmarshal(payload, &progress); err != nil {
		t.Fatal(err)
	}
	if progress["state"] != "operation_committed" || progress["outcome"] != "committed" {
		t.Fatalf("ready operation progress = %v, want committed", progress)
	}
}

// prepareEnrollmentRequest builds the same signed enrollment request the
// harness enroll helper would post, without committing it.
func prepareEnrollmentRequest(t *testing.T, h harness, hostID, workspace, operationID string, issuedAt, expiresAt time.Time) *whalereinv1.HostEnrollmentRequest {
	t.Helper()
	signingPublic, signingPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	noisePublic := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(noisePublic); err != nil {
		t.Fatal(err)
	}
	authorization := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    "auth-" + operationID,
		Purpose:            external.PurposeHostEnrollment,
		WorkspaceId:        workspace,
		RegionId:           regionID,
		OperationId:        operationID,
		EnrollmentRevision: "1",
		Precondition:       "initial_enrollment",
		HostId:             hostID,
		HostPublicKeys:     [][]byte{signingPublic, noisePublic},
		IssuedAtUnixMs:     issuedAt.UnixMilli(),
		ExpiresAtUnixMs:    expiresAt.UnixMilli(),
		Nonce:              []byte("0123456789abcdef"),
	})
	request := &whalereinv1.HostEnrollmentRequest{
		Authorization:        authorization,
		OperationId:          operationID,
		HostId:               hostID,
		HostSigningPublicKey: signingPublic,
		HostPqPublicKey:      noisePublic,
	}
	request.ProofSignature = ed25519.Sign(signingPrivate,
		[]byte(independentEnrollmentProofInput(authorization, operationID, signingPublic)))
	return request
}

// An admission committed before the enrollment mutation (crash or transient
// failure) must remain recoverable: an exact retry completes the mutation,
// delivers the credential once, and a later retry is a credential-free replay.
func TestAdmittedEnrollmentOperationIsCompletedByRetry(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	const (
		host        = "host-admitted-replay"
		workspace   = "ws-fixture-1"
		operationID = "op-admitted-replay"
	)
	request := prepareEnrollmentRequest(t, h, host, workspace, operationID, now, now.Add(5*time.Minute))
	auth := request.GetAuthorization()
	expires := time.UnixMilli(auth.GetExpiresAtUnixMs()).UTC()
	operation := store.ExternalOperation{
		OperationID:                operationID,
		AuthorizationID:            auth.GetAuthorizationId(),
		Purpose:                    external.PurposeHostEnrollment,
		WorkspaceID:                workspace,
		RegionID:                   regionID,
		HostID:                     host,
		PayloadDigest:              external.Digest(request),
		State:                      "operation_admitted",
		EnrollmentRevision:         auth.GetEnrollmentRevision(),
		AuthorizationExpiresAt:     &expires,
		ExpectedWorkspaceID:        workspace,
		ExpectedEnrollmentRevision: auth.GetExpectedRevision(),
	}
	if _, admitted, err := h.data.AdmitOperation(context.Background(), operation); err != nil || !admitted {
		t.Fatalf("admit operation = admitted %v err %v", admitted, err)
	}

	status, completed := h.post(t, request)
	if status != http.StatusOK {
		t.Fatalf("retry of an admitted operation = HTTP %d, want 200", status)
	}
	if completed.GetCredential() == nil {
		t.Fatal("the completing retry must deliver the credential once")
	}
	if completed.GetStatus().GetState() != whalereinv1.EnrollmentState_enrollment_pending {
		t.Fatalf("completed state = %v, want enrollment_pending", completed.GetStatus().GetState())
	}

	status, replayed := h.post(t, request)
	if status != http.StatusOK || replayed.GetCredential() != nil {
		t.Fatalf("replay after completion = HTTP %d credential=%v, want 200 without credential",
			status, replayed.GetCredential() != nil)
	}
	status, payload := h.get(t, "/v1/operations/"+operationID, adminToken)
	if status != http.StatusOK {
		t.Fatalf("operation status = HTTP %d, want 200", status)
	}
	var progress map[string]any
	if err := json.Unmarshal(payload, &progress); err != nil {
		t.Fatal(err)
	}
	if progress["state"] != "operation_committed" || progress["outcome"] != "committed" {
		t.Fatalf("operation progress = %v, want committed", progress)
	}
}

// After a Host removal, retrying the original enrollment authorization must
// answer the recorded disabled refusal, not an unresolved pending operation.
func TestEnrollmentReplayAfterRemovalIsRefusedDisabled(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	const (
		host        = "host-disabled-replay"
		workspace   = "ws-fixture-1"
		operationID = "op-disabled-replay"
	)
	status, first := h.enroll(t, host, workspace, operationID, now, now.Add(5*time.Minute))
	if status != http.StatusOK || first.GetCredential() == nil {
		t.Fatalf("initial enrollment = %d credential=%v", status, first.GetCredential() != nil)
	}
	if _, err := h.service.DisableHost(context.Background(), host); err != nil {
		t.Fatalf("disable host = %v", err)
	}
	status, replayed := h.enroll(t, host, workspace, operationID, now, now.Add(5*time.Minute))
	if status != http.StatusForbidden || replayed != nil {
		t.Fatalf("replay after removal = HTTP %d payload=%v, want 403 refusal", status, replayed)
	}
	status, payload := h.get(t, "/v1/operations/"+operationID, adminToken)
	if status != http.StatusOK {
		t.Fatalf("operation status = HTTP %d, want 200", status)
	}
	var progress map[string]any
	if err := json.Unmarshal(payload, &progress); err != nil {
		t.Fatal(err)
	}
	if progress["state"] != "operation_refused" || progress["outcome"] != "refused" ||
		progress["reason"] != "enrollment_disabled" {
		t.Fatalf("disabled operation progress = %v, want refused/enrollment_disabled", progress)
	}
}
