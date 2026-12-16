package ws

import (
	"sync"
	"testing"
	"time"
)

func presenceTestSubscriber(registry *Registry, hostID string) *Conn {
	sub := registryTestConn(Principal{Kind: KindHost, HostID: "watcher-" + hostID}, 900, "e")
	sub.server = &Server{}
	sub.pending = map[uint64]*pendingMessage{}
	sub.ackWaiters = map[uint64]chan bool{}
	registry.add(sub)
	registry.mu.Lock()
	registry.addChannelLocked(sub, "presence/device/d")
	registry.mu.Unlock()
	return sub
}

func presenceBodies(sub *Conn) []byte {
	var out []byte
	for {
		select {
		case frame := <-sub.send:
			if frame.Channel == "presence/device/d" {
				out = append(out, frame.Body[0])
			}
		default:
			return out
		}
	}
}

func presenceDevice(id uint64) *Conn {
	return registryTestConn(Principal{Kind: KindDevice, DeviceID: "d", SessionID: "s"}, id, "e")
}

// A reconnect between the liveness decision and delivery must not leave an
// offline frame after the online frame.
func TestPresenceReconnectRaceYieldsNoStaleOffline(t *testing.T) {
	registry := newRegistry()
	sub := presenceTestSubscriber(registry, "a")
	first := presenceDevice(1)
	if registry.add(first) {
		registry.publishPresence(first.principal, true)
	}
	if got := presenceBodies(sub); string(got) != "\x01" {
		t.Fatalf("initial presence = %v, want online", got)
	}

	// The last connection drops; the offline decision is made but not delivered.
	offline := registry.remove(first)
	if !offline {
		t.Fatal("removing the only connection must decide offline")
	}
	// The device reconnects and publishes before the stale offline delivery.
	second := presenceDevice(2)
	if registry.add(second) {
		registry.publishPresence(second.principal, true)
	}
	registry.publishPresence(first.principal, false)

	for _, body := range presenceBodies(sub) {
		if body == 0 {
			t.Fatal("stale offline delivered after the device reconnected")
		}
	}
}

func TestPresenceRemovingOneOfTwoLiveConnectionsPublishesNothing(t *testing.T) {
	registry := newRegistry()
	sub := presenceTestSubscriber(registry, "a")
	first, second := presenceDevice(1), presenceDevice(2)
	for _, conn := range []*Conn{first, second} {
		if registry.add(conn) {
			registry.publishPresence(conn.principal, true)
		}
	}
	presenceBodies(sub)
	if registry.remove(first) {
		t.Fatal("removing one of two connections reported offline")
	}
	registry.publishPresence(first.principal, false)
	if got := presenceBodies(sub); len(got) != 0 {
		t.Fatalf("published %v, want nothing", got)
	}
}

func TestPresenceRemovingLastConnectionPublishesOfflineOnce(t *testing.T) {
	registry := newRegistry()
	sub := presenceTestSubscriber(registry, "a")
	first, second := presenceDevice(1), presenceDevice(2)
	for _, conn := range []*Conn{first, second} {
		if registry.add(conn) {
			registry.publishPresence(conn.principal, true)
		}
	}
	presenceBodies(sub)
	for _, conn := range []*Conn{first, second} {
		if registry.remove(conn) {
			registry.publishPresence(conn.principal, false)
		}
	}
	// A duplicate delivery of the same transition stays silent.
	registry.publishPresence(second.principal, false)
	if got := presenceBodies(sub); string(got) != "\x00" {
		t.Fatalf("published %v, want exactly one offline", got)
	}
	registry.seqMu.Lock()
	leaked := len(registry.seqs)
	registry.seqMu.Unlock()
	if leaked != 0 {
		t.Fatalf("%d sequencers retained for an offline principal", leaked)
	}
}

// A stalled presence publish holds only its principal's sequencer: the
// registry-wide lock stays available to add and remove, and other principals
// still transition.
func TestPresencePublishDoesNotHoldRegistryLock(t *testing.T) {
	registry := newRegistry()
	entered := make(chan struct{})
	release := make(chan struct{})
	registry.setPresenceGrant(func(string, string) bool {
		close(entered)
		<-release
		return false
	})
	bound := registryTestConn(Principal{Kind: KindDevice, HostID: "h", DeviceID: "d", SessionID: "s"}, 1, "e")
	bound.server = &Server{}
	registry.add(bound)

	done := make(chan struct{})
	go func() {
		defer close(done)
		registry.publishPresence(bound.principal, true)
	}()
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("presence publish never reached the grant check")
	}

	progressed := make(chan struct{})
	go func() {
		defer close(progressed)
		other := registryTestConn(Principal{Kind: KindDevice, DeviceID: "other", SessionID: "s2"}, 2, "e")
		registry.add(other)
		registry.remove(other)
		registry.publishPresence(other.principal, false)
	}()
	select {
	case <-progressed:
	case <-time.After(2 * time.Second):
		t.Fatal("registry add/remove blocked behind a presence publish")
	}
	close(release)
	<-done
}

// Concurrent flapping must end with the state subscribers last saw equal to
// the final live state.
func TestPresenceConcurrentFlapEndsConsistent(t *testing.T) {
	registry := newRegistry()
	sub := presenceTestSubscriber(registry, "a")
	var wg sync.WaitGroup
	for i := uint64(1); i <= 8; i++ {
		wg.Add(1)
		go func(id uint64) {
			defer wg.Done()
			conn := presenceDevice(id)
			if registry.add(conn) {
				registry.publishPresence(conn.principal, true)
			}
			if registry.remove(conn) {
				registry.publishPresence(conn.principal, false)
			}
		}(i)
	}
	wg.Wait()
	bodies := presenceBodies(sub)
	if len(bodies) == 0 || bodies[len(bodies)-1] != 0 {
		t.Fatalf("last published state = %v, want offline", bodies)
	}
	for i := 1; i < len(bodies); i++ {
		if bodies[i] == bodies[i-1] {
			t.Fatalf("duplicate consecutive state in %v", bodies)
		}
	}
}
