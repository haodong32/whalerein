package ws

import (
	"context"
	"net/http/httptest"
	"runtime"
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
func TestPublishHostRequestAcknowledgedWaitsForThePeerAck(t *testing.T) {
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
		done <- server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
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

// A Host may write ACK and close immediately. The ACK is buffered before the
// connection's closed channel fires, so once both are ready the publisher must
// prefer the observed ACK instead of selecting the close at random.
func TestPublishHostRequestAcknowledgedPrefersObservedAckBeforeImmediateClose(t *testing.T) {
	// Pin one scheduler so the ACK send and close both complete before the
	// publisher's select runs, making the old either-ready race reproducible.
	previous := runtime.GOMAXPROCS(1)
	defer runtime.GOMAXPROCS(previous)
	for iteration := 0; iteration < 50; iteration++ {
		server := newTestServer(t, newAuthFixture())
		conn := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 1, server.Epoch())
		conn.server = server
		conn.pending = map[uint64]*pendingMessage{}
		conn.ackWaiters = map[uint64]chan bool{}
		server.registry.add(conn)

		done := make(chan bool, 1)
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			defer cancel()
			done <- server.PublishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "corr", time.Time{}, 0)
		}()
		var delivery Frame
		select {
		case delivery = <-conn.send:
		case <-time.After(3 * time.Second):
			t.Fatalf("iteration %d: no delivery was queued", iteration)
		}
		if delivery.MessageID == 0 {
			t.Fatalf("iteration %d: reliable delivery carried no message id", iteration)
		}
		// Both outcomes are now ready: the buffered ACK and the closed socket.
		conn.acknowledge(delivery.MessageID)
		close(conn.closed)
		select {
		case ok := <-done:
			if !ok {
				t.Fatalf("iteration %d: an observed ACK before close reported failure", iteration)
			}
		case <-time.After(3 * time.Second):
			t.Fatalf("iteration %d: publish did not complete after ACK", iteration)
		}
	}
}

// Deterministic form of the ACK-before-close race: both channels are already
// ready, and the ACK must win regardless of select order.
func TestWaitPublishAckPrefersBufferedAckOverClosedSocket(t *testing.T) {
	for iteration := 0; iteration < 100; iteration++ {
		ack := make(chan bool, 1)
		ack <- true
		closed := make(chan struct{})
		close(closed)
		acknowledged, retry := waitPublishAck(context.Background(), []publishAckWait{{ack: ack, closed: closed}})
		if !acknowledged || retry {
			t.Fatalf("iteration %d: acknowledged=%v retry=%v, want true, false", iteration, acknowledged, retry)
		}
	}
}

// A close with no observed ACK asks the publisher to re-evaluate subscribers;
// a false ACK (expired waiter) or an ended context is final.
func TestWaitPublishAckClassifiesCloseAckAndContext(t *testing.T) {
	closed := make(chan struct{})
	close(closed)
	emptyAck := make(chan bool, 1)
	if acknowledged, retry := waitPublishAck(context.Background(), []publishAckWait{{ack: emptyAck, closed: closed}}); acknowledged || !retry {
		t.Fatalf("close without ACK = %v, %v, want false, true", acknowledged, retry)
	}
	expired := make(chan bool, 1)
	expired <- false
	if acknowledged, retry := waitPublishAck(context.Background(), []publishAckWait{{ack: expired, closed: make(chan struct{})}}); acknowledged || retry {
		t.Fatalf("false ACK = %v, %v, want false, false", acknowledged, retry)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if acknowledged, retry := waitPublishAck(ctx, []publishAckWait{{ack: make(chan bool, 1), closed: make(chan struct{})}}); acknowledged || retry {
		t.Fatalf("ended context = %v, %v, want false, false", acknowledged, retry)
	}
}

func TestPublishHostRequestAcknowledgedFailsWithoutAClientAck(t *testing.T) {
	server, url := publishAckServer(t)
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/request"})
	_ = readFrame(t, host, TypeAck)

	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("an unacknowledged publish reported success")
	}
}

func TestPublishHostRequestAcknowledgedFailsWithoutSubscribers(t *testing.T) {
	server, _ := publishAckServer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish with no subscriber reported success")
	}
}

// Two Host connections for one Host (a reconnect overlap) both auto-subscribe
// to host/<id>/request. The reliable publish must target the newest generation
// and succeed on its first ACK instead of timing out on the duplicate.
func TestPublishHostRequestAcknowledgedTargetsTheNewestHostConnection(t *testing.T) {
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
		done <- server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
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

// waitForHostRequestDeliver reads frames until the server delivers a Host
// request on the shared Host request channel.
func waitForHostRequestDeliver(t *testing.T, socket *websocket.Conn, timeout time.Duration) (Frame, bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			return Frame{}, false
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr != nil {
			continue
		}
		if frame.Type == TypeDeliver && frame.Channel == "host/h/request" {
			return frame, true
		}
	}
}

