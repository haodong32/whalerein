package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/standalone"
)

// fakeStandalone records the public enrollment business call.
type fakeStandalone struct {
	enrollment standalone.EnrollResponse
	err        error
	calls      int
	clientKey  string
	request    standalone.EnrollRequest
}

func (f *fakeStandalone) Enroll(_ context.Context, clientKey string, request standalone.EnrollRequest) (standalone.EnrollResponse, error) {
	f.calls++
	f.clientKey = clientKey
	f.request = request
	if f.err != nil {
		return standalone.EnrollResponse{}, f.err
	}
	return f.enrollment, nil
}

// newExternalAPIFixture builds the same public surface without the Standalone
// enrollment seam, which is the External (Cloud) mode wiring.
func newExternalAPIFixture(t *testing.T) *Server {
	t.Helper()
	base := newAPIFixture(t)
	server, err := New(Dependencies{
		Auth: base.auth, Pairing: base.pairing, Directory: base.directory, Readiness: base.ready,
		Metrics: diagnostics.NewMetrics(), Masker: diagnostics.NewMasker(),
		Logger:       slog.New(slog.NewTextHandler(io.Discard, nil)),
		MaxBodyBytes: 1 << 20,
	})
	if err != nil {
		t.Fatal(err)
	}
	return server
}

// TestRouteTableSnapshot... the standalone enrollment route is deliberately
// added to the public table only in Standalone mode.
func standaloneEnrollmentPath() string { return "/v1/standalone/hosts/enroll" }

// TestPublicEnrollmentRouteIsStandaloneOnly is the AC-13 boundary proof: the
// public Standalone port exposes exactly the enrollment route, while External
// mode registers no /v1/standalone/* route at all and answers 404 for every
// admin or enrollment path.
func TestPublicEnrollmentRouteIsStandaloneOnly(t *testing.T) {
	fixture := newAPIFixture(t)
	body := []byte(`{"token":"` + strings.Repeat("A", 43) + `"}`)
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), body, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("standalone enrollment status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var response standalone.EnrollResponse
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.HostID != "host-1" || response.RelayCredential != "relay-credential" {
		t.Fatalf("response = %+v", response)
	}
	if fixture.standalone.calls != 1 || fixture.standalone.request.Token == "" {
		t.Fatalf("business call = %d request = %+v", fixture.standalone.calls, fixture.standalone.request)
	}
	// The resolver-derived client key is the direct peer address.
	if fixture.standalone.clientKey != "192.0.2.1" {
		t.Fatalf("client key = %q", fixture.standalone.clientKey)
	}

	external := newExternalAPIFixture(t)
	for _, path := range []string{
		standaloneEnrollmentPath(),
		"/v1/standalone/host-enrollment-tokens",
		"/v1/standalone/hosts",
		"/v1/standalone/hosts/host-1/revoke",
		"/v1/standalone/devices",
	} {
		recorder := doRequest(t, external.PublicHandler(), http.MethodPost, path, body,
			map[string]string{"Authorization": "Bearer admin-token"})
		if recorder.Code != http.StatusNotFound {
			t.Fatalf("external %s = %d body=%s", path, recorder.Code, recorder.Body.String())
		}
	}
	// The External public route table itself is unchanged.
	for _, route := range routeTable(external.publicRoutes()) {
		if strings.Contains(route, "standalone") {
			t.Fatalf("external route table contains %q", route)
		}
	}
}

// TestPublicEnrollmentMapsErrorClasses pins the 401/409/410/429/400 mapping and
// the fixed bodies, including the Retry-After header.
func TestPublicEnrollmentMapsErrorClasses(t *testing.T) {
	body := []byte(`{"token":"` + strings.Repeat("A", 43) + `"}`)
	cases := []struct {
		name       string
		err        error
		wantStatus int
		wantBody   string
		wantRetry  bool
	}{
		{"invalid token", standalone.ErrTokenInvalid, http.StatusUnauthorized, `"error":"token_invalid"`, false},
		{"expired token", standalone.ErrTokenExpired, http.StatusGone, `"error":"token_expired"`, false},
		{"used token", standalone.ErrTokenUsed, http.StatusConflict, `"error":"token_used"`, false},
		{"rate limited", &standalone.RateLimitedError{RetryAfter: 2 * time.Second}, http.StatusTooManyRequests, `"error":"rate_limited"`, true},
		{"invalid request", &standalone.InvalidRequestError{Message: "hostId is not a routable host id"},
			http.StatusBadRequest, `"error":"invalid_request"`, false},
		{"internal", errors.New("database gone"), http.StatusInternalServerError, `"error":"internal"`, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newAPIFixture(t)
			fixture.standalone.err = tc.err
			recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
				standaloneEnrollmentPath(), body, nil)
			if recorder.Code != tc.wantStatus {
				t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
			}
			if !strings.Contains(recorder.Body.String(), tc.wantBody) {
				t.Fatalf("body = %s, want %s", recorder.Body.String(), tc.wantBody)
			}
			if tc.wantRetry {
				if got := recorder.Header().Get("Retry-After"); got != "2" {
					t.Fatalf("Retry-After = %q", got)
				}
			}
			if strings.Contains(recorder.Body.String(), "database gone") {
				t.Fatal("internal error leaked the store error")
			}
			if strings.Contains(recorder.Body.String(), strings.Repeat("A", 43)) {
				t.Fatal("error body echoed the submitted token")
			}
			if got := recorder.Header().Get("Cache-Control"); got != "no-store" {
				t.Fatalf("Cache-Control = %q", got)
			}
		})
	}
}

