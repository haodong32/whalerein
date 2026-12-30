package httpapi

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"google.golang.org/protobuf/encoding/protojson"
)

// fakeExternal scripts the external account service boundary.
type fakeExternal struct {
	enrollResponse    *whalereinv1.HostEnrollmentResponse
	enrollErr         error
	hostStatus        *whalereinv1.HostEnrollmentStatus
	hostStatusErr     error
	operation         *whalereinv1.OperationStatus
	operationErr      error
	replacement       *external.CredentialReplacement
	recoveryErr       error
	lastHost          string
	lastProof         external.HostOwnershipProof
	lastAuthorization *whalereinv1.ExternalAuthorization
	relayErr          error
	relayedCredential string
	relayedAuthority  *whalereinv1.ScopedAuthority
	proofErr          error
	registeredProof   *whalereinv1.SessionProof
}

func (f *fakeExternal) EnrollHost(context.Context, *whalereinv1.HostEnrollmentRequest) (*whalereinv1.HostEnrollmentResponse, error) {
	return f.enrollResponse, f.enrollErr
}

func (f *fakeExternal) EnrollmentStatusForHost(_ context.Context, hostID string, proof external.HostOwnershipProof) (*whalereinv1.HostEnrollmentStatus, error) {
	f.lastHost = hostID
	f.lastProof = proof
	return f.hostStatus, f.hostStatusErr
}

func (f *fakeExternal) OperationStatus(context.Context, string) (*whalereinv1.OperationStatus, error) {
	return f.operation, f.operationErr
}

func (f *fakeExternal) RegisterSessionProof(_ context.Context, sessionID, credential string, proof *whalereinv1.SessionProof) error {
	f.relayedCredential = credential
	f.registeredProof = proof
	return f.proofErr
}

func (f *fakeExternal) RelayAuthority(_ context.Context, credential string, authority *whalereinv1.ScopedAuthority) error {
	f.relayedCredential = credential
	f.relayedAuthority = authority
	return f.relayErr
}

func (f *fakeExternal) RecoverCredential(_ context.Context, hostID string, authorization *whalereinv1.ExternalAuthorization, proof external.HostOwnershipProof) (*external.CredentialReplacement, error) {
	f.lastHost = hostID
	f.lastAuthorization = authorization
	f.lastProof = proof
	return f.replacement, f.recoveryErr
}

// newExternalFixture builds a server with external mode enabled.
func newExternalFixture(t *testing.T, fake ExternalService) *Server {
	t.Helper()
	server, err := New(Dependencies{
		Auth:         &fakeAuth{adminToken: "admin-token"},
		Pairing:      &fakePairing{},
		Readiness:    diagnostics.NewReadiness(),
		Logger:       slog.New(slog.NewTextHandler(io.Discard, nil)),
		MaxBodyBytes: 1 << 20,
		External:     fake,
	})
	if err != nil {
		t.Fatal(err)
	}
	return server
}

const adminHeaderName = "Authorization"

func TestEnrollHostEndpointReturnsTheStatusAndCredential(t *testing.T) {
	fake := &fakeExternal{enrollResponse: &whalereinv1.HostEnrollmentResponse{
		Status:     &whalereinv1.HostEnrollmentStatus{HostId: "host-1", State: whalereinv1.EnrollmentState_enrollment_pending},
		Credential: &whalereinv1.HostCredential{HostId: "host-1", Username: "host:host-1", Password: "secret"},
	}}
	server := newExternalFixture(t, fake)
	body, err := protojson.Marshal(&whalereinv1.HostEnrollmentRequest{HostId: "host-1"})
	if err != nil {
		t.Fatal(err)
	}
	recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts", body, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", recorder.Code, recorder.Body.String())
	}
	decoded := &whalereinv1.HostEnrollmentResponse{}
	if err := protojson.Unmarshal(recorder.Body.Bytes(), decoded); err != nil {
		t.Fatal(err)
	}
	if decoded.GetCredential().GetPassword() != "secret" {
		t.Fatalf("the committing response must carry the credential: %v", decoded)
	}
}

