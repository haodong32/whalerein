package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func publishAckServer(t *testing.T) (*Server, string) {
	t.Helper()
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	return server, "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
}

// A reliable publish is only "published" once the peer acknowledged the
// delivery; a dropped ACK must surface as a failed publish, not as success.
func TestPublishAcknowledgedWaitsForThePeerAck(t *testing.T) {
	server, url := publishAckServer(t)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	subscribe := Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/request"}
	writeFrame(t, host, subscribe)
	if ack := readFrame(t, host, TypeAck); ack.MessageID != 1 {
		t.Fatalf("subscribe ack id = %d", ack.MessageID)
	}

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		done <- server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
	}()

	deliver := readFrame(t, host, TypeDeliver)
	if deliver.MessageID == 0 {
		t.Fatal("reliable delivery carried no message id")
	}
	writeFrame(t, host, Frame{Type: TypeAck, MessageID: deliver.MessageID})
	if ok := <-done; !ok {
		t.Fatal("an acknowledged publish reported failure")
	}
}

func TestPublishAcknowledgedFailsWithoutAClientAck(t *testing.T) {
	server, url := publishAckServer(t)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/request"})
	_ = readFrame(t, host, TypeAck)

	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("an unacknowledged publish reported success")
	}
}

func TestPublishAcknowledgedFailsWithoutSubscribers(t *testing.T) {
	server, _ := publishAckServer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish with no subscriber reported success")
	}
}

// Two Host connections for one Host (a reconnect overlap) both auto-subscribe
// to host/<id>/request. The reliable publish must target the newest generation
// and succeed on its first ACK instead of timing out on the duplicate.
func TestPublishAcknowledgedTargetsTheNewestHostConnection(t *testing.T) {
	server, url := publishAckServer(t)
	first := dial(t, url, "host:h:host-credential")
	second := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 2)
	for index, socket := range []*websocket.Conn{first, second} {
		writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: uint64(index + 1), Channel: "host/h/request"})
		_ = readFrame(t, socket, TypeAck)
	}

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		done <- server.PublishAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
	}()

	delivery := readFrame(t, second, TypeDeliver)
	writeFrame(t, second, Frame{Type: TypeAck, MessageID: delivery.MessageID})
	if ok := <-done; !ok {
		t.Fatal("the newest Host connection ACK did not complete the publish")
	}

	// The superseded connection must not receive a duplicate copy.
	readCtx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if _, _, err := first.Read(readCtx); err == nil {
		t.Fatal("the superseded Host connection received a duplicate delivery")
	}
}

// HostConnection feeds readiness and budget advertisements. With duplicates it
// must name the deterministic highest generation, not an arbitrary map entry.
func TestHostConnectionSelectsTheHighestGeneration(t *testing.T) {
	server, url := publishAckServer(t)
	_ = dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	var firstID uint64
	for conn := range server.registry.conns {
		if conn.principal.Kind == KindHost && conn.principal.HostID == "h" {
			firstID = conn.id
		}
	}
	if firstID == 0 {
		t.Fatal("no Host connection was registered")
	}

	_ = dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 2)
	var secondID uint64
	for conn := range server.registry.conns {
		if conn.principal.Kind == KindHost && conn.principal.HostID == "h" && conn.id != firstID {
			secondID = conn.id
		}
	}
	if secondID == 0 {
		t.Fatal("the second Host connection was not registered")
	}
	ref, ok := server.Registry().HostConnection("h")
	if !ok || ref.ID != secondID {
		t.Fatalf("HostConnection = %+v, want the second connection %d", ref, secondID)
	}
}

