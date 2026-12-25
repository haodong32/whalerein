package ws

import (
	"context"
	"net"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// gatedConn blocks every server-to-client write while a gate is armed. Tests
// arm it after the handshake so one delivery can sit in writeFrame while the
// next frame is still only queued in the connection's outbound channel.
type gatedConn struct {
	net.Conn
	gate *writeGate
}

func (c *gatedConn) Write(p []byte) (int, error) {
	release, entered := c.gate.current()
	if release != nil {
		select {
		case entered <- struct{}{}:
		default:
		}
		<-release
	}
	return c.Conn.Write(p)
}

type writeGate struct {
	mu      sync.Mutex
	release chan struct{}
	entered chan struct{}
}

func (g *writeGate) arm() {
	g.mu.Lock()
	g.release = make(chan struct{})
	g.entered = make(chan struct{}, 1)
	g.mu.Unlock()
}

func (g *writeGate) current() (release <-chan struct{}, entered chan<- struct{}) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.release == nil {
		return nil, nil
	}
	return g.release, g.entered
}

func (g *writeGate) waitEntered(t *testing.T) {
	t.Helper()
	g.mu.Lock()
	entered := g.entered
	g.mu.Unlock()
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("server write did not reach the transport gate")
	}
}

func (g *writeGate) open() {
	g.mu.Lock()
	if g.release != nil {
		close(g.release)
		g.release = nil
	}
	g.mu.Unlock()
}

type gateListener struct {
	net.Listener
	gate *writeGate
}

func (l gateListener) Accept() (net.Conn, error) {
	conn, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	return &gatedConn{Conn: conn, gate: l.gate}, nil
}

// A grant revocation drops the subscription immediately, but a frame that was
// already queued for that revoked scope must not be written to the socket
// afterward either. docs/architecture/access.md ("Revocation") says the
// registry re-checks the receiving connection, target and current policy at
// final delivery, including queued bytes; only bytes already handed to the
// transport may still arrive.
func TestRevocationDoesNotDeliverAlreadyQueuedFrame(t *testing.T) {
	const channel = "host/h/device/d/event"
	fixture := newAuthFixture()
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Hour, IdleTimeout: 2 * time.Hour}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	gate := &writeGate{}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	httpServer := &http.Server{Handler: server.Handler()}
	go func() { _ = httpServer.Serve(gateListener{Listener: listener, gate: gate}) }()
	t.Cleanup(func() { _ = httpServer.Close() })
	url := "ws://" + listener.Addr().String() + "/v1/ws"

	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: channel})
	if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("subscribe ack = %+v", ack)
	}

	// The first delivery is handed to the transport and blocks inside Write;
	// the second one can therefore only be sitting in the outbound queue.
	gate.arm()
	server.Registry().publish(channel, []byte("before"), "", true, time.Now().Add(time.Minute))
	gate.waitEntered(t)
	server.Registry().publish(channel, []byte("queued-before-revoke"), "", true, time.Now().Add(time.Minute))
	conn := onlyDeviceConn(t, server)
	deadline := time.Now().Add(2 * time.Second)
	for len(conn.send) == 0 {
		if time.Now().After(deadline) {
			t.Fatal("second delivery was not queued behind the blocked write")
		}
		time.Sleep(5 * time.Millisecond)
	}

	delete(fixture.grants, "s/h")
	server.DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h")
	gate.open()

	// The delivery already handed to the transport may arrive. The frame that
	// was still queued when the revocation landed must not.
	firstCtx, firstCancel := context.WithTimeout(context.Background(), 2*time.Second)
	first, firstErr := readDeliveryBody(t, device, firstCtx)
	firstCancel()
	if firstErr != nil {
		t.Fatalf("the pre-revocation delivery already handed to the transport did not arrive: %v", firstErr)
	}
	if string(first) != "before" {
		t.Fatalf("first delivered body = %q, want %q", first, "before")
	}

	secondCtx, secondCancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
	second, secondErr := readDeliveryBody(t, device, secondCtx)
	secondCancel()
	if secondErr == nil && string(second) == "queued-before-revoke" {
		t.Fatal("a revoked grant received a frame that was only queued when the revocation landed")
	}
}

// A Device can hold grants to several Hosts. Revoking one grant must drop the
// queued frames for that Host scope without discarding a queued frame for an
// unaffected Host on the same connection.
func TestRevocationKeepsQueuedFrameForUnaffectedHost(t *testing.T) {
	const revokedChannel = "host/h/device/d/event"
	const liveChannel = "host/h2/device/d/event"
	fixture := newAuthFixture()
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Hour, IdleTimeout: 2 * time.Hour}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	gate := &writeGate{}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	httpServer := &http.Server{Handler: server.Handler()}
	go func() { _ = httpServer.Serve(gateListener{Listener: listener, gate: gate}) }()
	t.Cleanup(func() { _ = httpServer.Close() })
	url := "ws://" + listener.Addr().String() + "/v1/ws"

	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	for index, channel := range []string{revokedChannel, liveChannel} {
		writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: uint64(index + 1), Channel: channel})
		if ack := readFrame(t, device, TypeAck); ack.ErrorCode != statusOK {
			t.Fatalf("subscribe %s ack = %+v", channel, ack)
		}
	}

	gate.arm()
	server.Registry().publish(revokedChannel, []byte("before"), "", true, time.Now().Add(time.Minute))
	gate.waitEntered(t)
	server.Registry().publish(liveChannel, []byte("live-queued"), "", true, time.Now().Add(time.Minute))
	conn := onlyDeviceConn(t, server)
	deadline := time.Now().Add(2 * time.Second)
	for len(conn.send) == 0 {
		if time.Now().After(deadline) {
			t.Fatal("second delivery was not queued behind the blocked write")
		}
		time.Sleep(5 * time.Millisecond)
	}

	delete(fixture.grants, "s/h")
	server.DropHostScope(func(principal Principal) bool {
		return principal.Kind == KindDevice && principal.DeviceID == "d"
	}, "h")
	gate.open()

	firstCtx, firstCancel := context.WithTimeout(context.Background(), 2*time.Second)
	_, firstErr := readDeliveryBody(t, device, firstCtx)
	firstCancel()
	if firstErr != nil {
		t.Fatalf("pre-revocation delivery did not arrive: %v", firstErr)
	}
	secondCtx, secondCancel := context.WithTimeout(context.Background(), 2*time.Second)
	second, secondErr := readDeliveryBody(t, device, secondCtx)
	secondCancel()
	if secondErr != nil {
		t.Fatalf("unaffected Host delivery did not arrive after the other grant was revoked: %v", secondErr)
	}
	if string(second) != "live-queued" {
		t.Fatalf("unaffected Host delivery = %q, want %q", second, "live-queued")
	}
}

// readDeliveryBody reads frames until one Deliver arrives or the context ends.
func readDeliveryBody(t *testing.T, socket *websocket.Conn, ctx context.Context) ([]byte, error) {
	t.Helper()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			return nil, err
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr != nil {
			t.Fatalf("decode delivery: %v", decodeErr)
		}
		if frame.Type == TypeDeliver {
			return frame.Body, nil
		}
	}
}
