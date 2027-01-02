package admission

import (
	"context"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestReconcileHostEvictsStaleCacheEntriesAbsentFromAuthority proves that a
// Host-scoped reconciliation fails closed for cached keys the authoritative
// list no longer returns: a revoked or expired session-only pair must be
// evicted instead of surviving on the warm cache until its TTL. An unrelated
// Host stays warm, and an active row re-appearing on a later reconcile is
// installed again.
func TestReconcileHostEvictsStaleCacheEntriesAbsentFromAuthority(t *testing.T) {
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	ctx := context.Background()
	now := time.Now().UTC()
	seedSessionOnlyAdmissionPair(t, raw, "host-live", "dev-live", "ws-live", now.Add(time.Hour), false, 0x41)
	seedSessionOnlyAdmissionPair(t, raw, "host-expire", "dev-expire", "ws-expire", now.Add(time.Hour), false, 0x43)
	seedSessionOnlyAdmissionPair(t, raw, "host-other", "dev-other", "ws-other", now.Add(time.Hour), false, 0x42)

	service := newAdmissionForRealStore(t, data, time.Hour)
	for _, host := range []string{"host-live", "host-expire", "host-other"} {
		if err := service.ReconcileHost(ctx, host); err != nil {
			t.Fatalf("initial ReconcileHost(%s): %v", host, err)
		}
	}
	for _, pair := range [][2]string{
		{"host-live", "dev-live"},
		{"host-expire", "dev-expire"},
		{"host-other", "dev-other"},
	} {
		if allowed, err := service.Authorize(ctx, pair[0], pair[1]); err != nil || !allowed {
			t.Fatalf("precondition Authorize(%s,%s) = %v, %v; want true", pair[0], pair[1], allowed, err)
		}
	}
	if got := service.Counts(); got != 3 {
		t.Fatalf("warm entries = %d, want 3", got)
	}

	// Revoke one managed session and expire another. Neither leaves a row in
	// the authoritative Host grant list, while both remain warm in the cache.
	if err := data.RevokeDeviceSession(ctx, "session-dev-live", 2); err != nil {
		t.Fatalf("revoke session: %v", err)
	}
	if _, err := raw.Exec(`UPDATE device_sessions SET expires_at=?1 WHERE session_id=?2`,
		now.Add(-time.Second).UnixMilli(), "session-dev-expire"); err != nil {
		t.Fatalf("expire session: %v", err)
	}
	// Give the wall-clock expiry check margin past the seeded second.
	time.Sleep(5 * time.Millisecond)

	stale := []struct {
		host, device string
	}{
		{"host-live", "dev-live"},
		{"host-expire", "dev-expire"},
	}
	for _, pair := range stale {
		if err := service.ReconcileHost(ctx, pair.host); err != nil {
			t.Fatalf("ReconcileHost(%s) after authority ended: %v", pair.host, err)
		}
	}
	// The evicted entries no longer consume cache capacity.
	if got := service.Counts(); got != 1 {
		t.Fatalf("warm entries after eviction = %d, want 1 (only host-other)", got)
	}
	for _, pair := range stale {
		if allowed, err := service.Authorize(ctx, pair.host, pair.device); err != nil || allowed {
			t.Fatalf("stale warm entry survived ReconcileHost(%s): Authorize(%s,%s) = %v, %v; want false", pair.host, pair.host, pair.device, allowed, err)
		}
		// Absent authority is a cache miss, so Check may report unknown while
		// it starts an authoritative background load; it must never allow.
		if allowed, _ := service.Check(pair.host, pair.device); allowed {
			t.Fatalf("stale warm entry survived ReconcileHost(%s): Check allowed", pair.host)
		}
	}
	// The unrelated Host's warm entry is untouched.
	if allowed, err := service.Authorize(ctx, "host-other", "dev-other"); err != nil || !allowed {
		t.Fatalf("unrelated Host after sibling reconciliation = %v, %v; want allowed", allowed, err)
	}

	// Recovery via a renewed authority row on the next reconcile.
	if _, err := raw.Exec(`UPDATE device_sessions SET expires_at=?1 WHERE session_id=?2`,
		now.Add(time.Hour).UnixMilli(), "session-dev-expire"); err != nil {
		t.Fatalf("restore session expiry: %v", err)
	}
	if err := service.ReconcileHost(ctx, "host-expire"); err != nil {
		t.Fatalf("ReconcileHost(host-expire) after recovery: %v", err)
	}
	if allowed, err := service.Authorize(ctx, "host-expire", "dev-expire"); err != nil || !allowed {
		t.Fatalf("recovered session-only pair = %v, %v; want allowed", allowed, err)
	}
	// Background loads started by the Check calls above must not leave inactive
	// entries behind; eventually only the two live entries remain warm.
	deadline := time.Now().Add(2 * time.Second)
	for {
		if got := service.Counts(); got == 2 {
			break
		} else if time.Now().After(deadline) {
			t.Fatalf("warm entries after recovery = %d, want 2 (inactive lookups must not stay cached)", got)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// TestReconcileHostStaleEntrySurvivesTTLButNotReconcile pins the failing
// production condition: with a long TTL the cached session-only authorization
// is still true after the durable session was revoked, until ReconcileHost
// fails closed on the absent key.
func TestReconcileHostStaleEntrySurvivesTTLButNotReconcile(t *testing.T) {
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	ctx := context.Background()
	now := time.Now().UTC()
	seedSessionOnlyAdmissionPair(t, raw, "host-long", "dev-long", "ws-long", now.Add(time.Hour), false, 0x45)
	service := newAdmissionForRealStore(t, data, time.Hour)
	if err := service.ReconcileHost(ctx, "host-long"); err != nil {
		t.Fatalf("initial ReconcileHost: %v", err)
	}
	if allowed, err := service.Authorize(ctx, "host-long", "dev-long"); err != nil || !allowed {
		t.Fatalf("warm Authorize = %v, %v; want true", allowed, err)
	}
	// Revoke the durable session directly, as Cloud per-session revocation or
	// an expiry sweep would.
	if _, err := raw.Exec(`UPDATE device_sessions SET revoked=1 WHERE session_id='session-dev-long'`); err != nil {
		t.Fatalf("revoke durable session: %v", err)
	}
	// A warm cache hit still trusts the entry (no database read on hit).
	if allowed, err := service.Authorize(ctx, "host-long", "dev-long"); err != nil || !allowed {
		t.Fatalf("warm cache after durable revoke = %v, %v; expected the stale cache hit this test targets", allowed, err)
	}
	if err := service.ReconcileHost(ctx, "host-long"); err != nil {
		t.Fatalf("ReconcileHost after durable revoke: %v", err)
	}
	if allowed, err := service.Authorize(ctx, "host-long", "dev-long"); err != nil || allowed {
		t.Fatalf("ReconcileHost did not evict stale warm entry: Authorize = %v, %v; want false", allowed, err)
	}
	// A later full reconcile must keep it denied too (no active row to warm).
	if err := service.Reconcile(ctx); err != nil {
		t.Fatalf("full Reconcile: %v", err)
	}
	if allowed, err := service.Authorize(ctx, "host-long", "dev-long"); err != nil || allowed {
		t.Fatalf("full Reconcile reopened revoked session-only pair: %v, %v", allowed, err)
	}
}

// blockingHostReconcileStore pauses ReconcileHost after its authoritative
// ListHostGrants read so a concurrent pairing Allow can install a new active
// grant before the reconcile applies its pre-commit snapshot.
type blockingHostReconcileStore struct {
	*store.Store
	host string
	read chan struct{}
	gate chan struct{}
	once sync.Once
}

func (s *blockingHostReconcileStore) ListHostGrants(ctx context.Context, hostID string) ([]store.AdmissionGrant, error) {
	items, err := s.Store.ListHostGrants(ctx, hostID)
	if err == nil && hostID == s.host {
		s.once.Do(func() { close(s.read); <-s.gate })
	}
	return items, err
}

// TestReconcileHostAbsentScanDoesNotDenyConcurrentAllow proves an Allow that
// commits while ReconcileHost holds a pre-commit authority snapshot is not
// revoked by the absent-key scan. The stale snapshot may only invalidate the
// cache entry; the next Authorize reloads the committed active grant.
func TestReconcileHostAbsentScanDoesNotDenyConcurrentAllow(t *testing.T) {
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	ctx := context.Background()
	now := time.Now().UTC()
	const hostID, deviceID, workspace = "host-race", "dev-race", "ws-race"
	// Ready enrollment (plus a revoked session, so Warm has no active entry).
	seedSessionOnlyAdmissionPair(t, raw, hostID, deviceID, workspace, now.Add(time.Hour), true, 0x47)
	wrapped := &blockingHostReconcileStore{Store: data, host: hostID, read: make(chan struct{}), gate: make(chan struct{})}
	service, err := New(Dependencies{
		Store: wrapped, Config: Config{TTL: time.Hour},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission.New: %v", err)
	}
	if err := service.Warm(ctx); err != nil {
		t.Fatalf("Warm: %v", err)
	}
	done := make(chan error, 1)
	go func() { done <- service.ReconcileHost(ctx, hostID) }()
	select {
	case <-wrapped.read:
	case <-time.After(5 * time.Second):
		t.Fatal("ReconcileHost did not read authority")
	}
	// Pairing commit completes and Allow installs the active grant while the
	// reconcile still holds its pre-commit (empty) snapshot.
	if _, err := raw.Exec(`INSERT INTO devices (device_id, public_key_fingerprint) VALUES (?1, 'fingerprint')`, deviceID); err != nil {
		t.Fatalf("seed devices row: %v", err)
	}
	if _, err := raw.Exec(`INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 1, 0, 1)`, hostID, deviceID); err != nil {
		t.Fatalf("seed repair grant: %v", err)
	}
	if err := service.Allow(ctx, hostID, deviceID); err != nil {
		t.Fatalf("Allow after commit: %v", err)
	}
	close(wrapped.gate)
	if err := <-done; err != nil {
		t.Fatalf("ReconcileHost: %v", err)
	}
	allowed, err := service.Authorize(ctx, hostID, deviceID)
	if err != nil || !allowed {
		t.Fatalf("stale absent scan denied a grant Allow committed concurrently: Authorize=%v, %v; Denied=%v", allowed, err, service.Denied(hostID, deviceID))
	}
	if service.Denied(hostID, deviceID) {
		t.Fatal("stale absent scan installed a persistent denial for a concurrently allowed grant")
	}
	fresh := newAdmissionForRealStore(t, data, time.Hour)
	if freshAllowed, err := fresh.Authorize(ctx, hostID, deviceID); err != nil || !freshAllowed {
		t.Fatalf("control fresh Authorize = %v, %v; want true", freshAllowed, err)
	}
}
