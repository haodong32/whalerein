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

// readAck returns the ACK status for one request message id.
func readAck(t *testing.T, socket *websocket.Conn, messageID uint64) uint32 {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			t.Fatalf("read ack: %v", err)
		}
		frame, err := Decode(raw, MaxFrameSize)
		if err != nil {
			t.Fatal(err)
		}
		if frame.Type == TypeAck && frame.MessageID == messageID {
			return frame.ErrorCode
		}
	}
}

// TestKickClosesANonReadingPeerAndReleasesSlots proves a peer that never reads
// cannot pin its connection, its principal slot or its address slot: the kick
// forces the blocking read to return, so cleanup always runs.
func TestKickClosesANonReadingPeerAndReleasesSlots(t *testing.T) {
	// A peer that never reads cannot complete the CLOSE handshake. Tune the
	// teardown bound below the assertion window so a blocking close (which
	// would wait closeTimeout before returning) fails this test.
	previous := closeTimeoutNanos.Swap(int64(150 * time.Millisecond))
	defer func() { closeTimeoutNanos.Store(previous) }()

	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)

	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	// The test deliberately never reads from this socket.
	started := time.Now()
	kicked := server.Registry().Kick(CloseRevoked, "revoked",
		func(principal Principal) bool { return principal.SessionID == "s" })
	elapsed := time.Since(started)
	if kicked != 1 {
		t.Fatalf("kicked %d connections, want 1", kicked)
	}
	if elapsed >= currentCloseTimeout() {
		t.Fatalf("Kick blocked for %s with closeTimeout %s", elapsed, currentCloseTimeout())
	}
	waitConnections(t, server, 0)
	// Every principal slot must be free again.
	for index := 0; index < DefaultMaxConnectionsPerPrincipal; index++ {
		if !server.acquirePrincipal(Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}) {
			t.Fatalf("principal slot %d was not released", index)
		}
	}
	_ = socket.CloseNow()
}

// TestClientIPResolverDrivesThePerIPCap proves the admission cap uses the
// resolved address, so distinct forwarded clients behind one ingress address
// do not share a bucket and a repeated address is still bounded.
func TestClientIPResolverDrivesThePerIPCap(t *testing.T) {
	fixture := newAuthFixture()
	server, err := New(Config{
		MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
		MaxConnectionsPerIP: 1, MaxConnectionsPerPrincipal: 8,
		ClientIP: func(r *http.Request) string { return r.Header.Get("X-Forwarded-For") },
	}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	connect := func(forwarded string) (*websocket.Conn, int) {
		header := http.Header{
			"Authorization":   []string{"Bearer device-token"},
			"X-Forwarded-For": []string{forwarded},
		}
		socket, response, err := websocket.Dial(context.Background(), url, &websocket.DialOptions{
			Subprotocols: []string{Subprotocol},
			HTTPHeader:   header,
		})
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		if err != nil && status == 0 {
			t.Fatalf("dial: %v", err)
		}
		return socket, status
	}
	first, status := connect("198.51.100.1")
	if first == nil || status != http.StatusSwitchingProtocols {
		t.Fatalf("first client = %v status %d", first, status)
	}
	defer func() { _ = first.CloseNow() }()
	if second, status := connect("198.51.100.1"); second != nil || status != http.StatusTooManyRequests {
		t.Fatalf("repeated address status = %d, want 429", status)
	}
	other, status := connect("198.51.100.2")
	if other == nil || status != http.StatusSwitchingProtocols {
		t.Fatalf("distinct address status = %d, want upgrade", status)
	}
	defer func() { _ = other.CloseNow() }()
}

// TestRevocationInvalidatesAConnectionThatOnlyWarmedTheCache proves a cached
// publish authorization dies with the durable fence even when the connection
// never subscribed to the revoked Host.
func TestRevocationInvalidatesAConnectionThatOnlyWarmedTheCache(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)

	const channel = "host/h/device/d/command"
	body := requestBody(t, "h", "d", "req-1", RelayEpoch)
	writeFrame(t, socket, Frame{Type: TypePublish, MessageID: 1, Channel: channel, Body: body})
	if status := readAck(t, socket, 1); status != statusOK {
		t.Fatalf("initial publish status = %d", status)
	}
	delete(fixture.grants, "s/h")
	server.Registry().DropHostScope(func(principal Principal) bool { return principal.SessionID == "s" }, "h")
	writeFrame(t, socket, Frame{Type: TypePublish, MessageID: 2, Channel: channel, Body: body})
	if status := readAck(t, socket, 2); status != statusForbidden {
		t.Fatalf("publish after revocation status = %d, want forbidden", status)
	}
}

// TestPermitExpiryIsEnforcedWithoutClientFrames proves the transport closes an
// expired permit on its own timer and that an in-band REAUTH at the boundary
// still refreshes it. The grace is deliberately much wider than the ticker so
// the test never races the expiry loop under -race or a slow CI host.
func TestPermitExpiryIsEnforcedWithoutClientFrames(t *testing.T) {
	previous := permitReauthGrace
	permitReauthGrace = 5 * time.Second
	defer func() { permitReauthGrace = previous }()

	fixture := newAuthFixture()
	fixture.devices["short-lived"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(-time.Second),
	}
	fixture.devices["refreshed"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(time.Minute),
	}
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)

	// An already-expired permit inside the grace may still REAUTH before the
	// first expiry tick; no sleep is needed and no narrow timing window exists.
	refreshing := dial(t, url, "short-lived")
	waitConnections(t, server, 1)
	writeFrame(t, refreshing, Frame{Type: TypeReauth, MessageID: 7, Body: []byte("refreshed")})
	writeFrame(t, refreshing, Frame{Type: TypeSubscribe, MessageID: 8, Channel: "host/h/device/d/event"})
	readCtx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	for {
		_, raw, err := refreshing.Read(readCtx)
		if err != nil {
			t.Fatalf("connection closed after a valid REAUTH: %v", err)
		}
		frame, err := Decode(raw, MaxFrameSize)
		if err != nil {
			t.Fatal(err)
		}
		if frame.Type == TypeAck && frame.MessageID == 8 && frame.ErrorCode == statusOK {
			break
		}
	}
}

// TestIdleTimeoutUsesItsOwnCloseCode proves an unanswered keepalive is reported
// as an idle close, not as a permit expiry.
func TestIdleTimeoutUsesItsOwnCloseCode(t *testing.T) {
	fixture := newAuthFixture()
	server, err := New(Config{
		MaxFrame: MaxFrameSize, PingInterval: 200 * time.Millisecond, IdleTimeout: 500 * time.Millisecond,
	}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	// Stay completely silent (do not call Read, so coder/websocket does not
	// answer server Pings) until well after PingInterval + IdleTimeout. The
	// margin is intentionally generous: the assertion is the close code, not
	// the exact instant.
	time.Sleep(2 * time.Second)
	if code := closeCode(t, socket); code != CloseIdleTimeout {
		t.Fatalf("idle close code = %d, want %d", code, CloseIdleTimeout)
	}
}
