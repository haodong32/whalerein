package ws

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"testing"
	"time"
)

func TestWSRejectsPathUnsafeRoutingIdentifiers(t *testing.T) {
	ctx := context.Background()
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)

	for _, deviceID := range []string{".", "..", `a\b`} {
		token := "unsafe-device-" + deviceID
		fixture.devices[token] = DeviceIdentity{DeviceID: deviceID, SessionID: "s", ExpiresAt: time.Now().Add(time.Minute)}
		req := httptest.NewRequest(http.MethodGet, "/v1/ws", nil)
		req.Header.Set("Authorization", "Bearer "+token)
		if _, _, err := server.authenticate(req); !errors.Is(err, ErrUnauthorized) {
			t.Fatalf("path-unsafe Device id %q accepted at handshake: %v", deviceID, err)
		}
	}

	for _, hostID := range []string{".", "..", `a\b`} {
		if _, err := server.authenticateHost(ctx, "host:"+hostID+":host-credential"); !errors.Is(err, ErrUnauthorized) {
			t.Fatalf("path-unsafe Host id %q accepted by Host bearer auth: %v", hostID, err)
		}
	}
	if _, err := server.authenticateHost(ctx, "host:h:host-credential"); err != nil {
		t.Fatalf("valid Host bearer auth rejected: %v", err)
	}

	for _, hostID := range []string{".", "..", `a\b`} {
		req := httptest.NewRequest(http.MethodGet, "/v1/ws?host_id="+url.QueryEscape(hostID), nil)
		req.Header.Set("Authorization", "Bearer device-token")
		if _, _, err := server.authenticate(req); !errors.Is(err, ErrForbidden) {
			t.Fatalf("path-unsafe ?host_id=%q accepted: %v", hostID, err)
		}
	}

	// F61 routing punctuation stays accepted at the WS handshake and channels.
	fixture.grants["s/team?mac"] = true
	req := httptest.NewRequest(http.MethodGet, "/v1/ws?host_id="+url.QueryEscape("team?mac"), nil)
	req.Header.Set("Authorization", "Bearer device-token")
	principal, _, err := server.authenticate(req)
	if err != nil || principal.HostID != "team?mac" || principal.DeviceID != "d" {
		t.Fatalf("F61 Host handshake = %+v, %v", principal, err)
	}
	fixture.devices["punct-device-token"] = DeviceIdentity{
		DeviceID: "dev?1", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute),
	}
	req = httptest.NewRequest(http.MethodGet, "/v1/ws", nil)
	req.Header.Set("Authorization", "Bearer punct-device-token")
	principal, _, err = server.authenticate(req)
	if err != nil || principal.DeviceID != "dev?1" {
		t.Fatalf("F61 Device handshake = %+v, %v", principal, err)
	}
}

func TestWSPublishRejectsPathUnsafeRoutingIdentifiers(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	ctx := context.Background()
	for _, hostID := range []string{".", "..", `a\b`} {
		if err := server.PublishHeartbeatAck(ctx, hostID, "d", "req-1"); !errors.Is(err, ErrInvalidChannel) {
			t.Fatalf("path-unsafe Host id %q accepted by publish: %v", hostID, err)
		}
	}
	for _, deviceID := range []string{".", "..", `a\b`} {
		if err := server.PublishHeartbeatAck(ctx, "h", deviceID, "req-1"); !errors.Is(err, ErrInvalidChannel) {
			t.Fatalf("path-unsafe Device id %q accepted by publish: %v", deviceID, err)
		}
	}
}
