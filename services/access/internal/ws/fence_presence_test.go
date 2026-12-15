package ws

import (
	"context"
	"net/http"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// A stale cached allow must not install a subscription after a durable fence
// moved. The retry then re-runs the durable check.
func TestSubscribeFenceRejectsAStaleCachedAllow(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	conn := onlyDeviceConn(t, server)
	const channel = "host/h/device/d/event"

	if err := conn.authorized(channel, DirectionSubscribe); err != nil {
		t.Fatalf("initial authorization: %v", err)
	}
	delete(fixture.grants, "s/h")
	server.Registry().DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h")
	// Simulate a cached allow that raced the fence: it must still be refused.
	conn.authMu.Lock()
	conn.authCache[string(DirectionSubscribe)+"|"+channel] = time.Now().Add(time.Minute)
	conn.authMu.Unlock()
	if ok, fenced := server.registry.subscribe(conn, channel); ok || !fenced {
		t.Fatalf("stale cached allow subscribed: ok=%v fenced=%v", ok, fenced)
	}
	if err := conn.authorized(channel, DirectionSubscribe); err == nil {
		t.Fatal("a revoked grant was authorized again")
	}

	// A fresh allow after the fence advances is accepted.
	fixture.grants["s/h"] = true
	if err := conn.authorized(channel, DirectionSubscribe); err != nil {
		t.Fatalf("fresh authorization: %v", err)
	}
	if ok, fenced := server.registry.subscribe(conn, channel); !ok || fenced {
		t.Fatalf("fresh allow was fenced: ok=%v fenced=%v", ok, fenced)
	}
	_ = socket.CloseNow()
}

// A revoked Device grant drops both the Host-scoped device channels and the
// Host's subscription to that Device's presence lane.
func TestDropHostScopeDropsRevokedDevicePresence(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 1, Channel: DevicePresenceChannel("d")})
	if ack := readFrame(t, host, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("device presence subscribe = %+v", ack)
	}

	if dropped := server.DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h"); dropped != 1 {
		t.Fatalf("dropped subscriptions = %d, want the presence lane", dropped)
	}
	server.registry.publish(DevicePresenceChannel("d"), []byte{1}, "", true, time.Now().Add(time.Minute))
	assertNoChannel(t, host, DevicePresenceChannel("d"))
}

// A bound Host only receives a Device's direct presence push while an active
// grant exists; a revoked grant fails closed.
func TestBoundHostPresenceRequiresAnActiveGrant(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{}})
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	_ = dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 2)

	// No grant: the direct offline push is suppressed.
	server.registry.publishPresence(Principal{Kind: KindDevice, HostID: "h", DeviceID: "d"}, false)
	assertNoChannel(t, host, DevicePresenceChannel("d"))
}

func assertNoChannel(t *testing.T, socket *websocket.Conn, forbidden string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			return
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr == nil && frame.Type == TypeDeliver && frame.Channel == forbidden {
			t.Fatalf("unexpected delivery: %+v", frame)
		}
	}
}

// A workspace-wide permit can bind many Hosts. The connection cap must follow
// the authenticated Device session, not the Host chosen by ?host_id=.
func TestPrincipalCapDoesNotResetPerBoundHost(t *testing.T) {
	fixture := newAuthFixture()
	server, err := New(Config{
		MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
		MaxConnectionsPerPrincipal: 2, MaxConnectionsPerIP: 100,
	}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	first := dial(t, url+"?host_id=h", "device-token")
	second := dial(t, url+"?host_id=h2", "device-token")
	waitConnections(t, server, 2)
	_, response, err := websocket.Dial(context.Background(), url+"?host_id=h", &websocket.DialOptions{
		Subprotocols: []string{Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer device-token"}},
	})
	if err == nil || response == nil || response.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("third bound connection = %v, status %v", err, response)
	}
	_ = first.CloseNow()
	_ = second.CloseNow()
}

// Revoking one Device grant must also drop the Host's cached publish allow for
// that Device's data lane; otherwise the five-second cache would outlive the
// durable fence.
func TestDropHostScopeInvalidatesTheHostPublishCache(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	url := newTestURL(t, server)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	event := eventBody(t, "h", "d", RelayEpoch)
	writeFrame(t, host, Frame{Type: TypePublish, MessageID: 1, Channel: "host/h/device/d/event", Body: event})
	if status := readAck(t, host, 1); status != statusOK {
		t.Fatalf("initial host publish = %d", status)
	}

	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{}})
	server.DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h")

	// The cached allow must be gone immediately, not after authCacheTTL.
	writeFrame(t, host, Frame{Type: TypePublish, MessageID: 2, Channel: "host/h/device/d/event", Body: event})
	if status := readAck(t, host, 2); status != statusForbidden {
		t.Fatalf("host publish after grant revocation = %d, want forbidden", status)
	}
}

// A Device grant revocation must fence the Host's own in-flight durable
// checks, not only clear its cache. Otherwise a check that started before the
// revocation can commit an allow after the grant is gone.
func TestDropHostScopeFencesAnInFlightHostAuthorization(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	grants := &blockingHostGrants{
		entered: make(chan struct{}, 1),
		release: make(chan struct{}),
	}
	server.SetHostDeviceGrants(grants)
	url := newTestURL(t, server)
	_ = dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	conn := onlyHostConn(t, server)

	result := make(chan error, 1)
	go func() {
		result <- conn.authorized("host/h/device/d/event", DirectionPublish)
	}()
	select {
	case <-grants.entered:
	case <-time.After(3 * time.Second):
		t.Fatal("host authorization did not reach the durable grant check")
	}
	server.Registry().DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h")
	close(grants.release)

	if err := <-result; err == nil {
		t.Fatal("a Host authorization that raced a Device revocation committed")
	}
}

type blockingHostGrants struct {
	entered chan struct{}
	release chan struct{}
}

func (g *blockingHostGrants) HostHasDeviceGrant(ctx context.Context, _, _ string) error {
	select {
	case g.entered <- struct{}{}:
	default:
	}
	select {
	case <-g.release:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func onlyHostConn(t *testing.T, server *Server) *Conn {
	t.Helper()
	server.registry.mu.RLock()
	defer server.registry.mu.RUnlock()
	for conn := range server.registry.conns {
		if conn.principal.Kind == KindHost {
			return conn
		}
	}
	t.Fatal("no host connection")
	return nil
}