func TestEnrollHostEndpointRejectsMalformedBody(t *testing.T) {
	server := newExternalFixture(t, &fakeExternal{})
	recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts", []byte("{"), nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400, got %d", recorder.Code)
	}
}

func TestEnrollHostEndpointMapsRefusals(t *testing.T) {
	for name, testCase := range map[string]struct {
		err  error
		want int
	}{
		"expired":   {external.ErrAuthorizationExpired, http.StatusGone},
		"mismatch":  {external.ErrAuthorizationMismatch, http.StatusForbidden},
		"signature": {external.ErrAuthorizationSignature, http.StatusForbidden},
		"proof":     {external.ErrProofInvalid, http.StatusForbidden},
		"key":       {external.ErrKeyNotValid, http.StatusForbidden},
		"disabled":  {external.ErrEnrollmentDisabled, http.StatusForbidden},
		"conflict":  {external.ErrOperationConflict, http.StatusConflict},
		"stale":     {external.ErrStaleRevision, http.StatusConflict},
		"missing":   {external.ErrNotFound, http.StatusNotFound},
		"internal":  {errors.New("boom"), http.StatusInternalServerError},
	} {
		t.Run(name, func(t *testing.T) {
			server := newExternalFixture(t, &fakeExternal{enrollErr: testCase.err})
			body, err := protojson.Marshal(&whalereinv1.HostEnrollmentRequest{HostId: "host-1"})
			if err != nil {
				t.Fatal(err)
			}
			recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts", body, nil)
			if recorder.Code != testCase.want {
				t.Fatalf("expected %d, got %d: %s", testCase.want, recorder.Code, recorder.Body.String())
			}
		})
	}
}

func TestOperationStatusEndpointReportsRefusals(t *testing.T) {
	fake := &fakeExternal{operationErr: external.ErrNotFound}
	server := newExternalFixture(t, fake)
	recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/op-1", nil,
		map[string]string{adminHeaderName: "Bearer admin-token"})
	if recorder.Code != http.StatusNotFound {
		t.Fatalf("expected 404 for an unknown operation, got %d", recorder.Code)
	}
}

func TestExternalRoutesReportAnExplicitCapabilityErrorWithoutTheMode(t *testing.T) {
	server := newAPIFixture(t).server
	recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts", []byte(`{"hostId":"host-1"}`), nil)
	assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
	recorder = doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/op-1", nil,
		map[string]string{adminHeaderName: "Bearer admin-token"})
	assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
	// A mistyped path stays a plain 404 so the two conditions differ.
	recorder = doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/enrollment", nil, nil)
	assertError(t, recorder, http.StatusNotFound, whalereinv1.ErrorCode_not_found)
}

func hostProofHeader(t *testing.T, hostID string) string {
	t.Helper()
	document := map[string]any{
		"hostId":    hostID,
		"issuedAt":  time.Now().UTC().UnixMilli(),
		"nonce":     "bm9uY2U",
		"signature": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
	}
	data, err := json.Marshal(document)
	if err != nil {
		t.Fatal(err)
	}
	return base64.RawURLEncoding.EncodeToString(data)
}

func TestHostEnrollmentProofStatusRequiresAHostProof(t *testing.T) {
	fake := &fakeExternal{hostStatus: &whalereinv1.HostEnrollmentStatus{
		HostId: "host-1", EnrollmentRevision: "2", OperationId: "op-1",
		State: whalereinv1.EnrollmentState_enrollment_ready,
	}}
	server := newExternalFixture(t, fake)
	headers := map[string]string{HostProofHeader: hostProofHeader(t, "host-1")}

	recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil, nil)
	if recorder.Code != http.StatusUnauthorized {
		t.Fatalf("a bare host id must be unauthorized, got %d", recorder.Code)
	}
	recorder = doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil,
		map[string]string{adminHeaderName: "Bearer admin-token"})
	if recorder.Code != http.StatusUnauthorized {
		t.Fatalf("the admin bearer must not replace the Host proof, got %d", recorder.Code)
	}
	recorder = doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil,
		map[string]string{HostProofHeader: "%%%"})
	if recorder.Code != http.StatusForbidden {
		t.Fatalf("a malformed proof must be forbidden, got %d", recorder.Code)
	}
	recorder = doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil, headers)
	if recorder.Code != http.StatusOK {
		t.Fatalf("a valid proof must read the status, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if fake.lastProof.HostID != "host-1" {
		t.Fatalf("the proof was not passed through: %+v", fake.lastProof)
	}
	decoded := &whalereinv1.HostEnrollmentStatus{}
	if err := protojson.Unmarshal(recorder.Body.Bytes(), decoded); err != nil {
		t.Fatal(err)
	}
	if decoded.GetState() != whalereinv1.EnrollmentState_enrollment_ready || decoded.GetEnrollmentRevision() != "2" {
		t.Fatalf("unexpected status %+v", decoded)
	}
}