func TestPublicEnrollmentValidatesBody(t *testing.T) {
	fixture := newAPIFixture(t)
	// Missing or wrong media type is an invalid_request, not the generic proto
	// 415: the enrollment contract has no such class.
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), []byte(`{}`), map[string]string{"Content-Type": "text/plain"})
	if recorder.Code != http.StatusBadRequest || !strings.Contains(recorder.Body.String(), "invalid_request") {
		t.Fatalf("media type = %d %s", recorder.Code, recorder.Body.String())
	}
	recorder = doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), []byte(`{"token":`), nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("malformed body = %d %s", recorder.Code, recorder.Body.String())
	}
	// A newer Hub's additive fields are ignored.
	recorder = doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(),
		[]byte(`{"token":"tok","hostId":"host-1","futureField":{"nested":true}}`), nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("additive field = %d %s", recorder.Code, recorder.Body.String())
	}
	if fixture.standalone.request.HostID != "host-1" {
		t.Fatalf("decoded request = %+v", fixture.standalone.request)
	}
	// An oversized body is refused before the business call.
	oversized := []byte(`{"token":"` + strings.Repeat("A", 70<<10) + `"}`)
	fixture.standalone.calls = 0
	recorder = doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), oversized, nil)
	if recorder.Code != http.StatusBadRequest || fixture.standalone.calls != 0 {
		t.Fatalf("oversized body = %d calls=%d", recorder.Code, fixture.standalone.calls)
	}
}

// TestPublicEnrollmentRateLimitHeaderComesFromBusinessError proves the handler
// passes the limiter's retry delay through as Retry-After seconds.
func TestPublicEnrollmentRateLimitHeaderComesFromBusinessError(t *testing.T) {
	fixture := newAPIFixture(t)
	fixture.standalone.err = &standalone.RateLimitedError{RetryAfter: 1500 * time.Millisecond}
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), []byte(`{"token":"tok"}`), nil)
	if got := recorder.Header().Get("Retry-After"); got != "2" {
		t.Fatalf("Retry-After = %q", got)
	}
}

// TestPublicEnrollmentClientKeyFailsClosedOnUnknownAddress proves the limiter
// key falls back to the shared bucket for an unresolvable client.
func TestPublicEnrollmentClientKeyFailsClosedOnUnknownAddress(t *testing.T) {
	fixture := newAPIFixture(t)
	request := httptest.NewRequest(http.MethodPost, standaloneEnrollmentPath(),
		strings.NewReader(`{"token":"tok"}`))
	request.Header.Set("Content-Type", "application/json")
	request.RemoteAddr = "not-an-address"
	recorder := httptest.NewRecorder()
	fixture.server.PublicHandler().ServeHTTP(recorder, request)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if fixture.standalone.clientKey != "" {
		t.Fatalf("unresolvable client key = %q", fixture.standalone.clientKey)
	}
}

// The enrollment route answers 400 "request body is not valid JSON" for a
// malformed body. A body carrying a second JSON document after the request is
// not one well-formed request: the decoder must consume the whole body instead
// of silently enrolling from the first document and ignoring the rest.
func TestPublicEnrollmentRejectsTrailingJSON(t *testing.T) {
	fixture := newAPIFixture(t)
	token := strings.Repeat("A", 43)
	body := []byte(`{"token":"` + token + `"}{"token":"` + token + `"}`)
	recorder := doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), body, nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("status = %d body=%s, want 400 for trailing data", recorder.Code, recorder.Body.String())
	}
	if fixture.standalone.calls != 0 {
		t.Fatalf("enrollment business call ran for a malformed body (%d calls)", fixture.standalone.calls)
	}
	// The same body with surrounding whitespace and no second document is
	// still accepted.
	valid := []byte("{\"token\":\"" + token + "\"}\n\t ")
	recorder = doRequest(t, fixture.server.PublicHandler(), http.MethodPost,
		standaloneEnrollmentPath(), valid, nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("valid body status = %d body=%s", recorder.Code, recorder.Body.String())
	}
}
