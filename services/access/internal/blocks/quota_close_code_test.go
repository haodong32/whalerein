package blocks

import (
	"context"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// quotaBlockDeviceAuth admits one fixed Device/session for the transport test.
type quotaBlockDeviceAuth struct{}

func (quotaBlockDeviceAuth) AuthenticateDeviceToken(context.Context, string) (ws.DeviceIdentity, error) {
	return ws.DeviceIdentity{DeviceID: "d1", SessionID: "s1", ExpiresAt: time.Now().Add(time.Hour)}, nil
}

func (quotaBlockDeviceAuth) AuthorizeHost(context.Context, ws.DeviceIdentity, string) error {
	return nil
}

// quotaBlockHostAuth is never used by these tests.
type quotaBlockHostAuth struct{}

func (quotaBlockHostAuth) AuthenticateHost(context.Context, string, string) (ws.HostIdentity, error) {
	return ws.HostIdentity{}, errors.New("unused host authenticator")
}

const retryableQuotaCloseCode = 4410

// dialQuotaBlockServer starts a real WebSocket server with one Device
// connection and returns it with the live socket.
func dialQuotaBlockServer(t *testing.T) (*ws.Server, *websocket.Conn) {
	t.Helper()
	server, err := ws.New(ws.Config{
		MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second,
	}, quotaBlockDeviceAuth{}, quotaBlockHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	socket, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": {"Bearer device-token"}},
	})
	if err != nil {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("dial quota-block transport: %v (status %d)", err, status)
	}
	t.Cleanup(func() { _ = socket.CloseNow() })
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		hosts, devices := server.ServingCounts()
		if hosts == 0 && devices == 1 {
			return server, socket
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("device connection was not admitted")
	return nil, nil
}

// waitQuotaClose returns the close code the client observes after an active
// workspace quota block kicks its live connection. A quota block is cost
// protection, not revocation, so the close must be the retryable quota code,
// never 4403 (revocation) or a slow-consumer code.
func waitQuotaClose(t *testing.T, socket *websocket.Conn) int {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	for {
		_, _, err := socket.Read(ctx)
		if err == nil {
			continue
		}
		code := int(websocket.CloseStatus(err))
		if code == retryableQuotaCloseCode {
			return code
		}
		t.Fatalf("quota block closed connection with code %d (%v), want retryable quota close %d", code, err, retryableQuotaCloseCode)
	}
}

func TestEnforcerQuotaKickClosesDeviceWithRetryableQuotaCode(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	server, socket := dialQuotaBlockServer(t)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: time.Hour}, blocks, server, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return now }
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	waitQuotaClose(t, socket)
}

func TestEnforcerQuotaKickClosesSessionWithRetryableQuotaCode(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	server, socket := dialQuotaBlockServer(t)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		sessions: map[string][]string{"ws-1": {"s1"}},
	}
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: time.Hour}, blocks, server, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return now }
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	waitQuotaClose(t, socket)
}