func TestCredentialReplacementReturnsTheCredentialOnlyOnce(t *testing.T) {
	fake := &fakeExternal{replacement: &external.CredentialReplacement{
		Credential: external.IssuedCredential{
			HostID: "host-1", WSURL: "wss://access.fixture.test/v1/ws",
			Username: "host:host-1", Password: "new-secret",
			NodeID: "node-1", Incarnation: "incarnation-1", AuthorityPublicKey: []byte{1, 2, 3},
		},
		OperationID: "op-recover-1", CredentialIssued: true,
		State: "enrollment_ready", Revision: "2",
	}}
	server := newExternalFixture(t, fake)
	authorization := &whalereinv1.ExternalAuthorization{
		AuthorizationId: "auth-recover-1", Purpose: external.PurposeHostCredentialRecovery,
		HostId: "host-1", WorkspaceId: "ws-1", EnrollmentRevision: "2",
	}
	body, err := json.Marshal(map[string]any{"authorization": authorization})
	if err != nil {
		t.Fatal(err)
	}
	path := "/v1/enrollments/hosts/host-1/credential"
	headers := map[string]string{
		HostProofHeader: hostProofHeader(t, "host-1"),
		"Content-Type":  "application/json",
	}
	// A bare id without the proof is refused before any authorization work.
	recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, body,
		map[string]string{"Content-Type": "application/json"})
	if recorder.Code != http.StatusUnauthorized {
		t.Fatalf("a bare id must be unauthorized, got %d", recorder.Code)
	}
	recorder = doRequest(t, server.PublicHandler(), http.MethodPost, path, body, headers)
	if recorder.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", recorder.Code, recorder.Body.String())
	}
	var response struct {
		Credential struct {
			HostID             string `json:"hostId"`
			WSURL              string `json:"wsUrl"`
			Username           string `json:"username"`
			Password           string `json:"password"`
			NodeID             string `json:"nodeId"`
			Incarnation        string `json:"incarnation"`
			AuthorityPublicKey string `json:"authorityPublicKey"`
		} `json:"credential"`
		CredentialIssued bool   `json:"credentialIssued"`
		OperationID      string `json:"operationId"`
		State            string `json:"state"`
		Revision         string `json:"revision"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.Credential.Password != "new-secret" || response.Credential.Username != "host:host-1" {
		t.Fatalf("unexpected credential %+v", response.Credential)
	}
	if response.Credential.NodeID != "node-1" ||
		response.Credential.Incarnation != "incarnation-1" ||
		response.Credential.AuthorityPublicKey != "AQID" {
		t.Fatal("replacement response omitted the node and authority metadata")
	}
	if response.State != "enrollment_ready" || response.Revision != "2" {
		t.Fatalf("unexpected replacement metadata %+v", response)
	}
	if !response.CredentialIssued || response.OperationID != "op-recover-1" {
		t.Fatalf("response must identify an issued credential and its operation: %+v", response)
	}
	if fake.lastAuthorization.GetAuthorizationId() != "auth-recover-1" {
		t.Fatalf("the authorization was not passed through: %+v", fake.lastAuthorization)
	}
}

func TestNewExternalRoutesReportAnExplicitCapabilityErrorWithoutTheMode(t *testing.T) {
	server := newAPIFixture(t).server
	recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil,
		map[string]string{HostProofHeader: hostProofHeader(t, "host-1")})
	assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
	recorder = doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts/host-1/credential", nil,
		map[string]string{HostProofHeader: hostProofHeader(t, "host-1")})
	assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
}
