package httpapi

import (
	"context"
	"net/http"
	"slices"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
)

type fakeExternalDevice struct {
	fakeExternal
	err      error
	received []string
}

func (f *fakeExternalDevice) PairDevice(_ context.Context, a *whalereinv1.ExternalAuthorization, c *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error) {
	f.received = []string{a.GetPurpose(), c.GetDeviceId(), c.GetClaimId()}
	return &whalereinv1.PairingClaimResponse{ClaimId: c.GetClaimId()}, f.err
}

func TestCloudPairingHTTPRequiresThePortableAuthorizationAndClaim(t *testing.T) {
	const path = "/v1/enrollments/devices/pairing"
	const body = `{"authorization":{"purpose":"device_pairing"},"claim":{"deviceId":"device","claimId":"operation"}}`
	fake := &fakeExternalDevice{}
	server := newExternalFixture(t, fake)
	for _, tc := range []struct {
		name   string
		body   string
		err    error
		status int
	}{
		{"bearer alone", "", nil, http.StatusBadRequest},
		{"malformed", "{", nil, http.StatusBadRequest},
		{"missing claim", `{"authorization":{}}`, nil, http.StatusBadRequest},
		{"bad claim", `{"authorization":{},"claim":[]}`, nil, http.StatusBadRequest},
		{"mismatch", body, external.ErrAuthorizationMismatch, http.StatusForbidden},
		{"expired", body, external.ErrAuthorizationExpired, http.StatusGone},
		{"scope present", body, nil, http.StatusOK},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fake.err = tc.err
			response := doRequest(t, server.PublicHandler(), http.MethodPost, path, []byte(tc.body),
				map[string]string{adminHeaderName: "Bearer account"})
			if response.Code != tc.status {
				t.Fatalf("HTTP status %d, want %d", response.Code, tc.status)
			}
		})
	}
	if !slices.Equal(fake.received, []string{"device_pairing", "device", "operation"}) {
		t.Fatal("body did not preserve the claim scope")
	}
	standalone := newAPIFixture(t)
	if got := doRequest(t, standalone.server.PublicHandler(), http.MethodPost, path, []byte(body), nil).Code; got != http.StatusNotImplemented {
		t.Fatalf("Standalone pairing response %d", got)
	}
}

func TestAccountBearerDoesNotAuthenticateAsARegionalDevice(t *testing.T) {
	fixture := newAPIFixture(t)
	account := map[string]string{"Authorization": "Bearer cloud-account-fixture"}
	device := map[string]string{"Authorization": "Bearer device-token"}
	for _, check := range []struct {
		headers map[string]string
		status  int
	}{
		{account, http.StatusUnauthorized},
		{device, http.StatusOK},
	} {
		reply := doRequest(t, fixture.server.PublicHandler(), http.MethodGet, "/v1/hosts", nil, check.headers)
		if reply.Code != check.status {
			t.Fatalf("regional directory returned %d, want %d", reply.Code, check.status)
		}
	}
}
