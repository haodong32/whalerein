package main

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

type transportReady bool

func (r transportReady) Ready() bool { return bool(r) }

type storage struct {
	enabled bool
	err     error
}

func (s storage) Enabled() bool               { return s.enabled }
func (s storage) Ready(context.Context) error { return s.err }

func TestAddChecksReportsTransportAndStorage(t *testing.T) {
	registry := diagnostics.NewReadiness()
	addReadinessChecks(registry, transportReady(true), storage{})
	if failures := registry.Check(context.Background()); len(failures) != 0 {
		t.Fatalf("ready checks: %v", failures)
	}
	registry = diagnostics.NewReadiness()
	addReadinessChecks(registry, transportReady(false), storage{})
	if failures := registry.Check(context.Background()); len(failures) == 0 {
		t.Fatal("unready transport accepted")
	}
	registry = diagnostics.NewReadiness()
	addReadinessChecks(registry, transportReady(true), storage{enabled: true, err: context.DeadlineExceeded})
	if failures := registry.Check(context.Background()); len(failures) == 0 {
		t.Fatal("unready storage accepted")
	}
	// A nil storage seam never registers the check.
	registry = diagnostics.NewReadiness()
	addReadinessChecks(registry, transportReady(true), nil)
	if failures := registry.Check(context.Background()); len(failures) != 0 {
		t.Fatalf("nil storage: %v", failures)
	}
}

func TestHTTPTimeoutsBoundsStorageTransfer(t *testing.T) {
	read, write := time.Second, time.Second
	if gotRead, gotWrite := httpTimeouts(read, write, false, time.Hour, time.Hour); gotRead != read || gotWrite != write {
		t.Fatalf("disabled storage changed timeouts: %v %v", gotRead, gotWrite)
	}
	if gotRead, gotWrite := httpTimeouts(read, write, true, 2*time.Second, 3*time.Second); gotRead != 7*time.Second || gotWrite != 8*time.Second {
		t.Fatalf("bounded timeouts: %v %v", gotRead, gotWrite)
	}
	if gotRead, gotWrite := httpTimeouts(10*time.Second, 10*time.Second, true, time.Second, time.Second); gotRead != 10*time.Second || gotWrite != 10*time.Second {
		t.Fatalf("larger configured timeouts were lowered: %v %v", gotRead, gotWrite)
	}
}

// The external-mode revocation freshness gate must be visible to /readyz: a
// cold or stale cursor is not ready even though the process and database are
// healthy, because every new managed session would be refused.
func TestRevocationReadinessRequiresFreshCursor(t *testing.T) {
	now := time.Date(2026, 3, 4, 5, 6, 7, 0, time.UTC)
	registry := diagnostics.NewReadiness()
	addRevocationReadiness(registry,
		func(at time.Time) bool { return at.Equal(now) },
		func() time.Time { return now })
	if failures := registry.Check(context.Background()); len(failures) != 0 {
		t.Fatalf("fresh revocation cursor reported unready: %v", failures)
	}
	registry = diagnostics.NewReadiness()
	addRevocationReadiness(registry, func(time.Time) bool { return false }, func() time.Time { return now })
	if failures := registry.Check(context.Background()); failures["revocation"] == "" {
		t.Fatalf("stale revocation cursor reported ready: %v", failures)
	}
	registry = diagnostics.NewReadiness()
	addRevocationReadiness(registry, nil, nil)
	if failures := registry.Check(context.Background()); failures["revocation"] == "" {
		t.Fatalf("unconfigured revocation freshness reported ready: %v", failures)
	}
}

// The default deployment mounts the WS handler on the public HTTPS server, so
// serving /readyz already proves that server is up. A dedicated ws.listen
// starts in a background goroutine and must not report transport ready before
// that serve loop is live (or after it exits).
func TestWSTransportReadinessTracksMountedAndDedicatedTransport(t *testing.T) {
	mounted := &wsTransportReadiness{mounted: true}
	if !mounted.Ready() {
		t.Fatal("mounted WebSocket transport reported unready")
	}
	dedicated := &wsTransportReadiness{}
	if dedicated.Ready() {
		t.Fatal("dedicated WebSocket listener reported ready before serving")
	}
	registry := diagnostics.NewReadiness()
	addReadinessChecks(registry, dedicated, nil)
	if failures := registry.Check(context.Background()); failures["transport"] == "" {
		t.Fatalf("unstarted dedicated listener reported ready: %v", failures)
	}
	dedicated.setServing(true)
	if !dedicated.Ready() {
		t.Fatal("serving dedicated WebSocket listener reported unready")
	}
	if failures := registry.Check(context.Background()); len(failures) != 0 {
		t.Fatalf("ready transport reported failures: %v", failures)
	}
	dedicated.setServing(false)
	if dedicated.Ready() {
		t.Fatal("stopped dedicated WebSocket listener remained ready")
	}
}
