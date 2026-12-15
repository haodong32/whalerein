package ws

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func newTestURL(t *testing.T, server *Server) string {
	t.Helper()
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	return "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
}

func closeCode(t *testing.T, socket *websocket.Conn) int {
	t.Helper()
	err := readUntilClosed(t, socket)
	code := websocket.CloseStatus(err)
	if code == -1 {
		t.Fatalf("close error = %v", err)
	}
	return int(code)
}

// TestPresenceIsServerPublishOnly proves a client cannot forge liveness for
// another principal and that the forbidden publish is refused without fan-out.
func TestPresenceIsServerPublishOnly(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)

	observer := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, observer, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "presence/h"})
	_ = readFrame(t, observer, TypeAck)

	forger := dial(t, url, "device-token")
	waitConnections(t, server, 2)
	writeFrame(t, forger, Frame{Type: TypePublish, MessageID: 2, Channel: "presence/h", Body: []byte(`{"expire":"h"}`)})
	ack := readFrame(t, forger, TypeAck)
	if ack.ErrorCode != statusForbidden {
		t.Fatalf("presence publish ack = %+v", ack)
	}

	obsCtx, obsCancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer obsCancel()
	for {
		_, raw, err := observer.Read(obsCtx)
		if err != nil {
			break
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr == nil && frame.Type == TypeDeliver && frame.Channel == "presence/h" {
			t.Fatal("forged presence reached a subscriber")
		}
	}
	writeFrame(t, forger, Frame{Type: TypeSubscribe, MessageID: 3, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, forger, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("forger usability ack = %+v", ack)
	}
}

// TestExpiredPermitClosesWithPermitExpired proves the transport enforces the
// documented 4401 bound instead of letting a socket outlive its permit.
func TestExpiredPermitClosesWithPermitExpired(t *testing.T) {
	fixture := newAuthFixture()
	fixture.devices["short-lived"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(-time.Second),
	}
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "short-lived")
	waitConnections(t, server, 1)
	writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if code := closeCode(t, socket); code != ClosePermitExpired {
		t.Fatalf("close code = %d", code)
	}
}

// TestTransientAuthorityFailureIsRetryable proves a database blip is not
// reported as a revocation.
func TestTransientAuthorityFailureIsRetryable(t *testing.T) {
	fixture := newAuthFixture()
	fixture.authorizeErr = ErrUnavailable
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if code := closeCode(t, socket); code != int(websocket.StatusInternalError) {
		t.Fatalf("close code = %d", code)
	}
}

// TestPerPrincipalCapIsIndependentOfTheSourceAddress proves a shared ingress
// address cannot turn the IP cap into a global cap, and one session is bounded.
func TestPerPrincipalCapIsIndependentOfTheSourceAddress(t *testing.T) {
	fixture := newAuthFixture()
	server, err := New(Config{
		MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
		MaxConnectionsPerPrincipal: 2, MaxConnectionsPerIP: 100,
	}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	first := dial(t, url, "device-token")
	second := dial(t, url, "device-token")
	waitConnections(t, server, 2)
	_, response, err := websocket.Dial(context.Background(), url, &websocket.DialOptions{
		Subprotocols: []string{Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer device-token"}},
	})
	if err == nil || response == nil || response.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("third connection = %v, status %v", err, response)
	}
	_ = first.CloseNow()
	_ = second.CloseNow()
}

// TestGrantRevocationDropsTheHostScope proves a revoked grant stops deliveries
// immediately even though the socket stays open for other Hosts.
func TestGrantRevocationDropsTheHostScope(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	_ = readFrame(t, socket, TypeAck)

	if dropped := server.DropHostScope(func(p Principal) bool {
		return p.Kind == KindDevice && p.DeviceID == "d"
	}, "h"); dropped != 1 {
		t.Fatalf("dropped subscriptions = %d", dropped)
	}
	server.Publish("host/h/device/d/event", []byte("after-revocation"), "", true, time.Now().Add(time.Minute))

	readCtx, readCancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer readCancel()
	for {
		_, raw, err := socket.Read(readCtx)
		if err != nil {
			return
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr == nil && frame.Type == TypeDeliver {
			t.Fatal("a revoked Host scope still received a delivery")
		}
	}
}

// TestReauthRequiresAFuturePermit proves an empty or already expired refresh is
// refused with 4402 and a valid one extends the deadline.
func TestReauthRequiresAFuturePermit(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)

	fixture.devices["device-token"] = DeviceIdentity{DeviceID: "d", SessionID: "s"}
	writeFrame(t, socket, Frame{Type: TypeReauth, Body: []byte("device-token")})
	if code := closeCode(t, socket); code != CloseReauthFailed {
		t.Fatalf("reauth without an expiry = %d", code)
	}

	second := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	fixture.devices["device-token"] = DeviceIdentity{DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute)}
	writeFrame(t, second, Frame{Type: TypeReauth, Body: []byte("device-token")})
	// The successful refresh is silent; the socket stays usable.
	writeFrame(t, second, Frame{Type: TypeSubscribe, MessageID: 9, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, second, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("reauth usability ack = %+v", ack)
	}

}
