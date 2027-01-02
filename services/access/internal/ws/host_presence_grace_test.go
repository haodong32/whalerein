package ws

import (
	"testing"
	"time"
)

// TestHostPresenceHonorsStartupAndReconnectGrace proves that HostPresence
// reports (false, false) — unknown rather than offline — during the Access
// startup grace window and during a recently disconnected Host's reconnect
// grace window, and transitions to (false, true) once those windows elapse.
func TestHostPresenceHonorsStartupAndReconnectGrace(t *testing.T) {
	server := newTestServer(t, newAuthFixture())
	registry := server.registry
	base := time.Date(2027, 1, 2, 12, 0, 0, 0, time.UTC)
	clockNow := base
	registry.mu.Lock()
	registry.now = func() time.Time { return clockNow }
	registry.startedAt = base
	registry.mu.Unlock()

	// Within registryStartupGrace: unknown Host is uncertain (false, false), not offline.
	if online, known := server.HostPresence("h-startup"); online || known {
		t.Fatalf("during startup grace: HostPresence = (%v, %v), want (false, false)", online, known)
	}

	// Past registryStartupGrace: never-connected Host is genuinely offline (false, true).
	clockNow = base.Add(registryStartupGrace)
	if online, known := server.HostPresence("h-startup"); online || !known {
		t.Fatalf("after startup grace: HostPresence = (%v, %v), want (false, true)", online, known)
	}

	// Connected Host is online and known (true, true).
	conn := addedHostConn(t, server, "h-blip", 1)
	if online, known := server.HostPresence("h-blip"); !online || !known {
		t.Fatalf("connected Host: HostPresence = (%v, %v), want (true, true)", online, known)
	}

	// Immediately after disconnect (within hostReconnectGraceWindow): uncertain (false, false).
	registry.remove(conn)
	clockNow = clockNow.Add(hostReconnectGraceWindow / 2)
	if online, known := server.HostPresence("h-blip"); online || known {
		t.Fatalf("during reconnect grace: HostPresence = (%v, %v), want (false, false)", online, known)
	}

	// Past hostReconnectGraceWindow: genuinely offline (false, true).
	clockNow = clockNow.Add(hostReconnectGraceWindow)
	if online, known := server.HostPresence("h-blip"); online || !known {
		t.Fatalf("after reconnect grace: HostPresence = (%v, %v), want (false, true)", online, known)
	}
}
