package ws

import (
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// A Host may subscribe to a granted Device's presence lane. A bound Host gets
// the same per-(Host, Device) edges directly without subscribing, so an
// explicit subscription must not make its view worse: when a Device is bound to
// two Hosts and the subscribed Host loses its own Device connection while the
// other Host keeps the Device globally online, the global presence feed does
// not publish (the Device is still online elsewhere) and the subscribed Host
// must still receive its per-Host offline edge.
func TestSubscribedBoundHostReceivesItsPerHostPresenceOfflineEdge(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	server.SetHostDeviceGrants(fakeHostGrants{active: map[string]bool{
		"h/d": true, "h2/d": true,
	}})
	httpServer := httptest.NewServer(server.Handler())
	t.Cleanup(httpServer.Close)
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	// Host h binds itself to the Device presence lane explicitly. This is the
	// documented, grant-gated Host subscription for presence/device/{id}.
	host1 := dial(t, url, "host:h:host-credential")
	waitConnections(t, server, 1)
	writeFrame(t, host1, Frame{Type: TypeSubscribe, MessageID: 1, Channel: DevicePresenceChannel("d")})
	if ack := readFrame(t, host1, TypeAck); ack.ErrorCode != statusOK {
		t.Fatalf("device presence subscribe = %+v", ack)
	}

	host2 := dial(t, url, "host:h2:host-credential")
	waitConnections(t, server, 2)

	dev1 := dial(t, url+"?host_id=h", "device-token")
	waitConnections(t, server, 3)
	if body, ok := readDevicePresenceFrom(t, host1, "d", 2*time.Second); !ok || body != 1 {
		t.Fatalf("host h online presence = %d, %v; want 1, true", body, ok)
	}

	dial(t, url+"?host_id=h2", "device-token")
	waitConnections(t, server, 4)
	if body, ok := readDevicePresenceFrom(t, host2, "d", 2*time.Second); !ok || body != 1 {
		t.Fatalf("host h2 online presence = %d, %v; want 1, true", body, ok)
	}

	// Close only the h-bound connection while the h2-bound connection remains
	// live. The Device is still globally online, so the global feed publishes
	// nothing; h must still observe the offline edge for its own scope.
	_ = dev1.CloseNow()
	waitConnections(t, server, 3)
	if body, ok := readDevicePresenceFrom(t, host1, "d", 2*time.Second); !ok || body != 0 {
		t.Fatalf("subscribed host h offline presence = %d, %v; want 0, true", body, ok)
	}
	// h2's own bound connection is still live and must not receive a
	// partial-disconnect edge for h's scope.
	if body, ok := readDevicePresenceFrom(t, host2, "d", 250*time.Millisecond); ok {
		t.Fatalf("host h2 received an unexpected presence body %d for h's partial disconnect", body)
	}
}
