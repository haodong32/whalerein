package standalone

import (
	"net/http"
	"strings"
	"testing"
)

// README's HTTP contract gives every surface explicit method handling: a
// known path with the wrong method is 405 with an Allow header, OPTIONS on a
// known path is 204 with Allow (404 on an unknown path), and HEAD is served by
// the GET route. The admin listener lists known paths in the same contract, so
// an authenticated admin client must receive the same matrix instead of a
// plain JSON 404.
func TestAdminHandlerMethodMatrixMatchesDocumentedContract(t *testing.T) {
	fixture := newAdminFixture(t)
	for _, tc := range []struct {
		name       string
		method     string
		path       string
		wantStatus int
		wantAllow  string
	}{
		{"GET on POST-only token route", http.MethodGet, "/v1/standalone/host-enrollment-tokens", http.StatusMethodNotAllowed, "OPTIONS, POST"},
		{"OPTIONS on GET hosts route", http.MethodOptions, "/v1/standalone/hosts", http.StatusNoContent, "OPTIONS, GET, HEAD"},
		{"DELETE on GET devices route", http.MethodDelete, "/v1/standalone/devices", http.StatusMethodNotAllowed, "OPTIONS, GET, HEAD"},
		{"GET on POST-only revoke route", http.MethodGet, "/v1/standalone/hosts/host-1/revoke", http.StatusMethodNotAllowed, "OPTIONS, POST"},
		{"POST on DELETE-only device route", http.MethodPost, "/v1/devices/device-1", http.StatusMethodNotAllowed, "OPTIONS, DELETE"},
		{"HEAD on POST-only token route", http.MethodHead, "/v1/standalone/host-enrollment-tokens", http.StatusMethodNotAllowed, "OPTIONS, POST"},
		{"OPTIONS on unknown path", http.MethodOptions, "/v1/standalone/nope", http.StatusNotFound, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			recorder := adminRequest(t, fixture.handler, tc.method, tc.path, "admin-token", nil)
			if recorder.Code != tc.wantStatus {
				t.Fatalf("%s %s status = %d body=%s, want %d",
					tc.method, tc.path, recorder.Code, recorder.Body.String(), tc.wantStatus)
			}
			if got := recorder.Header().Get("Allow"); got != tc.wantAllow {
				t.Fatalf("%s %s Allow = %q, want %q", tc.method, tc.path, got, tc.wantAllow)
			}
			if tc.wantStatus == http.StatusMethodNotAllowed {
				if ct := recorder.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
					t.Fatalf("405 Content-Type = %q, want JSON error", ct)
				}
				if !strings.Contains(recorder.Body.String(), `"error":`) {
					t.Fatalf("405 body = %q, want the admin JSON error shape", recorder.Body.String())
				}
			}
			if tc.method == http.MethodOptions && tc.wantStatus == http.StatusNoContent && recorder.Body.Len() != 0 {
				t.Fatalf("OPTIONS body = %q, want empty", recorder.Body.String())
			}
		})
	}

	// HEAD is served by the GET route: status and headers, no body.
	recorder := adminRequest(t, fixture.handler, http.MethodHead, "/v1/standalone/hosts", "admin-token", nil)
	if recorder.Code != http.StatusOK || recorder.Body.Len() != 0 {
		t.Fatalf("HEAD hosts = %d body=%q, want 200 with no body", recorder.Code, recorder.Body.String())
	}
	if ct := recorder.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
		t.Fatalf("HEAD hosts Content-Type = %q", ct)
	}
}

// The admin bearer check runs before routing, so an unauthenticated probe of a
// known admin path still receives 401 rather than a method matrix. This pins
// the existing auth-before-routing property while method handling is added.
func TestAdminHandlerMethodProbeStillRequiresAdminAuth(t *testing.T) {
	fixture := newAdminFixture(t)
	for _, method := range []string{http.MethodOptions, http.MethodDelete} {
		recorder := adminRequest(t, fixture.handler, method, "/v1/standalone/hosts", "", nil)
		if recorder.Code != http.StatusUnauthorized {
			t.Fatalf("%s without admin bearer = %d, want 401", method, recorder.Code)
		}
		if got := recorder.Header().Get("Allow"); got != "" {
			t.Fatalf("%s without admin bearer advertised Allow=%q", method, got)
		}
	}
}
