package enforce

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// hostOverlapDeviceAuth refuses every Device handshake so these tests exercise
// only Host transport connections.
type hostOverlapDeviceAuth struct{}

func (hostOverlapDeviceAuth) AuthenticateDeviceToken(context.Context, string) (ws.DeviceIdentity, error) {
	return ws.DeviceIdentity{}, ws.ErrUnauthorized
}

func (hostOverlapDeviceAuth) AuthorizeHost(context.Context, ws.DeviceIdentity, string) error {
	return ws.ErrForbidden
}

// hostOverlapHostAuth admits one Host credential used by the overlap tests.
type hostOverlapHostAuth struct{}

func (hostOverlapHostAuth) AuthenticateHost(_ context.Context, hostID, credential string) (ws.HostIdentity, error) {
	if hostID == "h1" && credential == "cred" {
		return ws.HostIdentity{HostID: hostID}, nil
	}
	return ws.HostIdentity{}, ws.ErrUnauthorized
}

func newHostOverlapServer(t *testing.T) (*ws.Server, string) {
	t.Helper()
	server, err := ws.New(ws.Config{
		MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
	}, hostOverlapDeviceAuth{}, hostOverlapHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	return server, "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
}

func dialHostConnection(t *testing.T, url string) *websocket.Conn {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	socket, _, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": []string{"Bearer host:h1:cred"}},
	})
	if err != nil {
		t.Fatalf("dial Host: %v", err)
	}
	t.Cleanup(func() { _ = socket.CloseNow() })
	return socket
}

func waitHostConnections(t *testing.T, server *ws.Server, want int) []store.ScopeConnection {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for {
		hosts, _ := server.Registry().Counts()
		if hosts == want {
			connections := server.Registry().HostConnections("h1")
			if len(connections) == want {
				return connections
			}
		}
		if time.Now().After(deadline) {
			t.Fatalf("host connections = %d, want %d", hosts, want)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// Host disable must close every socket of a reconnect overlap, so the removed
// Host goes offline and later Host requests are not routed to it.
func TestHostDisableClosesEveryOverlappingHostConnection(t *testing.T) {
	server, url := newHostOverlapServer(t)
	_ = dialHostConnection(t, url)
	_ = dialHostConnection(t, url)
	frozen := waitHostConnections(t, server, 2)

	enforcer := New(&fakeAdmission{})
	enforcer.SetRegistry(server)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID: "h1", EnrollmentGeneration: 1, HostConnections: frozen,
	})
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Absent || len(receipt.Applied) != 2 {
		t.Fatalf("receipt = %+v, want both frozen connections applied", receipt)
	}

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if !server.HostOnline("h1") && len(server.Registry().HostConnections("h1")) == 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if server.HostOnline("h1") {
		t.Fatal("removed Host with an overlapping connection still reports online")
	}
	if connections := server.Registry().HostConnections("h1"); len(connections) != 0 {
		t.Fatalf("host connections after disable = %+v, want none", connections)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 300*time.Millisecond)
	defer cancel()
	if server.PublishHostRequestAcknowledged(ctx, "host/h1/request", []byte("body"), "corr", time.Time{}, 0) {
		t.Fatal("a Host request was routed to a removed Host")
	}
}

// A delayed retry for an old enrollment generation must not close a Host
// connection admitted after the freeze (a re-added Host); that connection stays
// online and keeps serving Host requests.
func TestHostDisableLeavesAReAddedGenerationConnectionUntouched(t *testing.T) {
	server, url := newHostOverlapServer(t)
	_ = dialHostConnection(t, url)
	_ = dialHostConnection(t, url)
	frozen := waitHostConnections(t, server, 2)

	replacement := dialHostConnection(t, url)
	waitHostConnections(t, server, 3)

	enforcer := New(&fakeAdmission{})
	enforcer.SetRegistry(server)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID: "h1", EnrollmentGeneration: 1, HostConnections: frozen,
	})
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Absent || len(receipt.Applied) != 2 {
		t.Fatalf("receipt = %+v, want only the two frozen old-generation connections", receipt)
	}

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		connections := server.Registry().HostConnections("h1")
		if len(connections) == 1 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	survivors := server.Registry().HostConnections("h1")
	if len(survivors) != 1 || !server.HostOnline("h1") {
		t.Fatalf("re-added Host connection did not survive: connections=%+v online=%v", survivors, server.HostOnline("h1"))
	}

	published := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		published <- server.PublishHostRequestAcknowledged(ctx, "host/h1/request", []byte("body"), "corr", time.Time{}, 0)
	}()

	readCtx, cancelRead := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancelRead()
	served := false
	for {
		_, raw, readErr := replacement.Read(readCtx)
		if readErr != nil {
			break
		}
		frame, decodeErr := ws.Decode(raw, ws.MaxFrameSize)
		if decodeErr != nil {
			continue
		}
		if frame.Type == ws.TypeDeliver && frame.Channel == "host/h1/request" {
			served = true
			ack, _ := ws.Encode(ws.Frame{Type: ws.TypeAck, MessageID: frame.MessageID})
			writeCtx, cancelWrite := context.WithTimeout(context.Background(), 2*time.Second)
			_ = replacement.Write(writeCtx, websocket.MessageBinary, ack)
			cancelWrite()
			break
		}
	}
	if !served {
		t.Fatal("Host request was not routed to the surviving re-added Host connection")
	}
	select {
	case ok := <-published:
		if !ok {
			t.Fatal("publish to the surviving re-added Host was not acknowledged")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("publish to the surviving re-added Host did not complete")
	}
}
