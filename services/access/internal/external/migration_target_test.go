package external_test

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/encoding/protojson"
)

// TestTargetNodeBootstrapsEnrollmentFromTargetedRecoveryAuthorization covers
// the idle-Hub cross-node migration path: the target Access node has never
// seen the Host, Central mints a target-scoped host_credential_recovery
// authorization carrying the original enrollment operation in precondition,
// and the Host proves possession with its authorization signing key. The
// target must create the enrollment and deliver one credential while keeping
// the original enrollment operation id for Cloud binding continuity and the
// fresh recovery operation id for credential fencing.
func TestTargetNodeBootstrapsEnrollmentFromTargetedRecoveryAuthorization(t *testing.T) {
	h := newHarness(t) // Target node: no enrollment for this Host.
	now := time.Now().UTC()
	const (
		hostID              = "host-migrate-1"
		workspaceID         = "ws-fixture-1"
		originalOperationID = "op-original-enrollment"
		recoveryOperationID = "op-target-recovery"
		authorizationID     = "auth-target-recovery"
		revision            = "1"
	)
	signingPublic, signingPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pqPublic := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(pqPublic); err != nil {
		t.Fatal(err)
	}
	authorization := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    authorizationID,
		Purpose:            external.PurposeHostCredentialRecovery,
		WorkspaceId:        workspaceID,
		RegionId:           regionID,
		OperationId:        recoveryOperationID,
		EnrollmentRevision: revision,
		Precondition:       originalOperationID,
		HostId:             hostID,
		HostPublicKeys:     [][]byte{signingPublic, pqPublic},
		IssuedAtUnixMs:     now.UnixMilli(),
		ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
		Nonce:              []byte("migration-nonce1"),
	})
	body, err := json.Marshal(map[string]any{"authorization": authorization})
	if err != nil {
		t.Fatal(err)
	}
	proof := hostProof(t, signingPrivate, external.PurposeCredentialReplacement,
		hostID, authorizationID, now, base64.RawURLEncoding.EncodeToString([]byte("migration-proof1")))
	headers := map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)}
	code, payload := h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body, headers)
	if code != http.StatusOK {
		t.Fatalf("target bootstrap failed: %d %s", code, payload)
	}
	var replacement struct {
		Credential struct {
			HostID             string `json:"hostId"`
			WSURL              string `json:"wsUrl"`
			Username           string `json:"username"`
			Password           string `json:"password"`
			NodeID             string `json:"nodeId"`
			Incarnation        string `json:"incarnation"`
			AuthorityPublicKey string `json:"authorityPublicKey"`
		} `json:"credential"`
		Revision string `json:"revision"`
	}
	if err := json.Unmarshal(payload, &replacement); err != nil {
		t.Fatalf("decode target bootstrap response: %v (%s)", err, payload)
	}
	if replacement.Revision != revision {
		t.Fatalf("bootstrap revision = %q, want %q", replacement.Revision, revision)
	}
	if replacement.Credential.HostID != hostID || replacement.Credential.Password == "" ||
		replacement.Credential.Username == "" || replacement.Credential.WSURL == "" ||
		replacement.Credential.NodeID == "" || replacement.Credential.Incarnation == "" ||
		replacement.Credential.AuthorityPublicKey == "" {
		t.Fatalf("target bootstrap delivered an incomplete credential: %+v", replacement.Credential)
	}

	// The target enrollment must keep the original approved operation id (so
	// Cloud's BindingByEnrollment still resolves the Host) while the fresh
	// recovery operation owns the new credential generation.
	statusProof := hostProof(t, signingPrivate, external.PurposeEnrollmentStatus,
		hostID, originalOperationID, now, base64.RawURLEncoding.EncodeToString([]byte("migration-status1")))
	code, payload = h.do(t, http.MethodGet, "/v1/hosts/"+hostID+"/enrollment", nil,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, statusProof)})
	if code != http.StatusOK {
		t.Fatalf("target enrollment status failed: %d %s", code, payload)
	}
	var status whalereinv1.HostEnrollmentStatus
	if err := protojson.Unmarshal(payload, &status); err != nil {
		t.Fatalf("decode target enrollment status: %v (%s)", err, payload)
	}
	if status.GetOperationId() != originalOperationID {
		t.Fatalf("bootstrap enrollment operation id = %q, want the original %q", status.GetOperationId(), originalOperationID)
	}
	if status.GetCurrentCredentialOperationId() != recoveryOperationID {
		t.Fatalf("bootstrap current credential operation id = %q, want the recovery %q", status.GetCurrentCredentialOperationId(), recoveryOperationID)
	}
	if status.GetEnrollmentRevision() != revision || status.GetHostId() != hostID ||
		status.GetWorkspaceId() != workspaceID {
		t.Fatalf("bootstrap status scope = %+v", &status)
	}
	if !bytes.Equal(status.GetHostSigningPublicKey(), signingPublic) ||
		!bytes.Equal(status.GetHostPqPublicKey(), pqPublic) {
		t.Fatal("bootstrap status did not preserve the signed Host keys")
	}

	// A retry of the same authorization with a fresh proof nonce must return
	// the recorded outcome, not 404/conflict or a second credential.
	retryProof := hostProof(t, signingPrivate, external.PurposeCredentialReplacement,
		hostID, authorizationID, now, base64.RawURLEncoding.EncodeToString([]byte("migration-proof2")))
	code, payload = h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, retryProof)})
	if code != http.StatusOK {
		t.Fatalf("bootstrap retry failed: %d %s", code, payload)
	}
	var replay struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
		Revision string `json:"revision"`
	}
	if err := json.Unmarshal(payload, &replay); err != nil {
		t.Fatal(err)
	}
	if replay.Credential.Password != "" {
		t.Fatalf("bootstrap retry delivered a second credential: %s", payload)
	}
	if replay.Revision != revision {
		t.Fatalf("bootstrap retry revision = %q, want %q", replay.Revision, revision)
	}
}