// A closed socket can linger in the channel map until its read loop finishes
// teardown. It is not a receiver, so a reliable publish must wait for the
// reconnecting Host instead of failing immediately.
func TestPublishHostRequestAcknowledgedWaitsPastAClosedTrackedSubscriber(t *testing.T) {
	server, url := publishAckServer(t)

	dead := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 1, server.Epoch())
	dead.server = server
	close(dead.closed)
	server.registry.mu.Lock()
	server.registry.conns[dead] = struct{}{}
	server.registry.addChannelLocked(dead, "host/h/request")
	server.registry.notifySubscribersLocked()
	server.registry.mu.Unlock()

	published := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		published <- server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
	}()

	// Give a broken implementation time to fail fast on the closed subscriber
	// before the replacement Host connects.
	time.Sleep(150 * time.Millisecond)
	select {
	case ok := <-published:
		t.Fatalf("PublishHostRequestAcknowledged returned %v before a live Host connected", ok)
	default:
	}

	socket := dial(t, url, "host:h:host-credential")
	deliver, ok := waitForHostRequestDeliver(t, socket, 2*time.Second)
	if !ok {
		t.Fatal("the replacement Host did not receive the Host request")
	}
	writeFrame(t, socket, Frame{Type: TypeAck, MessageID: deliver.MessageID})

	select {
	case ok := <-published:
		if !ok {
			t.Fatal("an acknowledged publish to the replacement Host reported failure")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("PublishHostRequestAcknowledged did not complete after the replacement Host acknowledged")
	}
}

// The only live subscriber at delivery time closes before ACKing, and a
// replacement Host connects and ACKs within the publish context. The publisher
// must retry against the replacement instead of failing as soon as the first
// socket closes.
func TestPublishHostRequestAcknowledgedRetriesAgainstReplacementHostAfterClose(t *testing.T) {
	server, url := publishAckServer(t)
	first := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		done <- server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "corr", time.Time{}, 0)
	}()
	if _, ok := waitForHostRequestDeliver(t, first, 2*time.Second); !ok {
		t.Fatal("the first Host did not receive the Host request")
	}
	_ = first.Close(websocket.StatusNormalClosure, "")
	waitConnections(t, server, 0)
	select {
	case ok := <-done:
		t.Fatalf("publish returned %v after the only subscriber closed before a replacement connected", ok)
	case <-time.After(50 * time.Millisecond):
	}

	replacement := dial(t, url, "host:h:host-credential")
	delivery, ok := waitForHostRequestDeliver(t, replacement, 2*time.Second)
	if !ok {
		t.Fatal("the replacement Host did not receive the Host request")
	}
	writeFrame(t, replacement, Frame{Type: TypeAck, MessageID: delivery.MessageID})
	select {
	case ok := <-done:
		if !ok {
			t.Fatal("an acknowledged publish to the replacement Host reported failure")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("publish did not complete after the replacement Host acknowledged")
	}
}

// With only a closed subscriber and no replacement, the publish waits until the
// context deadline instead of treating the closed socket as a receiver.
func TestPublishHostRequestAcknowledgedWaitsOutContextForAClosedSubscriber(t *testing.T) {
	server, _ := publishAckServer(t)

	dead := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 1, server.Epoch())
	dead.server = server
	close(dead.closed)
	server.registry.mu.Lock()
	server.registry.conns[dead] = struct{}{}
	server.registry.addChannelLocked(dead, "host/h/request")
	server.registry.notifySubscribersLocked()
	server.registry.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
	defer cancel()
	start := time.Now()
	if server.PublishHostRequestAcknowledged(ctx, "host/h/request", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish with only a closed subscriber reported success")
	}
	if elapsed := time.Since(start); elapsed < 200*time.Millisecond {
		t.Fatalf("publish returned after %v; a closed subscriber was treated as a receiver", elapsed)
	}
}

// HostConnections reports every live Host connection oldest to newest and
// excludes sockets that are already closed but not yet removed.
func TestHostConnectionsReturnsEveryLiveConnectionOldestFirst(t *testing.T) {
	older := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 1, "e")
	newer := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 2, "e")
	closedNewest := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 3, "e")
	close(closedNewest.closed)
	other := registryTestConn(Principal{Kind: KindHost, HostID: "h-other"}, 4, "e")
	registry := &Registry{conns: map[*Conn]struct{}{
		older: {}, newer: {}, closedNewest: {}, other: {},
	}}

	connections := registry.HostConnections("h")
	if len(connections) != 2 || connections[0].Ref.ID != 1 || connections[1].Ref.ID != 2 {
		t.Fatalf("HostConnections = %+v, want live IDs 1,2 oldest first", connections)
	}
	for _, connection := range connections {
		if connection.ClientID != "host:h" {
			t.Fatalf("HostConnections client id = %q, want host:h", connection.ClientID)
		}
	}
	scope, ok := registry.HostScopeConnection("h")
	if !ok || scope.Ref.ID != newer.id {
		t.Fatalf("HostScopeConnection = %+v, %v; want newest live id %d", scope, ok, newer.id)
	}
}
