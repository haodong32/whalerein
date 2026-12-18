package external_test

import (
	"encoding/json"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
)

// TestRetriedLegacyEnrollmentAuthorizationReturnsRecordedOutcome proves a lost
// enrollment reply for an authorization minted before operation ids existed is
// recoverable: the same authorization and payload returns the recorded status
// and no second credential instead of conflicting on a freshly generated
// operation id.
func TestRetriedLegacyEnrollmentAuthorizationReturnsRecordedOutcome(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	status, response := h.enroll(t, "host-legacy", "ws-fixture-1", "", now, now.Add(5*time.Minute))
	if status != http.StatusOK {
		t.Fatalf("first legacy enrollment status = %d, want 200", status)
	}
	if response.GetStatus().GetOperationId() == "" {
		t.Fatal("legacy authorization did not receive an operation id")
	}
	if response.GetCredential() == nil {
		t.Fatal("the committing call must deliver the relay credential")
	}

	retry := h.prepared["host-legacy"]
	status, repeated := h.post(t, retry)
	if status != http.StatusOK {
		t.Fatalf("retry of the same legacy enrollment returned %d, want 200", status)
	}
	if repeated.GetCredential() != nil {
		t.Fatal("a committed retry must not deliver a second credential")
	}
	if got, want := repeated.GetStatus().GetOperationId(), response.GetStatus().GetOperationId(); got != want {
		t.Fatalf("retry operation id = %q, want recorded %q", got, want)
	}
}

// TestRetriedLegacyRecoveryAuthorizationReturnsRecordedReceipt proves a lost
// credential-replacement response for an authorization minted before operation
// ids existed still replays the recorded credential-free receipt; only a fresh
// authorization may mint again.
func TestRetriedLegacyRecoveryAuthorizationReturnsRecordedReceipt(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	status, enrolled := h.enroll(t, "host-1", "ws-fixture-1", "op-enroll-1", now, now.Add(5*time.Minute))
	if status != http.StatusOK || enrolled.GetCredential() == nil {
		t.Fatalf("enrollment failed: %d", status)
	}
	authorization := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    "auth-legacy-recovery",
		Purpose:            external.PurposeHostCredentialRecovery,
		WorkspaceId:        "ws-fixture-1",
		RegionId:           regionID,
		HostId:             "host-1",
		EnrollmentRevision: enrolled.GetStatus().GetEnrollmentRevision(),
		IssuedAtUnixMs:     now.UnixMilli(),
		ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
		Nonce:              []byte("0123456789abcdef"),
	})
	body, err := json.Marshal(map[string]any{"authorization": authorization})
	if err != nil {
		t.Fatal(err)
	}
	replace := func(nonce string) (int, []byte) {
		t.Helper()
		proof := hostProof(t, h.signingKeys["host-1"], external.PurposeCredentialReplacement,
			"host-1", authorization.GetAuthorizationId(), now, nonce)
		return h.do(t, http.MethodPost, "/v1/enrollments/hosts/host-1/credential", body,
			map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
	}
	code, payload := replace("bGVnYWN5LXJlY292ZXJ5LW5vbmNlLTE")
	if code != http.StatusOK {
		t.Fatalf("credential replacement failed: %d %s", code, payload)
	}
	var replaced struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
	}
	if err := json.Unmarshal(payload, &replaced); err != nil {
		t.Fatal(err)
	}
	if replaced.Credential.Password == "" {
		t.Fatal("the committing replacement did not deliver a credential")
	}

	// The client lost the first response and retries the same authorization
	// with a fresh Host proof.
	code, payload = replace("bGVnYWN5LXJlY292ZXJ5LW5vbmNlLTI")
	if code != http.StatusOK {
		t.Fatalf("retry of the same legacy recovery returned %d, want 200", code)
	}
	var replayed struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
	}
	if err := json.Unmarshal(payload, &replayed); err != nil {
		t.Fatal(err)
	}
	if replayed.Credential.Password != "" {
		t.Fatal("a recorded recovery replay delivered a second credential")
	}
}