// A target bootstrap must fail closed when the signed authorization does not
// carry the original approved enrollment operation in precondition. Bootstrapping
// with the fresh recovery operation would make Central unable to match its
// approved Host binding after the migration completed.
func TestTargetBootstrapRequiresOriginalEnrollmentOperationPrecondition(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	const (
		hostID             = "host-migrate-no-origin"
		recoveryOperation  = "op-target-recovery-no-origin"
		authorizationID    = "auth-target-recovery-no-origin"
		workspaceID        = "ws-fixture-1"
		enrollmentRevision = "1"
	)
	signingPublic, signingPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pqPublic := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(pqPublic); err != nil {
		t.Fatal(err)
	}
	authorization := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
		AuthVersion:        external.AuthVersion,
		AuthorizationId:    authorizationID,
		Purpose:            external.PurposeHostCredentialRecovery,
		WorkspaceId:        workspaceID,
		RegionId:           regionID,
		OperationId:        recoveryOperation,
		EnrollmentRevision: enrollmentRevision,
		HostId:             hostID,
		HostPublicKeys:     [][]byte{signingPublic, pqPublic},
		IssuedAtUnixMs:     now.UnixMilli(),
		ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
		Nonce:              []byte("no-origin-nonce1"),
	})
	body, err := json.Marshal(map[string]any{"authorization": authorization})
	if err != nil {
		t.Fatal(err)
	}
	proof := hostProof(t, signingPrivate, external.PurposeCredentialReplacement,
		hostID, authorizationID, now, base64.RawURLEncoding.EncodeToString([]byte("no-origin-proof1")))
	code, payload := h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
	if code != http.StatusForbidden {
		t.Fatalf("bootstrap without original operation precondition = %d %s, want 403 authorization refusal", code, payload)
	}

	// No enrollment may have been created by the refused bootstrap.
	statusProof := hostProof(t, signingPrivate, external.PurposeEnrollmentStatus,
		hostID, recoveryOperation, now, base64.RawURLEncoding.EncodeToString([]byte("no-origin-status1")))
	code, payload = h.do(t, http.MethodGet, "/v1/hosts/"+hostID+"/enrollment", nil,
		map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, statusProof)})
	if code != http.StatusNotFound {
		t.Fatalf("refused bootstrap still created an enrollment: %d %s", code, payload)
	}
}

