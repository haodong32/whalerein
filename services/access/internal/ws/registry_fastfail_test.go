package ws

import (
	"context"
	"testing"
	"time"
)

// addedHostConn registers one live Host connection on the registry with the
// per-connection ACK bookkeeping a real socket has, so a Host request publish
// can target it without a network round trip.
func addedHostConn(t *testing.T, server *Server, hostID string, id uint64) *Conn {
	t.Helper()
	conn := registryTestConn(Principal{Kind: KindHost, HostID: hostID}, id, server.Epoch())
	conn.server = server
	conn.pending = map[uint64]*pendingMessage{}
	conn.ackWaiters = map[uint64]chan bool{}
	server.registry.add(conn)
	return conn
}

// acknowledgeNextHostDelivery reads the next queued Host request delivery and
// acknowledges it, completing the publisher's acknowledged delivery.
func acknowledgeNextHostDelivery(t *testing.T, conn *Conn) {
	t.Helper()
	select {
	case frame := <-conn.send:
		if frame.Type != TypeDeliver {
			t.Fatalf("queued frame type = %q, want a delivery", frame.Type)
		}
		if frame.MessageID == 0 {
			t.Fatal("reliable delivery carried no message id")
		}
		conn.acknowledge(frame.MessageID)
	case <-time.After(2 * time.Second):
		t.Fatal("the Host request was not delivered to the reconnected Host")
	}
}

func recordedHostDisconnect(registry *Registry, hostID string) (time.Time, bool) {
	registry.mu.RLock()
	defer registry.mu.RUnlock()
	disconnectedAt, ok := registry.hostDisconnectedAt[hostID]
	return disconnectedAt, ok
}

// A Host that never connected to this node after the startup grace is
// genuinely offline: the publish fails immediately instead of holding the
// client until its own publish timeout.
func TestPublishHostRequestAcknowledgedFailsImmediatelyForNeverConnectedHost(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now().Add(-10 * time.Second)
	registry.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h-offline"), []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish to a Host that never connected reported success")
	}
	if elapsed := time.Since(start); elapsed > 250*time.Millisecond {
		t.Fatalf("publish to a never-connected Host waited %v, want an immediate failure", elapsed)
	}
}

// A Host whose recorded disconnect is older than the reconnect grace window is
// offline again: the publish fails immediately, without a timer.
func TestPublishHostRequestAcknowledgedFailsImmediatelyAfterReconnectWindow(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	base := time.Now()
	clockNow := base
	registry.mu.Lock()
	registry.now = func() time.Time { return clockNow }
	registry.startedAt = base.Add(-10 * time.Second)
	registry.mu.Unlock()

	conn := addedHostConn(t, server, "h", 1)
	registry.remove(conn)
	clockNow = base.Add(hostReconnectGraceWindow + time.Second)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish to a Host disconnected past the grace window reported success")
	}
	if elapsed := time.Since(start); elapsed > 250*time.Millisecond {
		t.Fatalf("publish to a Host disconnected past the grace window waited %v, want an immediate failure", elapsed)
	}
}

// A disconnect inside the reconnect grace window is a reconnect blip, not a
// final offline decision: the publish waits for the return and acknowledges it.
func TestPublishHostRequestAcknowledgedWaitsForReconnectWithinWindow(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	base := time.Now()
	clockNow := base
	registry.mu.Lock()
	registry.now = func() time.Time { return clockNow }
	registry.startedAt = base.Add(-10 * time.Second)
	registry.mu.Unlock()

	old := addedHostConn(t, server, "h", 1)
	registry.remove(old)
	if _, tracked := recordedHostDisconnect(registry, "h"); !tracked {
		t.Fatal("removing the last Host connection did not record the disconnect")
	}

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		done <- registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "corr", time.Time{}, 0)
	}()

	// The recorded disconnect must be tolerated, not treated as final.
	time.Sleep(50 * time.Millisecond)
	select {
	case ok := <-done:
		t.Fatalf("publish returned %v before the Host reconnected", ok)
	default:
	}

	replacement := addedHostConn(t, server, "h", 2)
	if _, tracked := recordedHostDisconnect(registry, "h"); tracked {
		t.Fatal("a re-registered Host connection did not clear the recorded disconnect")
	}
	acknowledgeNextHostDelivery(t, replacement)
	select {
	case ok := <-done:
		if !ok {
			t.Fatal("a Host that reconnected and acknowledged inside the grace window was reported offline")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("publish did not complete after the replacement Host acknowledged")
	}
}

