package ws

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// reauthCloseAuth authenticates the handshake, then answers REAUTH with the
// configured error so the transport's close-code mapping can be observed.
type reauthCloseAuth struct {
	calls     atomic.Int32
	reauthErr error
}

func (a *reauthCloseAuth) AuthenticateDeviceToken(context.Context, string) (DeviceIdentity, error) {
	if a.calls.Add(1) > 1 && a.reauthErr != nil {
		return DeviceIdentity{}, a.reauthErr
	}
	return DeviceIdentity{DeviceID: "d1", SessionID: "s1", ExpiresAt: time.Now().Add(4 * time.Minute)}, nil
}

func (a *reauthCloseAuth) AuthorizeHost(context.Context, DeviceIdentity, string) error { return nil }

func (a *reauthCloseAuth) AuthenticateHost(context.Context, string, string) (HostIdentity, error) {
	return HostIdentity{}, ErrUnauthorized
}

func reauthCloseCase(t *testing.T, reauthErr error) int {
	t.Helper()
	auth := &reauthCloseAuth{reauthErr: reauthErr}
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second}, auth, auth, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	socket := dial(t, url, "valid-token")
	waitConnections(t, server, 1)
	writeFrame(t, socket, Frame{Type: TypeReauth, Body: []byte("fresh-token")})
	return closeCode(t, socket)
}

// An authority store or revocation-cursor outage during REAUTH is retryable
// service unavailability, not an invalid permit. WIRE reserves 4402 for an
// invalid/expired/mismatched permit and 1011 for an unavailable authority
// store; misreporting 4402 makes every client treat it as permit expiry and
// start a refresh/reconnect cycle.
func TestReauthAuthorityUnavailableClosesWithInternalError(t *testing.T) {
	if code := reauthCloseCase(t, ErrUnavailable); code != int(websocket.StatusInternalError) {
		t.Fatalf("unavailable REAUTH closed with %d, want %d", code, int(websocket.StatusInternalError))
	}
}

// A genuine permit refusal (invalid, expired or for another identity) keeps the
// documented 4402 close so the client refreshes its permit.
func TestReauthRejectedPermitStillClosesWithReauthFailed(t *testing.T) {
	for name, refusal := range map[string]error{
		"unauthorized": ErrUnauthorized,
		"forbidden":    ErrForbidden,
	} {
		t.Run(name, func(t *testing.T) {
			if code := reauthCloseCase(t, refusal); code != CloseReauthFailed {
				t.Fatalf("%s REAUTH closed with %d, want %d", name, code, CloseReauthFailed)
			}
		})
	}
}