// A target without an enrollment is only bootstrapped when the signed
// authorization binds the requesting Host and its two identity keys, and the
// Host proves possession with a replacement proof whose subject is that
// authorization. Every refusal must leave no enrollment behind.
func TestTargetBootstrapRefusesUnprovenOrForeignAuthorization(t *testing.T) {
	now := time.Now().UTC()
	const (
		hostID             = "host-migrate-foreign"
		workspaceID        = "ws-fixture-1"
		originalOperation  = "op-original-enrollment"
		recoveryOperation  = "op-target-recovery"
		authorizationID    = "auth-target-recovery"
		enrollmentRevision = "1"
	)
	signingPublic, signingPrivate, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	otherPublic, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pqPublic := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(pqPublic); err != nil {
		t.Fatal(err)
	}

	for _, testCase := range []struct {
		name            string
		mutate          func(*whalereinv1.ExternalAuthorization)
		proofHostID     string
		proofSubject    string
		proofSigningKey ed25519.PrivateKey
	}{
		{
			name: "authorization does not bind the proof key",
			mutate: func(a *whalereinv1.ExternalAuthorization) {
				a.HostPublicKeys = [][]byte{otherPublic, pqPublic}
			},
			proofHostID: hostID, proofSubject: authorizationID, proofSigningKey: signingPrivate,
		},
		{
			name: "authorization names another Host",
			mutate: func(a *whalereinv1.ExternalAuthorization) {
				a.HostId = "host-other"
			},
			proofHostID: hostID, proofSubject: authorizationID, proofSigningKey: signingPrivate,
		},
		{
			name: "proof names another authorization",
			mutate: func(a *whalereinv1.ExternalAuthorization) {
				a.Precondition = originalOperation
			},
			proofHostID: hostID, proofSubject: "auth-another", proofSigningKey: signingPrivate,
		},
		{
			name: "authorization omits the PQ Host key",
			mutate: func(a *whalereinv1.ExternalAuthorization) {
				a.HostPublicKeys = [][]byte{signingPublic}
			},
			proofHostID: hostID, proofSubject: authorizationID, proofSigningKey: signingPrivate,
		},
		{
			name: "authorization precondition is not an operation id",
			mutate: func(a *whalereinv1.ExternalAuthorization) {
				a.Precondition = "bad|operation"
			},
			proofHostID: hostID, proofSubject: authorizationID, proofSigningKey: signingPrivate,
		},
	} {
		t.Run(testCase.name, func(t *testing.T) {
			h := newHarness(t)
			auth := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
				AuthVersion:        external.AuthVersion,
				AuthorizationId:    authorizationID,
				Purpose:            external.PurposeHostCredentialRecovery,
				WorkspaceId:        workspaceID,
				RegionId:           regionID,
				OperationId:        recoveryOperation,
				EnrollmentRevision: enrollmentRevision,
				Precondition:       originalOperation,
				HostId:             hostID,
				HostPublicKeys:     [][]byte{signingPublic, pqPublic},
				IssuedAtUnixMs:     now.UnixMilli(),
				ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
				Nonce:              []byte("foreign-auth-" + testCase.name),
			})
			testCase.mutate(auth)
			auth = h.provider.issue(t, auth)
			body, err := json.Marshal(map[string]any{"authorization": auth})
			if err != nil {
				t.Fatal(err)
			}
			nonce := base64.RawURLEncoding.EncodeToString([]byte("proof-" + testCase.name))
			proof := hostProof(t, testCase.proofSigningKey, external.PurposeCredentialReplacement,
				testCase.proofHostID, testCase.proofSubject, now, nonce)
			code, payload := h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body,
				map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
			if code != http.StatusForbidden {
				t.Fatalf("unproven target bootstrap = %d %s, want 403 authorization refusal", code, payload)
			}
			statusProof := hostProof(t, signingPrivate, external.PurposeEnrollmentStatus,
				hostID, originalOperation, now, base64.RawURLEncoding.EncodeToString([]byte("status-"+testCase.name)))
			code, payload = h.do(t, http.MethodGet, "/v1/hosts/"+hostID+"/enrollment", nil,
				map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, statusProof)})
			if code != http.StatusNotFound {
				t.Fatalf("refused target bootstrap created an enrollment: %d %s", code, payload)
			}
		})
	}
}

