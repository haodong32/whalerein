package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// readHostPresenceFrom consumes frames until it sees one Host presence frame
// for hostID, or the timeout expires.
func readHostPresenceFrom(t *testing.T, socket *websocket.Conn, hostID string, timeout time.Duration) (byte, bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	for {
		_, raw, err := socket.Read(ctx)
		if err != nil {
			return 0, false
		}
		frame, decodeErr := Decode(raw, MaxFrameSize)
		if decodeErr != nil {
			continue
		}
		if frame.Type == TypeDeliver && frame.Channel == HostPresenceChannel(hostID) && len(frame.Body) == 1 {
			return frame.Body[0], true
		}
	}
}

// A bound Device must learn the Host's current presence at registration instead
// of inferring it from its own Access subscription. The snapshot is also the
// base state a later transition updates: offline at registration, online when
// the Host connects, offline again when it disconnects.
func TestBoundDeviceReceivesHostPresenceSnapshotAndTransitions(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	// The Host is offline while the Device registers, so the first fact the
	// Device receives is an explicit offline presence, not a silent gap.
	device := dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 1)
	if body, ok := readHostPresenceFrom(t, device, "h", 2*time.Second); !ok || body != 0 {
		t.Fatalf("initial host presence = %d, %v; want offline snapshot", body, ok)
	}

	// When the Host connects, the auto-subscribed presence lane delivers the
	// online edge without any explicit SUBSCRIBE from the Device.
	host := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 2)
	if body, ok := readHostPresenceFrom(t, device, "h", 2*time.Second); !ok || body != 1 {
		t.Fatalf("host online presence = %d, %v; want 1", body, ok)
	}

	// And the disconnect edge is delivered on the same connection.
	_ = host.CloseNow()
	waitConnections(t, server, 1)
	if body, ok := readHostPresenceFrom(t, device, "h", 2*time.Second); !ok || body != 0 {
		t.Fatalf("host offline presence = %d, %v; want 0", body, ok)
	}
}

// The bound-Host presence feed is part of the fixed device subscription set, so
// a client never needs an extra SUBSCRIBE round trip for it.
func TestDeviceFixedChannelsIncludeHostPresence(t *testing.T) {
	channels := deviceFixedChannels("h", "d")
	presence := HostPresenceChannel("h")
	found := false
	seen := make(map[string]bool, len(channels))
	for _, channel := range channels {
		if seen[channel] {
			t.Fatalf("duplicate fixed channel %q", channel)
		}
		seen[channel] = true
		if channel == presence {
			found = true
		}
	}
	if !found {
		t.Fatalf("fixed channels %v do not include %q", channels, presence)
	}
	if len(channels) > maxSubscriptions {
		t.Fatalf("fixed channels %d exceed the subscription bound %d", len(channels), maxSubscriptions)
	}
	// The presence lane is subscribe-only for a Device but must still be
	// authorized by the same Host grant that admitted the handshake.
	principal := Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}
	if err := authorizeChannel(context.Background(), newAuthFixture(), principal, presence, DirectionSubscribe); err != nil {
		t.Fatalf("bound device cannot subscribe to its Host presence: %v", err)
	}
	if err := authorizeChannel(context.Background(), newAuthFixture(), principal, "presence/other", DirectionSubscribe); err == nil {
		t.Fatal("bound device subscribed to a foreign Host presence")
	}
}
