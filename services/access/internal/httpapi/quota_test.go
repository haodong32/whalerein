package httpapi

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

type quotaCall struct {
	deviceID string
	hostID   string
}

type fakeQuota struct {
	until   time.Time
	blocked bool
	err     error
	calls   []quotaCall
}

func (f *fakeQuota) RelayBlock(_ context.Context, deviceID, hostID string) (time.Time, bool, error) {
	f.calls = append(f.calls, quotaCall{deviceID: deviceID, hostID: hostID})
	if f.err != nil {
		return time.Time{}, false, f.err
	}
	return f.until, f.blocked, nil
}

func quotaFixture(t *testing.T, quota *fakeQuota) *apiFixture {
	t.Helper()
	fixture := newAPIFixture(t)
	fixture.server.deps.Quota = quota
	return fixture
}

func doQuotaRequest(handler http.Handler, method, path, token string) *httptest.ResponseRecorder {
	request := httptest.NewRequest(method, path, nil)
	if token != "" {
		request.Header.Set("Authorization", "Bearer "+token)
	}
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	return recorder
}

func TestHostAuthorityReturnsTypedQuotaExhausted(t *testing.T) {
	resetAt := time.Date(2030, 1, 2, 3, 4, 5, 0, time.UTC)
	fixture := quotaFixture(t, &fakeQuota{blocked: true, until: resetAt})
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/authority", "device-token")
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("Content-Type"); got != "application/json" {
		t.Fatalf("content type = %q", got)
	}
	want := `{"code":"quota_exhausted","reason":"quota_exhausted","meter":"relay","resetAt":"2030-01-02T03:04:05Z"}`
	if body := strings.TrimSpace(recorder.Body.String()); body != want {
		t.Fatalf("body = %s, want %s", body, want)
	}
	if len(fixture.auth.revoked) != 0 {
		t.Fatalf("quota refusal revoked a device: %v", fixture.auth.revoked)
	}
	if len(fixture.server.deps.Quota.(*fakeQuota).calls) != 1 {
		t.Fatalf("quota calls = %#v", fixture.server.deps.Quota.(*fakeQuota).calls)
	}
}

func TestRelayQuotaRefusesDeviceDataPlaneRequests(t *testing.T) {
	quota := &fakeQuota{blocked: true, until: time.Now().Add(time.Hour)}
	fixture := quotaFixture(t, quota)
	for _, request := range []struct {
		method, path string
	}{
		{http.MethodPost, "/v1/hosts/h1/requests"},
		{http.MethodGet, "/v1/requests/r1"},
		{http.MethodPost, "/v1/requests/r1/heartbeat"},
	} {
		recorder := doQuotaRequest(fixture.server.PublicHandler(), request.method, request.path, "device-token")
		if recorder.Code != http.StatusTooManyRequests {
			t.Fatalf("%s %s status = %d, body = %s", request.method, request.path, recorder.Code, recorder.Body.String())
		}
		if !strings.Contains(recorder.Body.String(), `"code":"quota_exhausted"`) ||
			!strings.Contains(recorder.Body.String(), `"meter":"relay"`) {
			t.Fatalf("%s %s body = %s", request.method, request.path, recorder.Body.String())
		}
	}
	if len(fixture.requests.submitted) != 0 {
		t.Fatal("a blocked submit reached the request service")
	}
	// The request routes must resolve the request's own Host. A Device can have
	// grants in several workspaces; an empty Host falls back to the newest
	// grant and can consult the wrong workspace's block.
	calls := quota.calls
	if len(calls) != 3 {
		t.Fatalf("quota calls = %#v", calls)
	}
	for _, call := range calls {
		if call.hostID != "h1" {
			t.Fatalf("quota consulted host %q, want the request's host h1", call.hostID)
		}
	}
}

func TestRelayQuotaExemptsControlPlaneCalls(t *testing.T) {
	quota := &fakeQuota{blocked: true, until: time.Now().Add(time.Hour)}
	fixture := quotaFixture(t, quota)
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodDelete, "/v1/devices/d1", "admin-token")
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("device removal status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
	if len(fixture.auth.revoked) != 1 || fixture.auth.revoked[0] != "d1" {
		t.Fatalf("revoked = %#v", fixture.auth.revoked)
	}
	if len(quota.calls) != 0 {
		t.Fatalf("control-plane call consulted quota: %#v", quota.calls)
	}

	// Host discovery is also control-plane: a blocked Device can still list
	// its Hosts to decide what to remove.
	recorder = doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts", "device-token")
	if recorder.Code != http.StatusOK {
		t.Fatalf("host list status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
	if len(quota.calls) != 0 {
		t.Fatalf("host list consulted quota: %#v", quota.calls)
	}
}

func TestRelayQuotaCheckFailureFailsOpen(t *testing.T) {
	quota := &fakeQuota{err: errors.New("sqlite unavailable")}
	fixture := quotaFixture(t, quota)
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/authority", "device-token")
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
	if len(quota.calls) != 1 {
		t.Fatalf("quota calls = %#v", quota.calls)
	}
}

func TestRelayQuotaUnblockedRequestProceeds(t *testing.T) {
	fixture := quotaFixture(t, &fakeQuota{blocked: false})
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/authority", "device-token")
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
}

func TestRelayQuotaNoCheckerKeepsOldBehavior(t *testing.T) {
	fixture := newAPIFixture(t)
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/authority", "device-token")
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d, body = %s", recorder.Code, recorder.Body.String())
	}
}

func TestQuotaResponseIsNotAProtocolErrorDocument(t *testing.T) {
	resetAt := time.Date(2030, 1, 2, 3, 4, 5, 0, time.UTC)
	fixture := quotaFixture(t, &fakeQuota{blocked: true, until: resetAt})
	recorder := doQuotaRequest(fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/authority", "device-token")
	body, err := io.ReadAll(recorder.Result().Body)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(body), `"code":5`) || strings.Contains(string(body), "unauthorized") {
		t.Fatalf("quota refusal looks like a credential error: %s", body)
	}
}
