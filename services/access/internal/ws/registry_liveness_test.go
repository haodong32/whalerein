package ws

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func registryTestConn(principal Principal, id uint64, epoch string) *Conn {
	return &Conn{
		principal: principal,
		id:        id,
		epoch:     epoch,
		send:      make(chan Frame, sendQueue),
		liveSend:  make(chan Frame, bestEffortQueueLimit),
		closed:    make(chan struct{}),
	}
}

// A socket closes before its registry entry is removed. Every liveness query
// must ignore it immediately, while Counts, ServingCounts and
// PrincipalConnections intentionally keep counting it until removal so metrics
// and readiness accounting does not drop a connection mid-teardown.
func TestRegistryLivenessQueriesExcludeClosedSocketsWhileCountsKeepAccounting(t *testing.T) {
	registry := newRegistry()
	liveHost := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 1, "e")
	closedHost := registryTestConn(Principal{Kind: KindHost, HostID: "h"}, 2, "e")
	closedOnlyHost := registryTestConn(Principal{Kind: KindHost, HostID: "h-closed"}, 3, "e")
	liveDevice := registryTestConn(Principal{
		Kind: KindDevice, HostID: "h", DeviceID: "d-live", SessionID: "s-live",
	}, 4, "e")
	closedDevice := registryTestConn(Principal{
		Kind: KindDevice, HostID: "h", DeviceID: "d-closed", SessionID: "s-closed",
	}, 5, "e")
	for _, conn := range []*Conn{liveHost, closedHost, closedOnlyHost, liveDevice, closedDevice} {
		registry.add(conn)
	}
	close(closedHost.closed)
	close(closedOnlyHost.closed)
	close(closedDevice.closed)

	// Host lookups must prefer the live connection over a newer closed duplicate
	// and report a Host with only closed sockets as offline.
	if ref, ok := registry.HostConnection("h"); !ok || ref.ID != liveHost.id {
		t.Fatalf("HostConnection = %+v, %v, want live connection %d", ref, ok, liveHost.id)
	}
	if _, ok := registry.HostConnection("h-closed"); ok {
		t.Fatal("HostConnection reported a Host whose only socket is closed")
	}
	if !registry.HostOnline("h") {
		t.Fatal("HostOnline reported a Host with a live connection offline")
	}
	if registry.HostOnline("h-closed") {
		t.Fatal("HostOnline reported a Host whose only socket is closed online")
	}

	// Device lookups must ignore the closed socket for the same reason.
	if ids := registry.ConnectedDeviceIDs(); !ids["d-live"] || ids["d-closed"] {
		t.Fatalf("ConnectedDeviceIDs = %+v, want only the live device", ids)
	}
	if connections := registry.DeviceConnections("d-closed"); len(connections) != 0 {
		t.Fatalf("DeviceConnections returned %+v for a closed socket", connections)
	}
	if connections := registry.DeviceConnections("d-live"); len(connections) != 1 || connections[0].Ref.ID != liveDevice.id {
		t.Fatalf("DeviceConnections returned %+v, want only the live connection", connections)
	}
	closedRef := store.ConnectionRef{Epoch: closedDevice.epoch, ID: closedDevice.id}
	if session, ok := registry.DeviceConnectionSession("d-closed", closedRef); ok || session != "" {
		t.Fatalf("DeviceConnectionSession returned %q for a closed socket", session)
	}
	liveRef := store.ConnectionRef{Epoch: liveDevice.epoch, ID: liveDevice.id}
	if session, ok := registry.DeviceConnectionSession("d-live", liveRef); !ok || session != "s-live" {
		t.Fatalf("DeviceConnectionSession returned %q, %v for the live socket", session, ok)
	}

	// Fan-out and acknowledged publish selection must skip the closed socket.
	registry.publish(HostRequestChannel("h"), []byte("probe"), "", false, time.Time{})
	if queued := len(liveHost.liveSend); queued != 1 {
		t.Fatalf("live Host queued %d best-effort frames, want 1", queued)
	}
	if queued := len(closedHost.send) + len(closedHost.liveSend); queued != 0 {
		t.Fatalf("closed Host queued %d frames, want 0", queued)
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h-closed"), []byte("probe"), "", time.Time{}, 0) {
		t.Fatal("publishHostRequestAcknowledged targeted a closed Host socket")
	}
	if queued := len(closedOnlyHost.send); queued != 0 {
		t.Fatalf("closed Host queued %d acknowledged-publish frames, want 0", queued)
	}

	// The counters are accounting and intentionally keep the closed sockets
	// until remove() runs.
	if hosts, devices := registry.Counts(); hosts != 3 || devices != 2 {
		t.Fatalf("Counts = %d hosts, %d devices, want 3 and 2 including closed sockets", hosts, devices)
	}
	if hosts, devices := registry.ServingCounts(); hosts != 2 || devices != 2 {
		t.Fatalf("ServingCounts = %d hosts, %d devices, want 2 and 2 including closed sockets", hosts, devices)
	}
	if got := registry.PrincipalConnections(Principal{Kind: KindHost, HostID: "h"}); got != 2 {
		t.Fatalf("PrincipalConnections(h) = %d, want 2 including the closed duplicate", got)
	}
	if got := registry.PrincipalConnections(Principal{Kind: KindDevice, DeviceID: "d-closed"}); got != 1 {
		t.Fatalf("PrincipalConnections(d-closed) = %d, want 1 including the closed socket", got)
	}
}
