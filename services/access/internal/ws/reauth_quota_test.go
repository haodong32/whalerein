package ws

import (
	"testing"
	"time"

	"github.com/coder/websocket"
)

// A valid REAUTH from a principal the quota block gate refuses is cost
// protection, not a policy violation: WIRE and the transport contract require
// the retryable 4410 quota close so Core can keep the pairing and retry after
// the quota reset. The 4400 branch is reserved for non-quota policy failures.
func TestReauthFromQuotaBlockedPrincipalClosesWithQuotaExceeded(t *testing.T) {
	auth := &reauthCloseAuth{}
	server, err := New(Config{MaxFrame: MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second}, auth, auth, nil)
	if err != nil {
		t.Fatal(err)
	}
	url := newTestURL(t, server)
	socket := dial(t, url, "valid-token")
	waitConnections(t, server, 1)
	server.SetBlocker(func(kind, id string) bool { return kind == "device" && id == "d1" })
	writeFrame(t, socket, Frame{Type: TypeReauth, Body: []byte("fresh-token")})
	err = readUntilClosed(t, socket)
	if code := int(websocket.CloseStatus(err)); code != CloseQuotaExceeded {
		t.Fatalf("quota-blocked REAUTH closed with %d, want %d: %v", code, CloseQuotaExceeded, err)
	}
}
