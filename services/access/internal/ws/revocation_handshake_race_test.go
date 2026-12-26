package ws

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// A revocation that commits after a handshake authenticated the principal but
// before the new connection is added to the registry must not admit that
// connection into the revoked scope. The transport fence and close calls a
// grant revocation performs run while the handshake is held between its
// post-authentication admission gate and the WebSocket upgrade. Once the
// handshake resumes, no device event may be routed to the connection.
func TestRevocationRacingAnInFlightHandshakeDoesNotAdmitTheConnection(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{"h/d": true}})
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)

	entered := make(chan struct{})
	release := make(chan struct{})
	var once sync.Once
	server.SetBlocker(func(kind, id string) bool {
		if kind == "device" && id == "d" {
			once.Do(func() {
				close(entered)
				<-release
			})
		}
		return false
	})

	type dialResult struct {
		socket *websocket.Conn
		err    error
	}
	dialed := make(chan dialResult, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		socket, _, err := websocket.Dial(ctx, url+"?host_id=h", &websocket.DialOptions{
			Subprotocols: []string{Subprotocol},
			HTTPHeader:   http.Header{"Authorization": []string{"Bearer device-token"}},
		})
		dialed <- dialResult{socket: socket, err: err}
	}()

	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("device handshake did not reach the post-authentication gate")
	}

	// These are the transport fence and close operations a grant revocation
	// performs after the durable revoke commits. The connection is not in the
	// registry yet, so only a handshake admission check can stop it.
	server.DropHostScope(func(p Principal) bool { return p.Kind == KindDevice && p.DeviceID == "d" }, "h")
	server.KickRefs(func(p Principal) bool { return p.Kind == KindDevice && p.DeviceID == "d" }, CloseRevoked, "device revoked")
	close(release)

	var result dialResult
	select {
	case result = <-dialed:
	case <-time.After(5 * time.Second):
		t.Fatal("device handshake did not finish after the revocation")
	}
	if result.err != nil {
		// Refusing the handshake outright also satisfies the invariant.
		return
	}
	t.Cleanup(func() { _ = result.socket.CloseNow() })

	// Wait briefly for a buggy server to register the racing connection.
	deadline := time.Now().Add(500 * time.Millisecond)
	for time.Now().Before(deadline) {
		if _, devices := server.Registry().Counts(); devices >= 1 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}

	// A Host event for the revoked Device must not reach this connection.
	server.Publish(DeviceEventChannel("h", "d"), []byte("revoked-scope-event"), "", true, time.Time{})

	readCtx, cancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
	defer cancel()
	for {
		_, raw, err := result.socket.Read(readCtx)
		if err != nil {
			return
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr != nil {
			continue
		}
		if frame.Type == TypeDeliver && frame.Channel == DeviceEventChannel("h", "d") {
			t.Fatalf("revoked device connection received a routed event after revocation: %+v", frame)
		}
	}
}

// The same revocation race applies to a Host connection: a Host revocation
// that commits while the Host handshake is between authentication and
// registration must not leave the revoked Host online and able to publish.
func TestHostRevocationRacingAnInFlightHandshakeDoesNotAdmitTheConnection(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	entered := make(chan struct{})
	release := make(chan struct{})
	var once sync.Once
	server.SetBlocker(func(kind, id string) bool {
		if kind == "host" && id == "h2" {
			once.Do(func() {
				close(entered)
				<-release
			})
		}
		return false
	})

	type dialResult struct {
		socket *websocket.Conn
		err    error
	}
	dialed := make(chan dialResult, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		socket, _, err := websocket.Dial(ctx, url, &websocket.DialOptions{
			Subprotocols: []string{Subprotocol},
			HTTPHeader:   http.Header{"Authorization": []string{"Bearer host:h2:host-credential"}},
		})
		dialed <- dialResult{socket: socket, err: err}
	}()

	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("Host handshake did not reach the post-authentication gate")
	}

	// The transport operations a Host revocation performs.
	server.DropHostScope(func(p Principal) bool { return p.Kind == KindHost && p.HostID == "h2" }, "h2")
	server.KickHost("h2")
	close(release)

	var result dialResult
	select {
	case result = <-dialed:
	case <-time.After(5 * time.Second):
		t.Fatal("Host handshake did not finish after the revocation")
	}
	if result.err != nil {
		return
	}
	t.Cleanup(func() { _ = result.socket.CloseNow() })

	deadline := time.Now().Add(500 * time.Millisecond)
	for time.Now().Before(deadline) {
		if server.HostOnline("h2") {
			t.Fatal("revoked Host connection was admitted after the revocation")
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// Freezing Host connections for a concurrent Host removal must fence an
// in-flight Host handshake before DropHostScope or Kick runs, so a removed
// Host whose handshake authenticated before removal commits cannot sneak into
// tryAdd after freezeHostConnection observed zero live connections.
func TestHostRemovalFreezeRacingAnInFlightHostHandshakeDoesNotAdmitTheConnection(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	entered := make(chan struct{})
	release := make(chan struct{})
	var once sync.Once
	server.SetBlocker(func(kind, id string) bool {
		if kind == "host" && id == "h2" {
			once.Do(func() {
				close(entered)
				<-release
			})
		}
		return false
	})

	type dialResult struct {
		socket *websocket.Conn
		err    error
	}
	dialed := make(chan dialResult, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		socket, _, err := websocket.Dial(ctx, url, &websocket.DialOptions{
			Subprotocols: []string{Subprotocol},
			HTTPHeader:   http.Header{"Authorization": []string{"Bearer host:h2:host-credential"}},
		})
		dialed <- dialResult{socket: socket, err: err}
	}()

	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("Host handshake did not reach the post-authentication gate")
	}

	// Host removal freezes the Host's live connection set before dropping
	// scopes or kicking refs. Even with no live connection yet, this snapshot
	// must advance the revocation epoch so the racing handshake is rejected
	// when it reaches tryAdd.
	if frozen := server.HostConnections("h2"); len(frozen) != 0 {
		t.Fatalf("frozen Host connections = %+v, want none", frozen)
	}
	close(release)

	var result dialResult
	select {
	case result = <-dialed:
	case <-time.After(5 * time.Second):
		t.Fatal("Host handshake did not finish after HostConnections freeze")
	}
	if result.err != nil {
		return
	}
	t.Cleanup(func() { _ = result.socket.CloseNow() })

	deadline := time.Now().Add(500 * time.Millisecond)
	for time.Now().Before(deadline) {
		if server.HostOnline("h2") {
			t.Fatal("Host connection racing HostConnections freeze was admitted")
		}
		time.Sleep(5 * time.Millisecond)
	}
}
