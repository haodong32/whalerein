package httpapi

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/external"
)

// TestSessionProofEndpointValidatesAndForwardsThePossessionProof proves the HTTP
// boundary refuses malformed shapes and forwards only a bounded proof for the
// authenticated session.
func TestSessionProofEndpointValidatesAndForwardsThePossessionProof(t *testing.T) {
	const route = "/v1/sessions/session-a/proof"
	device := map[string]string{"Authorization": "Bearer regional-token"}
	valid := map[string]any{
		"hostId": "host-a", "deviceId": "device-a", "channelId": "channel-a",
		"transcriptHash": base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
		"signature":      base64.RawURLEncoding.EncodeToString(make([]byte, 64)),
		"issuedAtUnixMs": 1_800_000_000_000, "expiresAtUnixMs": 1_800_000_030_000,
	}
	encode := func(value any) []byte {
		raw, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		return raw
	}

	fake := &fakeExternal{}
	server := newExternalFixture(t, fake)
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(valid), nil); got.Code != http.StatusUnauthorized {
		t.Fatalf("missing bearer returned %d", got.Code)
	}
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, []byte("{"), device); got.Code != http.StatusBadRequest {
		t.Fatalf("malformed body returned %d", got.Code)
	}
	badHost := cloneMap(valid)
	badHost["hostId"] = ""
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(badHost), device); got.Code != http.StatusBadRequest {
		t.Fatalf("invalid Host id returned %d", got.Code)
	}
	badHash := cloneMap(valid)
	badHash["transcriptHash"] = base64.RawURLEncoding.EncodeToString([]byte("short"))
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(badHash), device); got.Code != http.StatusBadRequest {
		t.Fatalf("invalid transcript hash returned %d", got.Code)
	}
	badSignature := cloneMap(valid)
	badSignature["signature"] = base64.RawURLEncoding.EncodeToString([]byte("short"))
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(badSignature), device); got.Code != http.StatusBadRequest {
		t.Fatalf("invalid signature returned %d", got.Code)
	}

	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(valid), device); got.Code != http.StatusOK {
		t.Fatalf("valid proof returned %d: %s", got.Code, got.Body.String())
	}
	if fake.registeredProof.GetSessionId() != "session-a" || fake.registeredProof.GetHostId() != "host-a" ||
		fake.relayedCredential != "regional-token" {
		t.Fatalf("registered proof=%+v credential=%q", fake.registeredProof, fake.relayedCredential)
	}

	fake.proofErr = external.ErrProofInvalid
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(valid), device); got.Code != http.StatusForbidden {
		t.Fatalf("invalid proof returned %d", got.Code)
	}
	fake.proofErr = errors.New("boom")
	if got := doRequest(t, server.PublicHandler(), http.MethodPost, route, encode(valid), device); got.Code != http.StatusInternalServerError {
		t.Fatalf("internal proof failure returned %d", got.Code)
	}

	if got := doRequest(t, newAPIFixture(t).server.PublicHandler(), http.MethodPost, route, encode(valid), device); got.Code != http.StatusNotImplemented {
		t.Fatalf("standalone session proof returned %d", got.Code)
	}
}

func cloneMap(source map[string]any) map[string]any {
	out := make(map[string]any, len(source))
	for key, value := range source {
		out[key] = value
	}
	return out
}
