package httpapi

import (
	"encoding/base64"
	"encoding/json"
	"net/http"
	"net/url"
	"strings"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

func TestIdentifierValidatorsMatchSharedContract(t *testing.T) {
	// Routing ids exclude the channel delimiters ("/", "#", "+", "*"), the
	// canonical "|" separator and path-unsafe "."/".."/"\\". Host ids also
	// exclude ":" because the Host bearer credential is
	// "host:<host_id>:<password>". Other printable punctuation remains valid
	// and is percent-encoded at HTTP path boundaries.
	hostPunctuation := []string{"host@1", "host=1", "host~1", "host!1", "studio.mac", "team?mac", "team%20mac", "team&mac", "team;mac"}
	for _, value := range hostPunctuation {
		if !validHostID(value) || !validHostIDPath(value) {
			t.Fatalf("valid Host ID rejected: %q", value)
		}
	}
	devicePunctuation := []string{"device@1", "device=1", "device~1", "device!1", "device:1", "studio.mac", "dev?1", "dev%201", "dev&1", "dev;1"}
	for _, value := range devicePunctuation {
		if !validDeviceID(value) || !validDeviceIDPath(value) {
			t.Fatalf("valid Device ID rejected: %q", value)
		}
	}
	if !validHostID(strings.Repeat("h", 200)) || !validHostIDPath(strings.Repeat("h", 200)) {
		t.Fatal("200-byte Host ID was rejected")
	}
	for _, value := range []string{"", "host|1", "host id", "host\tid", "host\nid", strings.Repeat("h", 201), "hôst",
		"host+1", "host*1", "host#1", "host/1", "host:1", ".", "..", `a\b`} {
		if validHostID(value) {
			t.Fatalf("invalid Host ID accepted: %q", value)
		}
	}
	for _, value := range []string{"", "device|1", "device id", "device\tid", "device\nid", strings.Repeat("d", 201), "dé",
		"device+1", "device*1", "device#1", "device/1", ".", "..", `a\b`} {
		if validDeviceID(value) {
			t.Fatalf("invalid Device ID accepted: %q", value)
		}
	}
	for _, value := range []string{".", "..", "a/b", `a\b`, "host+1", "host:1"} {
		if validHostIDPath(value) {
			t.Fatalf("path-unsafe Host ID accepted: %q", value)
		}
	}
	for _, value := range []string{".", "..", "a/b", `a\b`, "device+1"} {
		if validDeviceIDPath(value) {
			t.Fatalf("path-unsafe Device ID accepted: %q", value)
		}
	}

	for _, value := range []string{"session@1", "session~1", "sess/ü", strings.Repeat("s", 512)} {
		if !validSessionID(value) {
			t.Fatalf("valid session ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "session|1", "sess\n1", string([]byte{0xff}), strings.Repeat("s", 513)} {
		if validSessionID(value) {
			t.Fatalf("invalid session ID accepted: %q", value)
		}
	}
	if !validSessionIDPath("sessü") || !validSessionIDPath(strings.Repeat("s", 512)) {
		t.Fatal("valid path-safe session ID rejected")
	}
	for _, value := range []string{"a/b", `a\b`, ".", "..", "session|1", strings.Repeat("s", 513)} {
		if validSessionIDPath(value) {
			t.Fatalf("path-unsafe session ID accepted: %q", value)
		}
	}

	// channel_id is an opaque body field, never a WebSocket channel segment, so
	// channel punctuation stays valid there.
	for _, value := range []string{"channel@1", "channel=1", "channel~1", "channel/1", "channel+1", "channel#1", "channel*1", strings.Repeat("c", 128)} {
		if !validChannelID(value) {
			t.Fatalf("valid channel ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "channel|1", "channel id", strings.Repeat("c", 129)} {
		if validChannelID(value) {
			t.Fatalf("invalid channel ID accepted: %q", value)
		}
	}
	if !validOpaqueIDPath("op@1") || !validOpaqueIDPath(strings.Repeat("o", 128)) {
		t.Fatal("valid opaque ID rejected")
	}
	for _, value := range []string{"op|1", "op id", "op/1", "..", strings.Repeat("o", 129)} {
		if validOpaqueIDPath(value) {
			t.Fatalf("invalid opaque ID accepted: %q", value)
		}
	}
}

func invitationBody(t *testing.T, hostID string) []byte {
	t.Helper()
	body, err := json.Marshal(map[string]string{
		"hostId":         hostID,
		"signedAtUnixMs": "1700000000000",
		"signature":      testEdSignature,
		"pqSignature":    testPqSignature,
	})
	if err != nil {
		t.Fatal(err)
	}
	return body
}

func TestHTTPRoutesAcceptContractValidIdentifiers(t *testing.T) {
	f := newAPIFixture(t)
	hosts := []string{
		"host@1", "host=1", "host~1", "host!1", "studio.mac", "team?mac",
		"team%20mac", "team&mac", "team;mac", strings.Repeat("h", 200),
	}
	for _, hostID := range hosts {
		f.auth.activeHosts[hostID] = true
		f.pairing.invited = ""
		recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/pairing/invitations", invitationBody(t, hostID), nil)
		if recorder.Code != http.StatusOK || f.pairing.invited != hostID {
			t.Fatalf("invitation for %q: status=%d body=%s invited=%q", hostID, recorder.Code, recorder.Body.String(), f.pairing.invited)
		}
		recorder = doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/"+url.PathEscape(hostID)+"/authority", nil,
			map[string]string{"Authorization": "Bearer device-token"})
		if recorder.Code != http.StatusNoContent {
			t.Fatalf("authority for %q: status=%d body=%s", hostID, recorder.Code, recorder.Body.String())
		}
		recorder = doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/"+url.PathEscape(hostID)+"/directory", nil,
			map[string]string{"Authorization": "Bearer invitation-token"})
		if recorder.Code != http.StatusOK {
			t.Fatalf("directory for %q: status=%d body=%s", hostID, recorder.Code, recorder.Body.String())
		}
	}

	for _, deviceID := range []string{"device@1", "device:1", "studio.mac", "dev?1", "dev%201", "dev&1", "dev;1"} {
		f.auth.revoked = nil
		recorder := doRequest(t, f.server.PublicHandler(), http.MethodDelete, "/v1/devices/"+url.PathEscape(deviceID), nil,
			map[string]string{"Authorization": "Bearer admin-token"})
		if recorder.Code != http.StatusNoContent || len(f.auth.revoked) != 1 || f.auth.revoked[0] != deviceID {
			t.Fatalf("delete device %q: status=%d body=%s revoked=%v", deviceID, recorder.Code, recorder.Body.String(), f.auth.revoked)
		}
	}
	revokeBody := []byte(`{"signedAtUnixMs":"1700000000001","signature":"` + testEdSignature + `","pqSignature":"` + testPqSignature + `","grantId":"grant-a","grantGeneration":"1"}`)
	for _, tc := range []struct{ host, device, grantKey string }{
		{"host@1", "device=1", "host@1|device=1"},
		{"team?mac", "dev?1", "team?mac|dev?1"},
		{"team%20mac", "dev%201", "team%20mac|dev%201"},
		{"team&mac", "dev&1", "team&mac|dev&1"},
		{"team;mac", "dev;1", "team;mac|dev;1"},
	} {
		f.auth.hostGrants = nil
		recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost,
			"/v1/hosts/"+url.PathEscape(tc.host)+"/devices/"+url.PathEscape(tc.device)+"/revocation",
			revokeBody, nil)
		if recorder.Code != http.StatusNoContent || len(f.auth.hostGrants) != 1 || f.auth.hostGrants[0] != tc.grantKey {
			t.Fatalf("revocation %q/%q: status=%d body=%s grants=%v", tc.host, tc.device, recorder.Code, recorder.Body.String(), f.auth.hostGrants)
		}
	}

	fake := &fakeExternal{operation: &whalereinv1.OperationStatus{OperationId: "op@1", HostId: "host@1"}}
	server := newExternalFixture(t, fake)
	for _, sessionID := range []string{"session@1", "session~1", strings.Repeat("s", 129), strings.Repeat("s", 512), "sessü"} {
		body, err := json.Marshal(map[string]any{
			"hostId": "host@1", "deviceId": "device=1", "channelId": "channel~1",
			"transcriptHash": base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			"signature":      base64.RawURLEncoding.EncodeToString(make([]byte, 64)),
			"issuedAtUnixMs": 1_800_000_000_000, "expiresAtUnixMs": 1_800_000_030_000,
		})
		if err != nil {
			t.Fatal(err)
		}
		recorder := doRequest(t, server.PublicHandler(), http.MethodPost,
			"/v1/sessions/"+url.PathEscape(sessionID)+"/proof", body,
			map[string]string{"Authorization": "Bearer regional-token"})
		if recorder.Code != http.StatusOK {
			t.Fatalf("session proof for %q: status=%d body=%s", sessionID, recorder.Code, recorder.Body.String())
		}
		if got := fake.registeredProof.GetSessionId(); got != sessionID {
			t.Fatalf("session id = %q, want %q", got, sessionID)
		}
	}
	recorder := doRequest(t, server.PublicHandler(), http.MethodGet, "/v1/operations/op@1", nil,
		map[string]string{"Authorization": "Bearer admin-token"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("operation status: status=%d body=%s", recorder.Code, recorder.Body.String())
	}
}

func TestHTTPRoutesRejectInvalidIdentifiers(t *testing.T) {
	f := newAPIFixture(t)
	for _, hostID := range []string{"host|1", "host id", "host+1", "host#1", "host*1", "host:1", "team:mac", ".", "..", `a\b`, strings.Repeat("h", 201)} {
		f.pairing.invited = ""
		recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/pairing/invitations", invitationBody(t, hostID), nil)
		assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
		if got := errorMessage(t, recorder); got != "invalid identifier" {
			t.Fatalf("invitation %q message = %q", hostID, got)
		}
		if f.pairing.invited != "" {
			t.Fatalf("invalid Host reached pairing: %q", f.pairing.invited)
		}
	}
	for _, tc := range []struct{ method, path, token string }{
		{http.MethodGet, "/v1/hosts/bad%7Cid/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/" + strings.Repeat("h", 201) + "/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/host+1/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/team:mac/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/%2E/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/%2E%2E/authority", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/a%5Cb/authority", "Bearer device-token"},
		{http.MethodDelete, "/v1/devices/bad%7Cid", "Bearer admin-token"},
		{http.MethodDelete, "/v1/devices/device+1", "Bearer admin-token"},
		{http.MethodDelete, "/v1/devices/%2E", "Bearer admin-token"},
		{http.MethodDelete, "/v1/devices/%2E%2E", "Bearer admin-token"},
		{http.MethodDelete, "/v1/devices/a%5Cb", "Bearer admin-token"},
		{http.MethodGet, "/v1/hosts/bad%7Cid/directory", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/team:mac/directory", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/%2E/directory", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/%2E%2E/directory", "Bearer device-token"},
		{http.MethodGet, "/v1/hosts/a%5Cb/directory", "Bearer device-token"},
		{http.MethodPost, "/v1/hosts/host-a/devices/%2E%2E/revocation", ""},
		{http.MethodPost, "/v1/hosts/host-a/devices/a%5Cb/revocation", ""},
		{http.MethodPost, "/v1/hosts/%2E%2E/devices/device-a/revocation", ""},
		{http.MethodPost, "/v1/hosts/a%5Cb/devices/device-a/revocation", ""},
	} {
		recorder := doRequest(t, f.server.PublicHandler(), tc.method, tc.path, nil,
			map[string]string{"Authorization": tc.token})
		assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
	}

	fake := &fakeExternal{}
	server := newExternalFixture(t, fake)
	validBody, err := json.Marshal(map[string]any{
		"hostId": "host-a", "deviceId": "device-a", "channelId": "channel-a",
		"transcriptHash": base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
		"signature":      base64.RawURLEncoding.EncodeToString(make([]byte, 64)),
		"issuedAtUnixMs": 1_800_000_000_000, "expiresAtUnixMs": 1_800_000_030_000,
	})
	if err != nil {
		t.Fatal(err)
	}
	device := map[string]string{"Authorization": "Bearer regional-token"}
	for _, sessionID := range []string{"bad%7Cid", strings.Repeat("s", 513)} {
		recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/sessions/"+sessionID+"/proof", validBody, device)
		assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
		if got := errorMessage(t, recorder); got != "invalid identifier" {
			t.Fatalf("session path %q message = %q", sessionID, got)
		}
	}
	for _, key := range []string{"hostId", "deviceId", "channelId"} {
		bodyMap := map[string]any{
			"hostId": "host-a", "deviceId": "device-a", "channelId": "channel-a",
			"transcriptHash": base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			"signature":      base64.RawURLEncoding.EncodeToString(make([]byte, 64)),
			"issuedAtUnixMs": 1_800_000_000_000, "expiresAtUnixMs": 1_800_000_030_000,
		}
		bodyMap[key] = "bad|id"
		body, err := json.Marshal(bodyMap)
		if err != nil {
			t.Fatal(err)
		}
		recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/sessions/session-a/proof", body, device)
		assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
		if got := errorMessage(t, recorder); got != "invalid identifier" {
			t.Fatalf("session body %s message = %q", key, got)
		}
	}
	// Routing host/device ids in the proof body obey the channel-safe alphabet.
	for _, tc := range []struct{ key, value string }{
		{"hostId", "host+1"}, {"hostId", "team:mac"},
		{"deviceId", "device+1"}, {"deviceId", "device#1"},
		{"hostId", "."}, {"hostId", ".."}, {"hostId", `a\b`},
		{"deviceId", "."}, {"deviceId", ".."}, {"deviceId", `a\b`},
	} {
		bodyMap := map[string]any{
			"hostId": "host-a", "deviceId": "device-a", "channelId": "channel-a",
			"transcriptHash": base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			"signature":      base64.RawURLEncoding.EncodeToString(make([]byte, 64)),
			"issuedAtUnixMs": 1_800_000_000_000, "expiresAtUnixMs": 1_800_000_030_000,
		}
		bodyMap[tc.key] = tc.value
		body, err := json.Marshal(bodyMap)
		if err != nil {
			t.Fatal(err)
		}
		recorder := doRequest(t, server.PublicHandler(), http.MethodPost, "/v1/sessions/session-a/proof", body, device)
		assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
		if got := errorMessage(t, recorder); got != "invalid identifier" {
			t.Fatalf("session body %s=%q message = %q", tc.key, tc.value, got)
		}
	}
}
