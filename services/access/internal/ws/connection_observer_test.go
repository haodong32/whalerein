package ws

import (
	"sync"
	"testing"
	"time"
)

// A Device identity can hold several connections at once (a watcher and a
// command). The query lane binds a waiter to one exact connection, so every
// connection must be reported, not only the first that makes it online.
func TestEveryConnectionIsReportedToTheObserver(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	url := newTestURL(t, server)

	type event struct {
		ref       Ref
		connected bool
	}
	var mu sync.Mutex
	var events []event
	server.SetConnectionObserver(func(_ Principal, ref Ref, connected bool) {
		mu.Lock()
		events = append(events, event{ref: ref, connected: connected})
		mu.Unlock()
	})
	connectedRefs := func() map[Ref]bool {
		mu.Lock()
		defer mu.Unlock()
		refs := make(map[Ref]bool)
		for _, item := range events {
			if item.connected {
				refs[item.ref] = true
			}
		}
		return refs
	}

	first := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	second := dial(t, url, "device-token")
	waitConnections(t, server, 2)

	deadline := time.Now().Add(2 * time.Second)
	for len(connectedRefs()) < 2 && time.Now().Before(deadline) {
		time.Sleep(2 * time.Millisecond)
	}
	if refs := connectedRefs(); len(refs) != 2 {
		t.Fatalf("observed %d connections, want 2", len(refs))
	}

	_ = first.CloseNow()
	_ = second.CloseNow()
	deadline = time.Now().Add(2 * time.Second)
	for {
		mu.Lock()
		disconnects := 0
		for _, item := range events {
			if !item.connected {
				disconnects++
			}
		}
		mu.Unlock()
		if disconnects >= 2 || time.Now().After(deadline) {
			if disconnects < 2 {
				t.Fatalf("observed %d disconnects, want 2", disconnects)
			}
			return
		}
		time.Sleep(2 * time.Millisecond)
	}
}
