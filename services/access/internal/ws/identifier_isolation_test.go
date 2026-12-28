package ws

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/identifier"
)

// TestOpaqueRequestIDsReachTheBoundDevice proves the F1 contract end to end:
// request ids carrying channel punctuation are body/correlation values and are
// still delivered on the server-only receipt/state/heartbeat-ack lanes.
func TestOpaqueRequestIDsReachTheBoundDevice(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + httpServer.URL[len("http"):] + "/v1/ws"
	device := dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 1)
	ctx := context.Background()
	// A bound Device receives the Host presence snapshot at registration before
	// any published lane frame; consume that fact explicitly so this test reads
	// the request lanes it publishes to.
	if frame := readFrame(t, device, TypeDeliver); frame.Channel != HostPresenceChannel("h") {
		t.Fatalf("first device delivery = %q, want the Host presence snapshot", frame.Channel)
	}

	for _, requestID := range []string{"req/1", "req+1", "req#1", "req*1"} {
		if err := server.PublishHeartbeatAck(ctx, "h", "d", requestID); err != nil {
			t.Fatalf("PublishHeartbeatAck(%q) = %v", requestID, err)
		}
		frame := readFrame(t, device, TypeDeliver)
		if frame.Channel != DeviceHeartbeatAckChannel("h", "d") || frame.Correlation != requestID {
			t.Fatalf("heartbeat-ack frame = %q correlation %q, want %q/%q",
				frame.Channel, frame.Correlation, DeviceHeartbeatAckChannel("h", "d"), requestID)
		}

		if err := server.PublishRequestStateError(ctx, "h", "d", requestID, 404, ReplyHint{}); err != nil {
			t.Fatalf("PublishRequestStateError(%q) = %v", requestID, err)
		}
		frame = readFrame(t, device, TypeDeliver)
		if frame.Channel != DeviceStateChannel("h", "d") || frame.Correlation != requestID || frame.ErrorCode != 404 {
			t.Fatalf("state error frame = %q correlation %q code %d", frame.Channel, frame.Correlation, frame.ErrorCode)
		}

		if err := server.PublishRequestReceiptError(ctx, "h", "d", requestID, 503, ReplyHint{}); err != nil {
			t.Fatalf("PublishRequestReceiptError(%q) = %v", requestID, err)
		}
		frame = readFrame(t, device, TypeDeliver)
		if frame.Channel != DeviceReceiptChannel("h", "d") || frame.Correlation != requestID || frame.ErrorCode != 503 {
			t.Fatalf("receipt error frame = %q correlation %q code %d", frame.Channel, frame.Correlation, frame.ErrorCode)
		}
	}

	// A Host id with a channel delimiter cannot be addressed even though the
	// request id above may carry the same punctuation.
	if err := server.PublishHeartbeatAck(ctx, "h+1", "d", "req/1"); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("delimiter Host id accepted: %v", err)
	}
	if err := server.PublishHeartbeatAck(ctx, "h:1", "d", "req/1"); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("colon Host id accepted: %v", err)
	}
	if err := server.PublishHeartbeatAck(ctx, "h", "d+1", "req/1"); !errors.Is(err, ErrInvalidChannel) {
		t.Fatalf("delimiter Device id accepted: %v", err)
	}
}

type recordingHostAuth struct {
	hostID, credential string
	accept             func(hostID, credential string) bool
}

func (a *recordingHostAuth) AuthenticateHost(_ context.Context, hostID, credential string) (HostIdentity, error) {
	a.hostID, a.credential = hostID, credential
	if a.accept != nil && a.accept(hostID, credential) {
		return HostIdentity{HostID: hostID}, nil
	}
	return HostIdentity{}, ErrUnauthorized
}

func TestHostAndDeviceIdentifiersAreRoutableAtHandshake(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	ctx := context.Background()

	// ':' is not a valid Host id: it would be indistinguishable from the
	// bearer token's host/credential separator.
	if identifier.ValidHostID("team:mac") {
		t.Fatal("colon Host id accepted by the shared validator")
	}
	auth := &recordingHostAuth{accept: func(hostID, credential string) bool {
		return hostID == "team:mac" && credential == "relay-secret"
	}}
	server.hosts = auth
	if _, err := server.authenticateHost(ctx, "host:team:mac:relay-secret"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("ambiguous colon Host token accepted: %v", err)
	}
	if auth.hostID != "team" || auth.credential != "mac:relay-secret" {
		t.Fatalf("bearer split = hostID %q credential %q", auth.hostID, auth.credential)
	}
	// Channel delimiters in a Host id are rejected before the authority store.
	auth.hostID, auth.credential = "", ""
	if _, err := server.authenticateHost(ctx, "host:h+1:credential"); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("delimiter Host token accepted: %v", err)
	}
	if auth.hostID != "" {
		t.Fatalf("invalid Host id reached AuthenticateHost: %q", auth.hostID)
	}
	// A ':' after the parsed Host id stays part of the credential.
	auth.accept = func(hostID, credential string) bool { return hostID == "h" && credential == "pa:ss" }
	if _, err := server.authenticateHost(ctx, "host:h:pa:ss"); err != nil {
		t.Fatalf("colon in credential rejected: %v", err)
	}

	// Device permits with a delimiter-bearing device id are refused before a
	// connection (and its channel subscriptions) can be created.
	fixture.devices["bad-device-token"] = DeviceIdentity{DeviceID: "d+1", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute)}
	req := httptest.NewRequest(http.MethodGet, "/v1/ws", nil)
	req.Header.Set("Authorization", "Bearer bad-device-token")
	if _, _, err := server.authenticate(req); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("delimiter Device permit accepted: %v", err)
	}
	// ?host_id= must satisfy the Host routing alphabet too.
	req = httptest.NewRequest(http.MethodGet, "/v1/ws?host_id=team:mac", nil)
	req.Header.Set("Authorization", "Bearer device-token")
	if _, _, err := server.authenticate(req); !errors.Is(err, ErrForbidden) {
		t.Fatalf("colon ?host_id accepted: %v", err)
	}
	req = httptest.NewRequest(http.MethodGet, "/v1/ws?host_id=h+1", nil)
	req.Header.Set("Authorization", "Bearer device-token")
	if _, _, err := server.authenticate(req); !errors.Is(err, ErrForbidden) {
		t.Fatalf("delimiter ?host_id accepted: %v", err)
	}
	// Control: the valid bound Host still authenticates and authorizes.
	req = httptest.NewRequest(http.MethodGet, "/v1/ws?host_id=h", nil)
	req.Header.Set("Authorization", "Bearer device-token")
	principal, _, err := server.authenticate(req)
	if err != nil || principal.HostID != "h" || principal.DeviceID != "d" {
		t.Fatalf("valid bound Device handshake = %+v, %v", principal, err)
	}
}