// While Access is inside its startup grace window an unknown Host may still be
// reconnecting after the restart, so the publish waits instead of failing.
func TestPublishHostRequestAcknowledgedWaitsDuringStartupGrace(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now()
	registry.mu.Unlock()

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		done <- registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h-fresh"), []byte("body"), "corr", time.Time{}, 0)
	}()

	time.Sleep(50 * time.Millisecond)
	select {
	case ok := <-done:
		t.Fatalf("publish returned %v during the startup grace window before the Host connected", ok)
	default:
	}

	conn := addedHostConn(t, server, "h-fresh", 1)
	acknowledgeNextHostDelivery(t, conn)
	select {
	case ok := <-done:
		if !ok {
			t.Fatal("a Host that connected and acknowledged during the startup grace window was reported offline")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("publish did not complete after the Host acknowledged during the startup grace window")
	}
}

// Inside the startup grace window a Host that never reconnects still bounds the
// wait. The context here ends the wait early so the suite stays fast; the grace
// window itself is asserted separately at its boundary.
func TestPublishHostRequestAcknowledgedBoundsTheStartupGraceWait(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now()
	registry.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h-absent"), []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish with no Host subscriber reported success")
	}
	elapsed := time.Since(start)
	if elapsed < 80*time.Millisecond {
		t.Fatalf("publish returned after %v, want to wait out the startup grace for an unknown Host", elapsed)
	}
	if elapsed >= hostReconnectGraceWindow {
		t.Fatalf("publish waited %v, want the reconnect window as the upper bound", elapsed)
	}
}

// A Host that disconnected just before the grace window ends gets exactly the
// remaining time, and then the publish fails without waiting out the context.
func TestPublishHostRequestAcknowledgedFailsAtReconnectWindowBoundary(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now().Add(-10 * time.Second)
	registry.hostDisconnectedAt["h"] = time.Now().Add(-(hostReconnectGraceWindow - 120*time.Millisecond))
	registry.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish to a Host without a live subscriber reported success")
	}
	elapsed := time.Since(start)
	if elapsed < 60*time.Millisecond {
		t.Fatalf("publish returned after %v, want the remaining reconnect window as the bound", elapsed)
	}
	if elapsed > time.Second {
		t.Fatalf("publish waited %v, want the reconnect window to bound the wait", elapsed)
	}
}

// The recorded disconnect is per Host connection set: an intermediate removal
// while another Host connection is live records nothing, the last removal
// records the time, and the next registration clears it.
func TestRegistryTracksHostDisconnectOnlyAfterTheLastConnection(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	base := time.Now()
	clockNow := base
	registry.mu.Lock()
	registry.now = func() time.Time { return clockNow }
	registry.startedAt = base.Add(-10 * time.Second)
	registry.mu.Unlock()

	first := addedHostConn(t, server, "h", 1)
	second := addedHostConn(t, server, "h", 2)
	registry.remove(first)
	if _, tracked := recordedHostDisconnect(registry, "h"); tracked {
		t.Fatal("removing one of two live Host connections recorded a disconnect")
	}
	registry.remove(second)
	disconnectedAt, tracked := recordedHostDisconnect(registry, "h")
	if !tracked {
		t.Fatal("removing the last Host connection did not record the disconnect")
	}
	if !disconnectedAt.Equal(base) {
		t.Fatalf("recorded disconnect = %v, want the injected clock %v", disconnectedAt, base)
	}

	clockNow = base.Add(time.Second)
	addedHostConn(t, server, "h", 3)
	if _, tracked := recordedHostDisconnect(registry, "h"); tracked {
		t.Fatal("a re-registered Host connection did not clear the recorded disconnect")
	}
}

