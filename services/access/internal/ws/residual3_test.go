package ws

import (
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// dialRaw opens a handshake without failing the test, so a refused admission
// can be asserted instead of dying in the helper.
func dialRaw(url string) (*websocket.Conn, *http.Response, error) {
	header := http.Header{
		"Sec-WebSocket-Protocol": []string{Subprotocol},
		"Authorization":          []string{"Bearer device-token"},
	}
	return websocket.DefaultDialer.Dial(url, header)
}

// TestUnresolvableAddressSharesOneFailClosedBucket proves a client address the
// resolver cannot name does not escape the per-address bound: every such peer
// joins one shared bucket instead of being admitted without a limit.
func TestUnresolvableAddressSharesOneFailClosedBucket(t *testing.T) {
	fixture := newAuthFixture()
	server, err := New(Config{
		MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
		MaxConnectionsPerIP: 1, MaxConnectionsPerPrincipal: 8,
		ClientIP: func(*http.Request) string { return "" },
	}, fixture, fixture, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	first := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	_, response, err := dialRaw(url)
	if err == nil || response == nil || response.StatusCode != http.StatusTooManyRequests {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("second unresolved address status = %d, error = %v", status, err)
	}
	_ = first.Close()
	waitConnections(t, server, 0)
}

// TestFramesRejectReservedFields proves the envelope reserved parts are
// enforced rather than silently accepted.
func TestFramesRejectReservedFields(t *testing.T) {
	if _, err := Encode(Frame{Type: TypePing, Flags: 2}); err != ErrFrameFlags {
		t.Fatalf("unknown flags encoded: %v", err)
	}
	if _, err := Encode(Frame{Type: TypePing, Seq: 1}); err != ErrFrameSeq {
		t.Fatalf("reserved sequence encoded: %v", err)
	}
	raw, err := Encode(Frame{Type: TypePing})
	if err != nil {
		t.Fatal(err)
	}
	raw[2], raw[3] = 0, 2 // unknown flag bit
	if _, err := Decode(raw, MaxFrameSize); err != ErrFrameFlags {
		t.Fatalf("unknown flags decoded: %v", err)
	}
	raw[2], raw[3] = 0, 0
	raw[19] = 1 // reserved sequence, big-endian low byte
	if _, err := Decode(raw, MaxFrameSize); err != ErrFrameSeq {
		t.Fatalf("reserved sequence decoded: %v", err)
	}
}

// TestConcurrentCleanupReleasesEverySlotOnce races a kick, a client close and a
// malformed write against the single cleanup path. Run with -race: the
// registry entry, the address slot and the principal slot must all drain to
// zero without a double release.
func TestConcurrentCleanupReleasesEverySlotOnce(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)
	const clients = 8
	sockets := make([]*websocket.Conn, 0, clients)
	for range clients {
		sockets = append(sockets, dial(t, url, "device-token"))
	}
	waitConnections(t, server, clients)

	var wait sync.WaitGroup
	for index, socket := range sockets {
		wait.Add(1)
		go func(index int, socket *websocket.Conn) {
			defer wait.Done()
			switch index % 3 {
			case 0:
				server.Registry().Kick(CloseRevoked, "revoked",
					func(p Principal) bool { return p.SessionID == "s" })
			case 1:
				_ = socket.Close()
			default:
				_ = socket.WriteMessage(websocket.BinaryMessage, []byte{0xff})
				_ = socket.Close()
			}
		}(index, socket)
	}
	wait.Wait()
	waitConnections(t, server, 0)

	// Releasing the admission buckets happens during the same cleanup that
	// clears the registry, but the two observations are not atomic. Poll until
	// both drain instead of racing the last teardown step.
	deadline := time.Now().Add(3 * time.Second)
	for {
		server.ipMu.Lock()
		addresses := len(server.ips)
		server.ipMu.Unlock()
		server.prinMu.Lock()
		principals := len(server.prins)
		server.prinMu.Unlock()
		if addresses == 0 && principals == 0 {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("buckets = %d addresses, %d principals after cleanup", addresses, principals)
		}
		time.Sleep(10 * time.Millisecond)
	}
}
