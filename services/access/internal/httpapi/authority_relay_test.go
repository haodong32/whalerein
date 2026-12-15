package httpapi

import (
	"encoding/base64"
	"errors"
	"net/http"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"google.golang.org/protobuf/proto"
)

// TestRelayAuthorityEndpointForwardsOnlyAWellFormedEnvelope proves the HTTP
// boundary authenticates the bearer, decodes the Cloud envelope, binds it to the
// path Host, and classifies the external refusal.
func TestRelayAuthorityEndpointForwardsOnlyAWellFormedEnvelope(t *testing.T) {
	encode := func(t *testing.T, authority *whalereinv1.ScopedAuthority) []byte {
		t.Helper()
		raw, err := proto.Marshal(authority)
		if err != nil {
			t.Fatal(err)
		}
		return []byte(`{"authority":"` + base64.RawURLEncoding.EncodeToString(raw) + `"}`)
	}
	authority := &whalereinv1.ScopedAuthority{HostId: "host-a", DeviceId: "device-a", SessionId: "session-a"}
	validBody := encode(t, authority)
	device := map[string]string{"Authorization": "Bearer regional-token"}
	const route = "/v1/hosts/host-a/authority"

	fake := &fakeExternal{}
	server := newExternalFixture(t, fake)
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, validBody, nil); got.Code != http.StatusUnauthorized {
		t.Fatalf("missing bearer returned %d", got.Code)
	}
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, []byte("{"), device); got.Code != http.StatusBadRequest {
		t.Fatalf("malformed body returned %d", got.Code)
	}
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, []byte(`{"authority":"not base64!"}`), device); got.Code != http.StatusBadRequest {
		t.Fatalf("invalid base64 returned %d", got.Code)
	}
	foreign := encode(t, &whalereinv1.ScopedAuthority{HostId: "other-host"})
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, foreign, device); got.Code != http.StatusBadRequest {
		t.Fatalf("foreign Host envelope returned %d", got.Code)
	}

	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, validBody, device); got.Code != http.StatusOK {
		t.Fatalf("valid envelope returned %d: %s", got.Code, got.Body.String())
	}
	if fake.relayedCredential != "regional-token" || fake.relayedAuthority.GetHostId() != "host-a" {
		t.Fatalf("relayed credential=%q authority=%+v", fake.relayedCredential, fake.relayedAuthority)
	}

	fake.relayErr = external.ErrAuthorizationMismatch
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, validBody, device); got.Code != http.StatusForbidden {
		t.Fatalf("mismatched authority returned %d", got.Code)
	}
	fake.relayErr = errors.New("boom")
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, validBody, device); got.Code != http.StatusInternalServerError {
		t.Fatalf("internal relay failure returned %d", got.Code)
	}

	// Without external mode the route advertises the typed capability error.
	if got := doRequest(t, newAPIFixture(t).server.PublicHandler(), http.MethodPost, route, validBody, device); got.Code != http.StatusNotImplemented {
		t.Fatalf("standalone authority relay returned %d", got.Code)
	}
}
