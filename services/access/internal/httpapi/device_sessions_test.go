package httpapi

import (
	"context"
	"net/http"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/external"
)

type sessionEndpointFixture struct {
	fakeExternal
	read string
	err  error
}

func (s *sessionEndpointFixture) DeviceSessionPairingStatus(_ context.Context, token, hostID, operationID string) (string, error) {
	if token != "regional-token" {
		return "", external.ErrAuthorizationMismatch
	}
	s.read = hostID + "/" + operationID
	return "ready", s.err
}

// The scoped pairing outcome read stays separate from the node-sync session
// permit commands and classifies a lost or foreign operation.
func TestExternalPairingStatusHTTPContract(t *testing.T) {
	const status = "/v1/external/hosts/host-a/pairings/operation-a"
	admin := map[string]string{"Authorization": "Bearer admin-token"}
	device := map[string]string{"Authorization": "Bearer regional-token"}
	fixture := &sessionEndpointFixture{}
	server := newExternalFixture(t, fixture)
	for _, tc := range []struct {
		route   string
		headers map[string]string
		want    int
	}{
		{status, nil, http.StatusUnauthorized},
		{status, admin, http.StatusForbidden},
		{status, device, http.StatusOK},
		{"/v1/external/hosts/%2B/pairings/operation-a", device, http.StatusBadRequest},
	} {
		got := doRequest(t, server.PublicHandler(), http.MethodGet, tc.route, nil, tc.headers)
		if got.Code != tc.want {
			t.Fatalf("GET %s returned %d, expected %d", tc.route, got.Code, tc.want)
		}
	}
	if fixture.read != "host-a/operation-a" {
		t.Fatalf("wrong operation scope: %+v", fixture)
	}
	if got := doRequest(t, newExternalFixture(t, nil).PublicHandler(), http.MethodGet, status, nil, nil); got.Code != http.StatusNotImplemented {
		t.Fatalf("standalone managed read returned %d", got.Code)
	}
	fixture.err = external.ErrNotFound
	if got := doRequest(t, server.PublicHandler(), http.MethodGet, status, nil, device); got.Code != http.StatusNotFound {
		t.Fatalf("unresolved outcome returned %d", got.Code)
	}
}
