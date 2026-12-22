package external

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// targetFenceAuthorization builds a target-scoped recovery authorization for
// the harness Host and signs it.
func targetFenceAuthorization(
	t *testing.T,
	h harness,
	authorizationID, recoveryOperation, originalOperation, revision string,
) *whalereinv1.ExternalAuthorization {
	t.Helper()
	auth := recoveryAuthorization(h.signer, h.data.request.GetHostId(), "ws-fixture-1", revision, authorizationID)
	auth.OperationId = recoveryOperation
	auth.Precondition = originalOperation
	auth.HostPublicKeys = h.data.request.GetAuthorization().GetHostPublicKeys()
	return h.signer.authorize(t, auth)
}

func targetFenceProof(t *testing.T, h harness, auth *whalereinv1.ExternalAuthorization, nonce string) HostOwnershipProof {
	t.Helper()
	return signedHostProof(t, h.data.signingKey, PurposeCredentialReplacement,
		h.data.request.GetHostId(), auth.GetAuthorizationId(), issued, nonce)
}

// The target-bootstrap fence now calls the required Store methods directly.
// A foreign tombstone must refuse a delayed recovery before proof/nonce/
// admission; a provably newer re-add still bootstraps.
func TestTargetBootstrapFenceUsesRequiredStoreMethods(t *testing.T) {
	ctx := context.Background()
	h := newHarness(t)
	hostID := h.data.request.GetHostId()
	target := &store.RemovalTarget{
		WorkspaceID: "ws-fixture-1", EnrollmentOperationID: "op-original-fenced", EnrollmentRevision: "1",
	}
	if err := h.data.RecordForeignHostRemoval(ctx, hostID, "rm-op-fenced", target, issued); err != nil {
		t.Fatalf("record foreign tombstone: %v", err)
	}

	delayed := targetFenceAuthorization(t, h, "auth-delayed-fence", "op-delayed-recovery", "op-original-fenced", "1")
	_, err := h.service.RecoverCredential(ctx, hostID, delayed,
		targetFenceProof(t, h, delayed, "cmVjb3Zlci1ub25jZS1mZW5jZQ"))
	if !errors.Is(err, ErrEnrollmentDisabled) {
		t.Fatalf("delayed target bootstrap = %v, want ErrEnrollmentDisabled", err)
	}
	if len(h.data.enrollments) != 0 || len(h.data.operations) != 0 {
		t.Fatalf("refused bootstrap mutated store: enrollments=%d operations=%d",
			len(h.data.enrollments), len(h.data.operations))
	}
	if len(h.data.nonces) != 0 {
		t.Fatalf("refused bootstrap consumed proof nonce: %v", h.data.nonces)
	}

	readd := targetFenceAuthorization(t, h, "auth-readd-fence", "op-readd-recovery", "op-readd-original", "2")
	replacement, err := h.service.RecoverCredential(ctx, hostID, readd,
		targetFenceProof(t, h, readd, "cmVhZGQtbm9uY2UtZmVuY2U"))
	if err != nil {
		t.Fatalf("newer re-add bootstrap: %v", err)
	}
	if replacement.Credential.Password == "" || replacement.Revision != "2" {
		t.Fatalf("newer re-add replacement = %+v", replacement)
	}
	enrollment := h.data.enrollments[hostID]
	if enrollment.EnrollmentRevision != "2" || enrollment.OperationID != "op-readd-original" {
		t.Fatalf("newer re-add enrollment = %+v", enrollment)
	}
}

// A store failure in the required coverage read must surface rather than
// falling through and bootstrapping the enrollment.
func TestRecoverCredentialSurfacesTargetBootstrapCoverFailure(t *testing.T) {
	h := newHarness(t)
	hostID := h.data.request.GetHostId()
	auth := targetFenceAuthorization(t, h, "auth-cover-error", "op-cover-error-recovery", "op-original", "1")
	h.service.store = &hookStore{fakeStore: h.data,
		coverHook: func(context.Context, string, string, string) (bool, error) {
			return false, errors.New("removal coverage store unavailable")
		}}
	_, err := h.service.RecoverCredential(context.Background(), hostID, auth,
		targetFenceProof(t, h, auth, "Y292ZXItZXJyb3Itbm9uY2U"))
	if err == nil || errors.Is(err, ErrEnrollmentDisabled) {
		t.Fatalf("coverage failure = %v, want a surfaced store error", err)
	}
	if len(h.data.enrollments) != 0 {
		t.Fatalf("coverage failure bootstrapped an enrollment: %+v", h.data.enrollments)
	}
}
