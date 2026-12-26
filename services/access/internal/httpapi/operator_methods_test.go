package httpapi

import (
	"net/http"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// The operator-facing public routes must obey the same HTTP method matrix as
// the rest of the public surface, in addition to their authentication rules.
// These routes carry admin-bearer or device-self authority, so a wrong method,
// an OPTIONS probe, and HEAD are all handled before any mutating handler runs.
func TestOperatorRoutesFollowThePublicMethodMatrix(t *testing.T) {
	f := newAPIFixture(t)
	handler := f.server.PublicHandler()
	admin := map[string]string{"Authorization": "Bearer admin-token"}
	device := map[string]string{"Authorization": "Bearer device-token"}

	type route struct {
		name        string
		path        string
		allow       string
		allowed     map[string]bool
		successCode int
		auth        map[string]string
	}
	// successCode is the status of the allowed non-OPTIONS/HEAD method with the
	// given auth. /v1/operations is an External-mode route; Standalone keeps it
	// registered and answers 501 (README: external endpoints in every build).
	routes := []route{
		{name: "metrics", path: "/metrics", allow: "OPTIONS, GET, HEAD",
			allowed: map[string]bool{http.MethodGet: true, http.MethodHead: true}, successCode: http.StatusOK, auth: admin},
		{name: "device delete", path: "/v1/devices/device-1", allow: "OPTIONS, DELETE",
			allowed: map[string]bool{http.MethodDelete: true}, successCode: http.StatusNoContent, auth: admin},
		{name: "operation status", path: "/v1/operations/op-1", allow: "OPTIONS, GET, HEAD",
			allowed: map[string]bool{http.MethodGet: true, http.MethodHead: true}, successCode: http.StatusNotImplemented, auth: admin},
	}
	methods := []string{
		http.MethodGet, http.MethodPost, http.MethodPut,
		http.MethodPatch, http.MethodDelete, http.MethodHead, http.MethodOptions,
	}
	for _, rt := range routes {
		for _, method := range methods {
			recorder := doRequest(t, handler, method, rt.path, nil, rt.auth)
			switch {
			case method == http.MethodOptions:
				if recorder.Code != http.StatusNoContent || recorder.Body.Len() != 0 {
					t.Fatalf("%s OPTIONS = %d body=%q, want 204 with no body", rt.name, recorder.Code, recorder.Body.String())
				}
				if got := recorder.Header().Get("Allow"); got != rt.allow {
					t.Fatalf("%s OPTIONS Allow = %q, want %q", rt.name, got, rt.allow)
				}
			case rt.allowed[method]:
				if recorder.Code != rt.successCode {
					t.Fatalf("%s %s = %d, want %d: %s", rt.name, method, recorder.Code, rt.successCode, recorder.Body.String())
				}
				if method == http.MethodHead && recorder.Body.Len() != 0 {
					t.Fatalf("%s HEAD body = %q, want empty", rt.name, recorder.Body.String())
				}
			default:
				if recorder.Code != http.StatusMethodNotAllowed {
					t.Fatalf("%s %s = %d, want 405", rt.name, method, recorder.Code)
				}
				if got := recorder.Header().Get("Allow"); got != rt.allow {
					t.Fatalf("%s %s Allow = %q, want %q", rt.name, method, got, rt.allow)
				}
				assertError(t, recorder, http.StatusMethodNotAllowed, whalereinv1.ErrorCode_invalid_argument)
			}
		}
	}

	// Operator authentication: the admin bearer gate is required on GET /metrics
	// (no token or a device token is unauthorized). Standalone does not mount
	// the External operation store, so the registered route answers 501 before
	// checking a bearer; the External fixture covers its admin authentication.
	for _, headers := range []map[string]string{nil, device} {
		recorder := doRequest(t, handler, http.MethodGet, "/metrics", nil, headers)
		assertError(t, recorder, http.StatusUnauthorized, whalereinv1.ErrorCode_unauthorized)
		recorder = doRequest(t, handler, http.MethodGet, "/v1/operations/op-1", nil, headers)
		assertError(t, recorder, http.StatusNotImplemented, whalereinv1.ErrorCode_unsupported_capability)
	}
	other := map[string]string{"Authorization": "Bearer other-device-token"}
	recorder := doRequest(t, handler, http.MethodDelete, "/v1/devices/device-1", nil, other)
	assertError(t, recorder, http.StatusUnauthorized, whalereinv1.ErrorCode_unauthorized)
	// A known device token for a different device is authenticated but not
	// authorized to revoke this one.
	recorder = doRequest(t, handler, http.MethodDelete, "/v1/devices/device-2", nil, device)
	if recorder.Code != http.StatusForbidden {
		t.Fatalf("foreign device delete = %d: %s", recorder.Code, recorder.Body.String())
	}

	// The operator paths still follow the public unknown-path and trailing-slash
	// rules: an unknown path is 404, OPTIONS on an unknown path is 404, and a
	// trailing slash is not silently routed.
	for _, tc := range []struct{ method, path string }{
		{http.MethodGet, "/metrics/"},
		{http.MethodOptions, "/v1/operations"},
		{http.MethodGet, "/v1/operations"},
	} {
		recorder := doRequest(t, handler, tc.method, tc.path, nil, admin)
		assertError(t, recorder, http.StatusNotFound, whalereinv1.ErrorCode_not_found)
	}
}
