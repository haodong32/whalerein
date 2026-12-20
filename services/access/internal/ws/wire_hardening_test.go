package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func newBoundedTestServer(t *testing.T, maxFrame int) (*Server, string) {
	t.Helper()
	fixture := newAuthFixture()
	server, err := New(Config{MaxFrame: maxFrame, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	return server, "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
}

// The data plane is binary protobuf; a text frame closes with 1003.
func TestTextFramesCloseWithUnsupportedData(t *testing.T) {
	server, url := newBoundedTestServer(t, MaxFrameSize)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := socket.Write(ctx, websocket.MessageText, []byte(`{"type":1}`)); err != nil {
		t.Fatal(err)
	}
	if code := closeCode(t, socket); code != int(websocket.StatusUnsupportedData) {
		t.Fatalf("close code = %d, want 1003", code)
	}
}

// A frame above the configured bound closes with 1009, not the generic 1000.
func TestOversizeFramesCloseWithMessageTooBig(t *testing.T) {
	server, url := newBoundedTestServer(t, 128)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	raw, err := Encode(Frame{Type: TypePublish, MessageID: 1, Channel: "host/h/device/d/command",
		Body: make([]byte, 512)})
	if err != nil {
		t.Fatal(err)
	}
	if len(raw) <= 128 {
		t.Fatalf("test frame is only %d bytes", len(raw))
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := socket.Write(ctx, websocket.MessageBinary, raw); err != nil {
		t.Fatal(err)
	}
	if code := closeCode(t, socket); code != int(websocket.StatusMessageTooBig) {
		t.Fatalf("close code = %d, want 1009", code)
	}
}

// A PUBLISH with a foreign relay epoch is refused with an explicit ACK error
// and never reaches the routed handler.
func TestPublishValidatesRelayEpochBeforeAcknowledging(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	routed := make(chan ServerMessage, 1)
	server.SetInboundHandler(func(message ServerMessage) { routed <- message })
	defer server.SetInboundHandler(nil)

	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypePublish, MessageID: 1, Channel: "host/h/device/d/command",
		Body: requestBody(t, "h", "d", "req-1", RelayEpoch-1)})
	if status := readAck(t, device, 1); status != statusForbidden {
		t.Fatalf("foreign epoch ack status = %d, want forbidden", status)
	}
	select {
	case message := <-routed:
		t.Fatalf("invalid frame reached the relay: %+v", message)
	case <-time.After(200 * time.Millisecond):
	}

	// A structurally invalid body is refused the same way.
	writeFrame(t, device, Frame{Type: TypePublish, MessageID: 2, Channel: "host/h/device/d/command", Body: []byte("not-protobuf")})
	if status := readAck(t, device, 2); status != statusForbidden {
		t.Fatalf("malformed body ack status = %d, want forbidden", status)
	}
}

// The configured ws.max_frame bounds outbound frames too. A server-authored
// frame above it closes the connection with 1009 rather than writing it.
func TestOutboundFramesHonorTheConfiguredMaxFrame(t *testing.T) {
	server, url := newBoundedTestServer(t, 256)
	socket := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, socket, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/receipt"})
	_ = readFrame(t, socket, TypeAck)

	server.Publish("host/h/device/d/receipt", make([]byte, 512), "", true, time.Now().Add(time.Minute))
	if code := closeCode(t, socket); code != int(websocket.StatusMessageTooBig) {
		t.Fatalf("close code = %d, want 1009", code)
	}
}

// An expired ack waiter is closed during pruning so the publishing caller fails
// fast instead of waiting out the full publish timeout.
func TestExpiredAckWaiterFailsFast(t *testing.T) {
	server, url := newBoundedTestServer(t, MaxFrameSize)
	socket := dial(t, url, "host:h:host-credential")
	defer socket.CloseNow()
	waitConnections(t, server, 1)
	// Hosts auto-subscribe to their fixed request lane; the expired frame is
	// queued on that lane and its waiter pruned without waiting for the timeout.
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	start := time.Now()
	if server.PublishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "corr",
		time.Now().Add(-time.Minute), 0) {
		t.Fatal("an expired reliable publish reported success")
	}
	if elapsed := time.Since(start); elapsed > 3*time.Second {
		t.Fatalf("expired waiter took %v instead of failing at the prune tick", elapsed)
	}
}
