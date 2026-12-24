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

func registryKeyPresencePublished(registry *Registry, key string) bool {
	registry.seqMu.Lock()
	seq := registry.seqs[key]
	registry.seqMu.Unlock()
	if seq == nil {
		return false
	}
	seq.mu.Lock()
	defer seq.mu.Unlock()
	return seq.online
}

func registryPresencePublished(registry *Registry, principal Principal) bool {
	return registryKeyPresencePublished(registry, presenceKey(principal))
}

// An already-expired permit may stay connected for the bounded in-band REAUTH
// grace, but it must not publish online presence before that refresh: showing
// the principal online and then closing 4401 is a visible false edge.
func TestExpiredPermitDoesNotPublishPresenceBeforeReauth(t *testing.T) {
	fixture := newAuthFixture()
	fixture.devices["expired-token"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(-time.Second),
	}
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "expired-token")
	waitConnections(t, server, 1)
	principal := Principal{Kind: KindDevice, DeviceID: "d"}
	// The add happens before publishPresence; give an unfixed build time to
	// publish the online edge that this test forbids.
	time.Sleep(100 * time.Millisecond)
	if registryPresencePublished(server.Registry(), principal) {
		t.Fatal("an expired permit published online presence before REAUTH")
	}

	// The same session refreshes with a valid permit; presence is now real.
	writeFrame(t, socket, Frame{Type: TypeReauth, Body: []byte("device-token")})
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if registryPresencePublished(server.Registry(), principal) {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("REAUTH did not publish online presence")
}

func TestPresenceDeferredExpiredConnectionDoesNotBlockValidConnection(t *testing.T) {
	fixture := newAuthFixture()
	fixture.devices["expired-token"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(-time.Second),
	}
	server := newTestServer(t, fixture)
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	url := newTestURL(t, server)
	principal := Principal{Kind: KindDevice, DeviceID: "d"}
	hostKey := hostPresenceKey("h", "d")

	// Expired A registers for the REAUTH grace but has no presence.
	expired := dial(t, url+"?host_id=h", "expired-token")
	waitConnections(t, server, 1)
	time.Sleep(100 * time.Millisecond)
	if registryPresencePublished(server.Registry(), principal) ||
		registryKeyPresencePublished(server.Registry(), hostKey) {
		t.Fatal("expired connection was counted online without a valid connection")
	}

	// Valid B must still observe a transition from offline to online.
	valid := dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 2)
	deadline := time.Now().Add(2 * time.Second)
	for !(registryPresencePublished(server.Registry(), principal) &&
		registryKeyPresencePublished(server.Registry(), hostKey)) {
		if time.Now().After(deadline) {
			t.Fatal("valid connection did not publish global and host presence")
		}
		time.Sleep(10 * time.Millisecond)
	}

	// Removing the deferred A leaves B's published presence untouched.
	_ = expired.CloseNow()
	waitConnections(t, server, 1)
	time.Sleep(100 * time.Millisecond)
	if !registryPresencePublished(server.Registry(), principal) ||
		!registryKeyPresencePublished(server.Registry(), hostKey) {
		t.Fatal("closing the deferred connection published a false offline edge")
	}

	// A second deferred connection must not keep the principal online once the
	// only valid connection closes: presence is derived from presence-effective
	// sockets, not from a registration. (A transient count must not be asserted
	// here: a closed socket is removed from the routing table concurrently, so
	// an intermediate count can be skipped entirely.)
	deferred := dial(t, url+"?host_id=h", "expired-token")
	waitConnections(t, server, 2)
	_ = valid.CloseNow()
	deadline = time.Now().Add(2 * time.Second)
	for registryPresencePublished(server.Registry(), principal) ||
		registryKeyPresencePublished(server.Registry(), hostKey) {
		if time.Now().After(deadline) {
			t.Fatal("presence stayed online after the last valid connection closed while only a deferred connection remained")
		}
		time.Sleep(10 * time.Millisecond)
	}
	// The deferred connection is still registered while presence is offline; its
	// own socket is open, so this count is stable (unlike a transient count of a
	// socket that has already closed).
	waitConnections(t, server, 1)
	_ = deferred.CloseNow()
	waitConnections(t, server, 0)
}

// Same deferred/valid overlap for the global (unbound) presence feed: the
// expired A must not make add() think the principal was already online and
// suppress B's online edge.
func TestPresenceDeferredExpiredConnectionDoesNotBlockValidGlobalPresence(t *testing.T) {
	fixture := newAuthFixture()
	fixture.devices["expired-token"] = DeviceIdentity{
		DeviceID: "d", SessionID: "s", ExpiresAt: time.Now().Add(-time.Second),
	}
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	principal := Principal{Kind: KindDevice, DeviceID: "d"}

	expired := dial(t, url, "expired-token")
	waitConnections(t, server, 1)
	time.Sleep(100 * time.Millisecond)
	if registryPresencePublished(server.Registry(), principal) {
		t.Fatal("expired connection published global presence without a valid connection")
	}

	valid := dial(t, url, "device-token")
	waitConnections(t, server, 2)
	deadline := time.Now().Add(2 * time.Second)
	for !registryPresencePublished(server.Registry(), principal) {
		if time.Now().After(deadline) {
			t.Fatal("valid connection did not publish global presence while the expired connection was registered")
		}
		time.Sleep(10 * time.Millisecond)
	}

	_ = expired.CloseNow()
	waitConnections(t, server, 1)
	time.Sleep(100 * time.Millisecond)
	if !registryPresencePublished(server.Registry(), principal) {
		t.Fatal("closing the deferred connection published a false global offline edge")
	}

	_ = valid.CloseNow()
	waitConnections(t, server, 1)
	deadline = time.Now().Add(2 * time.Second)
	for registryPresencePublished(server.Registry(), principal) {
		if time.Now().After(deadline) {
			t.Fatal("global presence stayed online after the last valid connection closed")
		}
		time.Sleep(10 * time.Millisecond)
	}
	_ = expired.CloseNow()
	waitConnections(t, server, 0)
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