func TestNewestHostSubsetFallsBackFromAClosedNewestConnection(t *testing.T) {
	live := &Conn{
		id:        1,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	selected := newestHostSubset([]*Conn{live, dead})
	if len(selected) != 1 || selected[0] != live {
		t.Fatalf("newestHostSubset selected %+v, want the live older connection", selected)
	}
}

func TestHostConnectionFallsBackFromAClosedNewestConnection(t *testing.T) {
	live := &Conn{
		id:        1,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	registry := &Registry{
		conns: map[*Conn]struct{}{live: {}, dead: {}},
	}
	ref, ok := registry.HostConnection("h")
	if !ok || ref.ID != live.id {
		t.Fatalf("HostConnection selected %+v, want the live older connection", ref)
	}
}

func TestDeviceConnectionsExcludeClosedConnections(t *testing.T) {
	live := &Conn{
		id:        1,
		principal: Principal{Kind: KindDevice, DeviceID: "d"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		principal: Principal{Kind: KindDevice, DeviceID: "d"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	registry := &Registry{
		conns: map[*Conn]struct{}{live: {}, dead: {}},
	}
	connections := registry.DeviceConnections("d")
	if len(connections) != 1 || connections[0].Ref.ID != live.id {
		t.Fatalf("DeviceConnections returned %+v, want only the live connection", connections)
	}
}

func TestDeviceConnectionSessionRejectsClosedConnection(t *testing.T) {
	live := &Conn{
		id:        1,
		epoch:     "e",
		principal: Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s1"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		epoch:     "e",
		principal: Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s2"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	registry := &Registry{
		conns: map[*Conn]struct{}{live: {}, dead: {}},
	}
	if session, ok := registry.DeviceConnectionSession("d", store.ConnectionRef{Epoch: "e", ID: dead.id}); ok || session != "" {
		t.Fatalf("DeviceConnectionSession returned %q for the closed connection", session)
	}
	if session, ok := registry.DeviceConnectionSession("d", store.ConnectionRef{Epoch: "e", ID: live.id}); !ok || session != "s1" {
		t.Fatalf("DeviceConnectionSession returned %q, %v for the live connection", session, ok)
	}
}

func TestHostOnlineIgnoresClosedConnections(t *testing.T) {
	live := &Conn{
		id:        1,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		principal: Principal{Kind: KindHost, HostID: "h"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	registry := &Registry{
		conns: map[*Conn]struct{}{live: {}, dead: {}},
		hosts: map[string]int{"h": 2},
	}
	if !registry.HostOnline("h") {
		t.Fatal("HostOnline reported a Host with a live connection offline")
	}
	registry.conns = map[*Conn]struct{}{dead: {}}
	registry.hosts["h"] = 1
	if registry.HostOnline("h") {
		t.Fatal("HostOnline reported a Host with only a closed connection online")
	}
}

func TestConnectedDeviceIDsIgnoreClosedConnections(t *testing.T) {
	live := &Conn{
		id:        1,
		principal: Principal{Kind: KindDevice, DeviceID: "d1"},
		closed:    make(chan struct{}),
	}
	dead := &Conn{
		id:        2,
		principal: Principal{Kind: KindDevice, DeviceID: "d2"},
		closed:    make(chan struct{}),
	}
	close(dead.closed)

	registry := &Registry{
		conns:   map[*Conn]struct{}{live: {}, dead: {}},
		devices: map[string]int{"d1": 1, "d2": 1},
	}
	ids := registry.ConnectedDeviceIDs()
	if !ids["d1"] || ids["d2"] {
		t.Fatalf("ConnectedDeviceIDs returned %+v, want only the live device", ids)
	}
}

// One authenticated Device session owns one concurrency bucket regardless of
// how many Hosts it binds to. The bound Host is not part of the principal id.
func TestPrincipalCapIsKeyedByTheAuthenticatedIdentity(t *testing.T) {
	device := Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s", HostID: "h1"}
	if principalKey(device) != principalKey(Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s", HostID: "h2"}) {
		t.Fatal("the bound Host changed the Device principal key")
	}
	host := Principal{Kind: KindHost, HostID: "h1"}
	if principalKey(host) == principalKey(Principal{Kind: KindHost, HostID: "h2"}) {
		t.Fatal("distinct Hosts shared one principal key")
	}
	if principalKey(host) == principalKey(device) {
		t.Fatal("a Host and a Device shared one principal key")
	}
}