// A clock that moved backwards must not extend the reconnect bound beyond its
// grace window.
func TestHostRequestOfflineWaitClampsClockSkew(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	base := time.Now()
	registry.mu.Lock()
	registry.now = func() time.Time { return base }
	registry.startedAt = base.Add(-10 * time.Second)
	registry.hostDisconnectedAt["h"] = base.Add(time.Second)
	registry.mu.Unlock()

	wait, bounded, failFast := registry.hostRequestOfflineWait(HostRequestChannel("h"))
	if !bounded || failFast {
		t.Fatalf("bounded = %v, failFast = %v, want a bounded wait", bounded, failFast)
	}
	if wait != hostReconnectGraceWindow {
		t.Fatalf("wait = %v, want the full %v grace window after clamping", wait, hostReconnectGraceWindow)
	}
}

// A channel that is not a canonical Host request lane keeps the legacy
// wait-until-context behavior instead of guessing an offline decision.
func TestPublishHostRequestAcknowledgedKeepsLegacyWaitForOtherChannels(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now().Add(-10 * time.Second)
	registry.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, "not-a-channel", []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish on an unknown channel reported success")
	}
	if elapsed := time.Since(start); elapsed < 80*time.Millisecond {
		t.Fatalf("publish returned after %v, want the legacy wait-until-context behavior", elapsed)
	}
}

// A socket can close before its registry entry is removed; that teardown window
// is a reconnect blip, not proof that the Host is absent. A Host request publish
// must tolerate it and deliver to the replacement connection instead of failing
// immediately, which is what the closed-socket handling in this lane documents.
func TestPublishHostRequestAcknowledgedToleratesAClosedSocketMidTeardown(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now().Add(-10 * time.Second)
	registry.mu.Unlock()

	old := addedHostConn(t, server, "h", 1)
	// The socket closes, but the read loop has not yet removed the connection
	// from the routing table: the exact state the liveness queries already model.
	close(old.closed)

	done := make(chan bool, 1)
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		done <- registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "corr", time.Time{}, 0)
	}()

	// The publish must not decide the Host is offline while its replacement can
	// still connect inside the reconnect window.
	time.Sleep(50 * time.Millisecond)
	select {
	case ok := <-done:
		t.Fatalf("publish returned %v immediately for a Host whose socket closed mid-teardown, want the reconnect window tolerated", ok)
	default:
	}

	replacement := addedHostConn(t, server, "h", 2)
	acknowledgeNextHostDelivery(t, replacement)
	select {
	case ok := <-done:
		if !ok {
			t.Fatal("a Host that reconnected during teardown was reported offline")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("publish did not complete after the replacement Host acknowledged")
	}
}

// A live Host connection that is not subscribed to its request lane is not a
// reconnect blip: no replacement is needed and nothing will start receiving
// inside the reconnect window, so the publish must fail fast instead of stalling
// the caller for the full window.
//
// This case is a guard rather than a red proof: the unmodified base already
// fails fast here because a live connection implies no recorded disconnect.
// The behaviour change (a tracked but closed connection waits for its
// replacement) is red-proven by
// TestPublishHostRequestAcknowledgedToleratesAClosedSocketMidTeardown.
func TestPublishHostRequestAcknowledgedFailsFastForLiveUnsubscribedHost(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	registry.mu.Lock()
	registry.startedAt = time.Now().Add(-10 * time.Second)
	registry.mu.Unlock()

	conn := addedHostConn(t, server, "h", 1)
	// The Host stays live but leaves its request lane (TypeUnsubscribe is not
	// authorization-gated), so no live receiver can take the request.
	registry.unsubscribe(conn, HostRequestChannel("h"))

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	start := time.Now()
	if registry.publishHostRequestAcknowledged(ctx, HostRequestChannel("h"), []byte("body"), "", time.Time{}, 0) {
		t.Fatal("a publish to an unsubscribed live Host reported success")
	}
	if elapsed := time.Since(start); elapsed > 250*time.Millisecond {
		t.Fatalf("publish waited %v for a live Host that cannot receive the request, want a fast failure", elapsed)
	}
}