// A target-scoped recovery for an already approved binding must only rotate the
// local enrollment whose original operation and Host keys match the signed
// authorization. A differently bound local enrollment is refused without
// consuming the proof, admitting the recovery operation or overwriting the
// binding; the matching case still rotates once and replays credential-free.
func TestTargetRecoveryRefusesExistingEnrollmentWithDifferentBinding(t *testing.T) {
	h := newHarness(t)
	now := time.Now().UTC()
	const (
		hostID              = "host-migrate-existing"
		workspaceID         = "ws-fixture-1"
		existingOperationID = "op-existing-enrollment"
		approvedOperationID = "op-approved-binding"
		revision            = "1"
	)
	status, _ := h.enroll(t, hostID, workspaceID, existingOperationID, now, now.Add(5*time.Minute))
	if status != http.StatusOK {
		t.Fatalf("seed existing enrollment = %d, want 200", status)
	}
	prepared := h.prepared[hostID]
	signingKey := h.signingKeys[hostID]
	matchingKeys := [][]byte{prepared.GetHostSigningPublicKey(), prepared.GetHostPqPublicKey()}

	statusReads := 0
	existingStatus := func() *whalereinv1.HostEnrollmentStatus {
		t.Helper()
		statusReads++
		proof := hostProof(t, signingKey, external.PurposeEnrollmentStatus,
			hostID, existingOperationID, now,
			base64.RawURLEncoding.EncodeToString([]byte(fmt.Sprintf("existing-status-%d", statusReads))))
		code, payload := h.do(t, http.MethodGet, "/v1/hosts/"+hostID+"/enrollment", nil,
			map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
		if code != http.StatusOK {
			t.Fatalf("existing enrollment status = %d %s, want 200", code, payload)
		}
		var parsed whalereinv1.HostEnrollmentStatus
		if err := protojson.Unmarshal(payload, &parsed); err != nil {
			t.Fatalf("decode existing enrollment status: %v (%s)", err, payload)
		}
		return &parsed
	}
	assertUnchanged := func(stage string, expected *whalereinv1.HostEnrollmentStatus) {
		t.Helper()
		got := existingStatus()
		if got.GetOperationId() != expected.GetOperationId() ||
			got.GetCurrentCredentialOperationId() != expected.GetCurrentCredentialOperationId() ||
			got.GetCredentialGeneration() != expected.GetCredentialGeneration() ||
			got.GetState() != expected.GetState() ||
			!bytes.Equal(got.GetHostSigningPublicKey(), expected.GetHostSigningPublicKey()) ||
			!bytes.Equal(got.GetHostPqPublicKey(), expected.GetHostPqPublicKey()) {
			t.Fatalf("%s changed the local enrollment: got %+v, want %+v", stage, got, expected)
		}
	}
	initial := existingStatus()
	if initial.GetOperationId() != existingOperationID ||
		initial.GetCurrentCredentialOperationId() != existingOperationID ||
		initial.GetCredentialGeneration() != 1 ||
		initial.GetState() != whalereinv1.EnrollmentState_enrollment_pending {
		t.Fatalf("unexpected seeded enrollment: %+v", initial)
	}

	postRecovery := func(precondition string, hostKeys [][]byte, authorizationID, operationID, nonce string) (int, []byte) {
		t.Helper()
		auth := h.provider.issue(t, &whalereinv1.ExternalAuthorization{
			AuthVersion:        external.AuthVersion,
			AuthorizationId:    authorizationID,
			Purpose:            external.PurposeHostCredentialRecovery,
			WorkspaceId:        workspaceID,
			RegionId:           regionID,
			OperationId:        operationID,
			EnrollmentRevision: revision,
			Precondition:       precondition,
			HostId:             hostID,
			HostPublicKeys:     hostKeys,
			IssuedAtUnixMs:     now.UnixMilli(),
			ExpiresAtUnixMs:    now.Add(5 * time.Minute).UnixMilli(),
			Nonce:              []byte("auth-nonce-" + authorizationID),
		})
		body, err := json.Marshal(map[string]any{"authorization": auth})
		if err != nil {
			t.Fatal(err)
		}
		proof := hostProof(t, signingKey, external.PurposeCredentialReplacement,
			hostID, authorizationID, now,
			base64.RawURLEncoding.EncodeToString([]byte(nonce)))
		return h.do(t, http.MethodPost, "/v1/enrollments/hosts/"+hostID+"/credential", body,
			map[string]string{"X-Whalerein-Host-Proof": encodedHostProof(t, proof)})
	}
	refused := func(name string, code int, payload []byte) {
		t.Helper()
		if code != http.StatusConflict {
			t.Fatalf("%s = %d %s, want 409 conflict", name, code, payload)
		}
		if bytes.Contains(payload, []byte(`"password"`)) || bytes.Contains(payload, []byte(`"credential"`)) {
			t.Fatalf("%s delivered a credential: %s", name, payload)
		}
	}

	// The signed precondition names a different original operation; the Host
	// keys and proof would otherwise let the ordinary replacement path succeed.
	code, payload := postRecovery(approvedOperationID, matchingKeys,
		"auth-target-existing-operation", "op-target-recovery-existing-operation", "proof-operation-mismatch")
	refused("target recovery with a different original operation", code, payload)
	assertUnchanged("operation-mismatch refusal", initial)

	// The original operation matches, but the signed Host key pair is different
	// from the local enrollment. The existing Host still signs the proof.
	otherSigning, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	otherPQ := make([]byte, identity.PQPublicKeySize)
	if _, err := rand.Read(otherPQ); err != nil {
		t.Fatal(err)
	}
	code, payload = postRecovery(existingOperationID, [][]byte{otherSigning, otherPQ},
		"auth-target-existing-keys", "op-target-recovery-existing-keys", "proof-key-mismatch")
	refused("target recovery with different Host keys", code, payload)
	assertUnchanged("key-mismatch refusal", initial)

	// A matching target-scoped recovery is still allowed: it rotates the
	// credential exactly once, and a same-authorization retry is credential-free.
	code, payload = postRecovery(existingOperationID, matchingKeys,
		"auth-target-existing-matched", "op-target-recovery-existing-matched", "proof-matched")
	if code != http.StatusOK {
		t.Fatalf("matching target recovery = %d %s, want 200", code, payload)
	}
	var matched struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
	}
	if err := json.Unmarshal(payload, &matched); err != nil {
		t.Fatalf("decode matching target recovery: %v (%s)", err, payload)
	}
	if matched.Credential.Password == "" {
		t.Fatalf("matching target recovery did not deliver its credential: %s", payload)
	}
	rotated := existingStatus()
	if rotated.GetOperationId() != existingOperationID ||
		rotated.GetCurrentCredentialOperationId() != "op-target-recovery-existing-matched" ||
		rotated.GetCredentialGeneration() != 2 {
		t.Fatalf("matching target recovery did not rotate the matching enrollment: %+v", rotated)
	}

	code, payload = postRecovery(existingOperationID, matchingKeys,
		"auth-target-existing-matched", "op-target-recovery-existing-matched", "proof-matched-retry")
	if code != http.StatusOK {
		t.Fatalf("matching target recovery retry = %d %s, want 200", code, payload)
	}
	var replayedReceipt struct {
		Credential struct {
			Password string `json:"password"`
		} `json:"credential"`
	}
	if err := json.Unmarshal(payload, &replayedReceipt); err != nil {
		t.Fatalf("decode matching target recovery retry: %v (%s)", err, payload)
	}
	if replayedReceipt.Credential.Password != "" {
		t.Fatalf("matching target recovery retry delivered a second credential: %s", payload)
	}
	replayed := existingStatus()
	if replayed.GetCurrentCredentialOperationId() != "op-target-recovery-existing-matched" ||
		replayed.GetCredentialGeneration() != 2 {
		t.Fatalf("matching target recovery retry changed the enrollment: %+v", replayed)
	}
}
