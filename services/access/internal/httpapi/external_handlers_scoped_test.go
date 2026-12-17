package httpapi

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"google.golang.org/protobuf/encoding/protojson"
)

func TestCredentialReplacementRejectsBadRequests(t *testing.T) {
	fake := &fakeExternal{}
	server := newExternalFixture(t, fake)
	path := "/v1/enrollments/hosts/host-1/credential"
	proof := map[string]string{HostProofHeader: hostProofHeader(t, "host-1"), "Content-Type": "application/json"}

	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/enrollments/hosts/bad%7Cid/credential", nil, proof); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for an invalid Host id, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, []byte("{}"),
		map[string]string{HostProofHeader: "%%%", "Content-Type": "application/json"}); recorder.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for a malformed proof, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, []byte("{}"),
		map[string]string{HostProofHeader: hostProofHeader(t, "host-1"), "Content-Type": "text/plain"}); recorder.Code != http.StatusUnsupportedMediaType {
		t.Fatalf("expected 415 without JSON, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, []byte("{"), proof); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for malformed JSON, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, []byte(`{"other":1}`), proof); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 without an authorization, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path,
		[]byte(`{"authorization":{"authVersion":123}}`), proof); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for an invalid authorization message, got %d", recorder.Code)
	}

	for name, testCase := range map[string]struct {
		err  error
		want int
	}{
		"refused":     {external.ErrAuthorizationMismatch, http.StatusForbidden},
		"missing":     {external.ErrNotFound, http.StatusNotFound},
		"unavailable": {external.ErrEnforcementUnavailable, http.StatusServiceUnavailable},
		"expired":     {external.ErrAuthorizationExpired, http.StatusGone},
		"internal":    {errors.New("boom"), http.StatusInternalServerError},
	} {
		t.Run(name, func(t *testing.T) {
			fake := &fakeExternal{recoveryErr: testCase.err}
			server := newExternalFixture(t, fake)
			body := []byte(`{"authorization":{"authorizationId":"auth-1"}}`)
			recorder := doRequest(t, server.PublicHandler(), http.MethodPost, path, body, proof)
			if recorder.Code != testCase.want {
				t.Fatalf("expected %d, got %d: %s", testCase.want, recorder.Code, recorder.Body.String())
			}
		})
	}
}

func TestHostEnrollmentProofStatusRejectsInvalidHostAndMapsErrors(t *testing.T) {
	fake := &fakeExternal{hostStatusErr: external.ErrAuthorizationMismatch}
	server := newExternalFixture(t, fake)
	proof := map[string]string{HostProofHeader: hostProofHeader(t, "host-1")}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/bad%7Cid/enrollment", nil, proof); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for an invalid Host id, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/hosts/host-1/enrollment", nil, proof); recorder.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for a refused proof, got %d", recorder.Code)
	}
}

func TestOperationStatusEndpointServesSuccessAndRejectsBadRequests(t *testing.T) {
	fake := &fakeExternal{operation: &whalereinv1.OperationStatus{OperationId: "op-1", HostId: "host-1"}}
	server := newExternalFixture(t, fake)
	admin := map[string]string{adminHeaderName: "Bearer admin-token"}

	recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/op-1", nil, admin)
	if recorder.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", recorder.Code, recorder.Body.String())
	}
	status := &whalereinv1.OperationStatus{}
	if err := protojson.Unmarshal(recorder.Body.Bytes(), status); err != nil {
		t.Fatal(err)
	}
	if status.GetOperationId() != "op-1" {
		t.Fatalf("unexpected operation status %+v", status)
	}

	if recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/op-1", nil, nil); recorder.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 without the admin bearer, got %d", recorder.Code)
	}
	if recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/bad%7Cid", nil, admin); recorder.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for an invalid operation id, got %d", recorder.Code)
	}
}

func TestWriteJSONReportsAnEncodingFailure(t *testing.T) {
	server := newExternalFixture(t, &fakeExternal{})
	recorder := httptest.NewRecorder()
	server.writeJSON(recorder, http.StatusOK, make(chan int))
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("expected 500, got %d", recorder.Code)
	}
	if !strings.Contains(recorder.Body.String(), `"internal"`) {
		t.Fatalf("unexpected error body %q", recorder.Body.String())
	}
}

func TestClassifyMapsTheRemainingExternalRefusals(t *testing.T) {
	for name, testCase := range map[string]struct {
		err     error
		status  int
		code    whalereinv1.ErrorCode
		message string
	}{
		"authority unavailable": {
			err:     &auth.AuthorityDenial{Reason: "rolled back", StatusCode: http.StatusServiceUnavailable},
			status:  http.StatusServiceUnavailable,
			code:    whalereinv1.ErrorCode_unavailable,
			message: "service unavailable",
		},
		"claim busy": {
			err:     pairing.ErrClaimBusy,
			status:  http.StatusConflict,
			code:    whalereinv1.ErrorCode_conflict,
			message: "another claim on this invitation is in progress",
		},
		"result too large": {
			err:     requests.ErrResultTooLarge,
			status:  http.StatusRequestEntityTooLarge,
			code:    whalereinv1.ErrorCode_payload_too_large,
			message: "result body too large",
		},
		"request too large": {
			err:     requests.ErrRequestTooLarge,
			status:  http.StatusRequestEntityTooLarge,
			code:    whalereinv1.ErrorCode_payload_too_large,
			message: "request body too large",
		},
	} {
		t.Run(name, func(t *testing.T) {
			info := classify(testCase.err)
			if info.status != testCase.status || info.code != testCase.code ||
				info.message != testCase.message {
				t.Fatalf("classify = %+v, want status %d code %v message %q",
					info, testCase.status, testCase.code, testCase.message)
			}
		})
	}
}
