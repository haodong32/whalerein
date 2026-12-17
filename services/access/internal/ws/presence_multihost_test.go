package ws

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// readDevicePresenceFrom consumes frames until it sees one Device presence
// transition for device, or the timeout expires.
func readDevicePresenceFrom(t *testing.T, socket *websocket.Conn, device string, timeout time.Duration) (byte, bool) {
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
		if frame.Type == TypeDeliver && frame.Channel == DevicePresenceChannel(device) && len(frame.Body) == 1 {
			return frame.Body[0], true
		}
	}
}

// A Device bound to two Hosts must deliver each Host's own presence edge: the
// Host that gains a Device connection learns it is online, and the Host whose
// connection ends learns it is offline even while the other Host stays live.
func TestBoundDevicePresenceReachesEachHostOnItsOwnConnection(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{
		"h/d": true, "h2/d": true,
	}})
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	host1 := dial(t, url, "host:h:host-credential")
	host2 := dial(t, url, "host:h2:host-credential")
	waitConnections(t, server, 2)

	dev1 := dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 3)
	if body, ok := readDevicePresenceFrom(t, host1, "d", 2*time.Second); !ok || body != 1 {
		t.Fatalf("host h online presence = %d, %v; want 1, true", body, ok)
	}

	dev2 := dial(t, url+"?host_id=h2", "device-token")
	waitConnections(t, server, 4)
	if body, ok := readDevicePresenceFrom(t, host2, "d", 2*time.Second); !ok || body != 1 {
		t.Fatalf("host h2 online presence = %d, %v; want 1, true", body, ok)
	}

	// Close only the h2-bound connection while the h1 connection remains live.
	// h2 must receive the offline edge for its own scope.
	_ = dev2.CloseNow()
	waitConnections(t, server, 3)
	if body, ok := readDevicePresenceFrom(t, host2, "d", 2*time.Second); !ok || body != 0 {
		t.Fatalf("host h2 offline presence = %d, %v; want 0, true", body, ok)
	}

	// h1's connection is still live, so its next Device presence edge must be
	// the offline edge produced only when dev1 closes below. If the partial
	// disconnect had wrongly published offline to h1 first, this would read
	// that stale edge and the trailing duplicate check would catch the real one.
	_ = dev1.CloseNow()
	waitConnections(t, server, 2)
	if body, ok := readDevicePresenceFrom(t, host1, "d", 2*time.Second); !ok || body != 0 {
		t.Fatalf("host h offline presence = %d, %v; want 0, true", body, ok)
	}
	if body, ok := readDevicePresenceFrom(t, host1, "d", 250*time.Millisecond); ok {
		t.Fatalf("host h received an extra presence body %d after its connection closed", body)
	}
}

// The global Device presence feed keeps its first-online/last-offline contract
// while multi-Host bound connections publish per-Host edges independently.
func TestBoundMultiHostDeviceKeepsGlobalPresenceFeed(t *testing.T) {
	registry := newRegistry()
	watcher := presenceTestSubscriber(registry, "a")
	// Disable direct bound-Host pushes so the watcher only observes the global
	// presence/device/d feed.
	registry.setPresenceGrant(func(string, string) bool { return false })

	first := registryTestConn(Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}, 1, "e")
	second := registryTestConn(Principal{Kind: KindDevice, HostID: "h2", DeviceID: "d", SessionID: "s"}, 2, "e")

	if !registry.add(first) {
		t.Fatal("first bound connection did not report a presence transition")
	}
	registry.publishPresence(first.principal, true)
	if got := presenceBodies(watcher); string(got) != "\x01" {
		t.Fatalf("global online presence = %v, want online", got)
	}

	if !registry.add(second) {
		t.Fatal("second Host-bound connection did not report a per-Host transition")
	}
	registry.publishPresence(second.principal, true)
	if got := presenceBodies(watcher); len(got) != 0 {
		t.Fatalf("second Host connection published a duplicate global edge: %v", got)
	}

	if !registry.remove(second) {
		t.Fatal("partial disconnect did not report a per-Host transition")
	}
	registry.publishPresence(second.principal, false)
	if got := presenceBodies(watcher); len(got) != 0 {
		t.Fatalf("partial disconnect published a global offline edge: %v", got)
	}

	if !registry.remove(first) {
		t.Fatal("last disconnect did not report a presence transition")
	}
	registry.publishPresence(first.principal, false)
	if got := presenceBodies(watcher); string(got) != "\x00" {
		t.Fatalf("global offline presence = %v, want offline", got)
	}
}
