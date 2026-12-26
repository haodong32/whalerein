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

// Every admin route must implement the complete documented method matrix, not
// just the sampled combinations above: an authenticated wrong method is a JSON
// 405 with the exact Allow set, OPTIONS is 204 with the same Allow, HEAD rides a
// GET route with no body, and an unauthenticated probe of any method on any
// route is 401 with no Allow (it must not disclose the matrix).
func TestAdminHandlerMethodMatrixCoversEveryRouteAndMethod(t *testing.T) {
	fixture := newAdminFixture(t)
	routes := []struct {
		pattern string
		path    string
		allow   string
		allowed map[string]bool
	}{
		{pattern: "POST /v1/standalone/host-enrollment-tokens", path: "/v1/standalone/host-enrollment-tokens", allow: "OPTIONS, POST",
			allowed: map[string]bool{http.MethodPost: true}},
		{pattern: "GET /v1/standalone/hosts", path: "/v1/standalone/hosts", allow: "OPTIONS, GET, HEAD",
			allowed: map[string]bool{http.MethodGet: true, http.MethodHead: true}},
		{pattern: "POST /v1/standalone/hosts/{host_id}/revoke", path: "/v1/standalone/hosts/host-1/revoke", allow: "OPTIONS, POST",
			allowed: map[string]bool{http.MethodPost: true}},
		{pattern: "GET /v1/standalone/devices", path: "/v1/standalone/devices", allow: "OPTIONS, GET, HEAD",
			allowed: map[string]bool{http.MethodGet: true, http.MethodHead: true}},
		{pattern: "DELETE /v1/devices/{device_id}", path: "/v1/devices/device-1", allow: "OPTIONS, DELETE",
			allowed: map[string]bool{http.MethodDelete: true}},
	}
	methods := []string{
		http.MethodGet, http.MethodPost, http.MethodPut,
		http.MethodPatch, http.MethodDelete, http.MethodHead, http.MethodOptions,
	}
	for _, route := range routes {
		for _, method := range methods {
			// Authenticated matrix behavior.
			recorder := adminRequest(t, fixture.handler, method, route.path, "admin-token", nil)
			switch {
			case method == http.MethodOptions:
				if recorder.Code != http.StatusNoContent || recorder.Body.Len() != 0 {
					t.Fatalf("%s %s = %d body=%q, want 204 with no body",
						route.pattern, method, recorder.Code, recorder.Body.String())
				}
				if got := recorder.Header().Get("Allow"); got != route.allow {
					t.Fatalf("%s %s Allow = %q, want %q", route.pattern, method, got, route.allow)
				}
			case route.allowed[method]:
				if recorder.Code >= 400 {
					t.Fatalf("%s %s = %d, want the route handler: %s",
						route.pattern, method, recorder.Code, recorder.Body.String())
				}
				if method == http.MethodHead && recorder.Body.Len() != 0 {
					t.Fatalf("%s HEAD body = %q, want empty", route.pattern, recorder.Body.String())
				}
				if method != http.MethodDelete {
					if ct := recorder.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
						t.Fatalf("%s %s Content-Type = %q, want JSON", route.pattern, method, ct)
					}
				}
			default:
				if recorder.Code != http.StatusMethodNotAllowed {
					t.Fatalf("%s %s = %d, want 405", route.pattern, method, recorder.Code)
				}
				if got := recorder.Header().Get("Allow"); got != route.allow {
					t.Fatalf("%s %s Allow = %q, want %q", route.pattern, method, got, route.allow)
				}
				if ct := recorder.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
					t.Fatalf("%s %s 405 Content-Type = %q, want JSON", route.pattern, method, ct)
				}
				if !strings.Contains(recorder.Body.String(), `"error":"invalid_request"`) {
					t.Fatalf("%s %s 405 body = %q, want invalid_request", route.pattern, method, recorder.Body.String())
				}
			}

			// Auth runs before routing: no token never learns the matrix.
			unauthenticated := adminRequest(t, fixture.handler, method, route.path, "", nil)
			if unauthenticated.Code != http.StatusUnauthorized {
				t.Fatalf("%s %s without token = %d, want 401", route.pattern, method, unauthenticated.Code)
			}
			if got := unauthenticated.Header().Get("Allow"); got != "" {
				t.Fatalf("%s %s without token advertised Allow=%q", route.pattern, method, got)
			}
			if !strings.Contains(unauthenticated.Body.String(), `"error":"unauthorized"`) {
				t.Fatalf("%s %s without token body = %q, want unauthorized", route.pattern, method, unauthenticated.Body.String())
			}
		}
	}

	// Unknown paths still answer the JSON 404 matrix for every method, and an
	// unauthenticated request to an unknown path is 401 rather than 404.
	for _, method := range methods {
		recorder := adminRequest(t, fixture.handler, method, "/v1/standalone/unknown", "admin-token", nil)
		if recorder.Code != http.StatusNotFound {
			t.Fatalf("%s unknown path = %d, want 404", method, recorder.Code)
		}
		if got := recorder.Header().Get("Allow"); got != "" {
			t.Fatalf("%s unknown path advertised Allow=%q", method, got)
		}
		if !strings.Contains(recorder.Body.String(), `"error":"not_found"`) {
			t.Fatalf("%s unknown path body = %q, want not_found", method, recorder.Body.String())
		}
		unauthenticated := adminRequest(t, fixture.handler, method, "/v1/standalone/unknown", "", nil)
		if unauthenticated.Code != http.StatusUnauthorized {
			t.Fatalf("%s unknown path without token = %d, want 401", method, unauthenticated.Code)
		}
	}
}
