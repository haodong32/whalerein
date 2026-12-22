package external_test

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

type targetRecoveryKeys struct {
	signingPublic  ed25519.PublicKey
	signingPrivate ed25519.PrivateKey
	pqPublic       []byte
	now            time.Time
}

func newTargetRecoveryKeys(t *testing.T) targetRecoveryKeys {
	t.Helper()
	signingPublic, signingPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pqPublic := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(pqPublic); err != nil {
		t.Fatal(err)
	}
	return targetRecoveryKeys{
		signingPublic: signingPublic, signingPrivate: signingPrivate,
		pqPublic: pqPublic, now: time.Now().UTC(),
	}
}

// post posts one target-scoped credential-recovery authorization with a fresh
// Host ownership proof and returns the HTTP status and response body.
func (f targetRecoveryKeys) post(
	t *testing.T,
	h harness,
	hostID, workspace, originalOperation, recoveryOperation, revision,
	authorizationID, nonce, proofNonce string,
) (int, []byte) {
	t.Helper()
	authorization := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    authorizationID,
		Purpose:            external.PurposeHostCredentialRecovery,
		WorkspaceId:        workspace,
		RegionId:           regionID,
		OperationId:        recoveryOperation,
		EnrollmentRevision: revision,
		Precondition:       originalOperation,
		HostId:             hostID,
		HostPublicKeys:     [][]byte{f.signingPublic, f.pqPublic},
		IssuedAtUnixMs:     f.now.UnixMilli(),
		ExpiresAtUnixMs:    f.now.Add(5 * time.Minute).UnixMilli(),
		Nonce:              []byte(nonce),
	})
	body, err := json.Marshal(map[string]any{"authorization": authorization})
	if err != nil {
		t.Fatal(err)
	}
	proof := hostProof(t, f.signingPrivate, external.PurposeCredentialReplacement,
		hostID, authorizationID, f.now, base64.RawURLEncoding.EncodeToString([]byte(proofNonce)))
	return h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
}

// A host_removed entry processed while the target held no local enrollment
// persists a foreign tombstone. A delayed target recovery authorization for
// that removed enrollment must not recreate it; a provably newer re-add with a
// new original operation and higher revision must still bootstrap.
func TestTargetBootstrapRefusesRemovedHostTombstoneAndAllowsNewerReadd(t *testing.T) {
	ctx := context.Background()
	h := newHarness(t)
	keys := newTargetRecoveryKeys(t)
	const (
		hostID            = "host-migrate-removed"
		workspaceID       = "ws-fixture-1"
		originalOp        = "op-original-removed"
		removalOp         = "rm-op-foreign-1"
		delayedRecoveryOp = "op-delayed-recovery"
		readdOriginalOp   = "op-readd-original"
		readdRecoveryOp   = "op-readd-recovery"
	)
	target := json.RawMessage(`{"workspace_id":"` + workspaceID + `","host_id":"` + hostID +
		`","enrollment_operation_id":"` + originalOp + `","enrollment_revision":"1"}`)
	if err := h.service.RemoveHostFromLog(ctx, hostID, removalOp, target); err != nil {
		t.Fatalf("foreign host_removed entry: %v", err)
	}
	if _, err := h.data.Enrollment(ctx, hostID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("foreign removal created a local enrollment: %v", err)
	}
	covered, err := h.data.TargetBootstrapRemovalCover(ctx, hostID, originalOp, "1")
	if err != nil || !covered {
		t.Fatalf("foreign tombstone coverage = %v, %v; want true", covered, err)
	}

	// The delayed authorization matches the removed enrollment's original
	// operation and revision; the target must refuse it and create nothing.
	code, payload := keys.post(t, h, hostID, workspaceID, originalOp, delayedRecoveryOp,
		"1", "auth-delayed-recovery", "delayed-nonce-01", "delayed-proof-01")
	if code != http.StatusForbidden {
		t.Fatalf("delayed bootstrap after foreign removal = %d %s, want 403", code, payload)
	}
	if _, err := h.data.Enrollment(ctx, hostID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("refused delayed bootstrap created an enrollment: %v", err)
	}

	// A matching re-add carries a new original enrollment operation and a
	// higher revision; the old tombstone no longer covers it.
	code, payload = keys.post(t, h, hostID, workspaceID, readdOriginalOp, readdRecoveryOp,
		"2", "auth-readd-recovery", "readd-nonce-01", "readd-proof-01")
	if code != http.StatusOK {
		t.Fatalf("newer target re-add = %d %s, want 200", code, payload)
	}
	var replacement struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
		Revision string `json:"revision"`
	}
	if err := json.Unmarshal(payload, &replacement); err != nil {
		t.Fatalf("decode re-add response: %v (%s)", err, payload)
	}
	if replacement.Credential.Password == "" || replacement.Revision != "2" {
		t.Fatalf("re-add did not deliver a credential at revision 2: %s", payload)
	}
	enrollment, err := h.data.Enrollment(ctx, hostID)
	if err != nil {
		t.Fatalf("load re-added enrollment: %v", err)
	}
	if enrollment.EnrollmentRevision != "2" || enrollment.OperationID != readdOriginalOp ||
		enrollment.CurrentCredentialOperationID != readdRecoveryOp {
		t.Fatalf("re-added enrollment = %+v", enrollment)
	}
	// The old removal still fences the removed enrollment, while the new
	// generation is not covered.
	if covered, err := h.data.TargetBootstrapRemovalCover(ctx, hostID, originalOp, "1"); err != nil || !covered {
		t.Fatalf("old tombstone coverage after readd = %v, %v; want true", covered, err)
	}
	if covered, err := h.data.TargetBootstrapRemovalCover(ctx, hostID, readdOriginalOp, "2"); err != nil || covered {
		t.Fatalf("new generation coverage = %v, %v; want false", covered, err)
	}
}

// The fresh recovery operation id must not double as the original enrollment
// operation precondition: that would both break Cloud's original binding and
// silently disable the pending-bootstrap heartbeat hide.
func TestTargetBootstrapRejectsRecoveryOperationAsPrecondition(t *testing.T) {
	h := newHarness(t)
	keys := newTargetRecoveryKeys(t)
	const (
		hostID      = "host-migrate-same-op"
		workspaceID = "ws-fixture-1"
		recoveryOp  = "op-recovery-equals-origin"
	)
	code, payload := keys.post(t, h, hostID, workspaceID, recoveryOp, recoveryOp,
		"1", "auth-same-op", "same-op-nonce-01", "same-op-proof-01")
	if code != http.StatusForbidden {
		t.Fatalf("bootstrap with recovery operation as precondition = %d %s, want 403", code, payload)
	}
	if _, err := h.data.Enrollment(context.Background(), hostID); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("refused same-operation bootstrap created an enrollment: %v", err)
	}
}
