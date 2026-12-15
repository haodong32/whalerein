package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// reauthBlockingAuth blocks the second device authentication (the in-band
// REAUTH) so the test can drive the expiry ticker while a refresh is in flight.
type reauthBlockingAuth struct {
	fixture *authFixture
	calls   atomic.Int64
	started chan struct{}
	release chan struct{}
}

func (b *reauthBlockingAuth) AuthenticateDeviceToken(ctx context.Context, token string) (DeviceIdentity, error) {
	if b.calls.Add(1) == 2 {
		close(b.started)
		<-b.release
	}
	return b.fixture.AuthenticateDeviceToken(ctx, token)
}

func (b *reauthBlockingAuth) AuthorizeHost(ctx context.Context, identity DeviceIdentity, hostID string) error {
	return b.fixture.AuthorizeHost(ctx, identity, hostID)
}

func (b *reauthBlockingAuth) AuthenticateHost(ctx context.Context, hostID, credential string) (HostIdentity, error) {
	return b.fixture.AuthenticateHost(ctx, hostID, credential)
}

// A refresh that is still verifying when the expiry ticker fires must not be
// clobbered: the connection survives and the refreshed permit is in force.
func TestReauthInFlightDefersTheExpiryClose(t *testing.T) {
	previous := permitReauthGrace
	permitReauthGrace = 0
	defer func() { permitReauthGrace = previous }()

	fixture := newAuthFixture()
	blocking := &reauthBlockingAuth{
		fixture: fixture,
		started: make(chan struct{}),
		release: make(chan struct{}),
	}
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		blocking, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	conn := onlyDeviceConn(t, server)
	// Force the permit past its deadline so the one-second ticker would close
	// the connection unless the in-flight refresh defers it.
	conn.permitExpiry.Store(time.Now().Add(-time.Minute).UnixMilli())

	writeFrame(t, socket, Frame{Type: TypeReauth, Body: []byte("device-token")})
	select {
	case <-blocking.started:
	case <-time.After(3 * time.Second):
		t.Fatal("REAUTH did not reach the authenticator")
	}
	// Cross at least one expiry tick while the refresh is verifying.
	time.Sleep(1200 * time.Millisecond)
	close(blocking.release)

	writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	if ack := readFrame(t, socket, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("connection was closed during REAUTH; ack = %+v", ack)
	}
}

func onlyDeviceConn(t *testing.T, server *Server) *Conn {
	t.Helper()
	server.registry.mu.RLock()
	defer server.registry.mu.RUnlock()
	for conn := range server.registry.conns {
		if conn.principal.Kind == KindDevice {
			return conn
		}
	}
	t.Fatal("no device connection")
	return nil
}
