package admission

import (
	"context"
	"database/sql"
	"io"
	"log/slog"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// openAdmissionSQLite opens a raw test connection to the same SQLite database
// the store uses so the test can seed durable authority rows that only the
// external enrollment and Device Session flows create in production.
func openAdmissionSQLite(t *testing.T, db *storetest.DB) *sql.DB {
	t.Helper()
	raw, err := sql.Open("sqlite", "file:"+db.SQLitePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	t.Cleanup(func() { _ = raw.Close() })
	return raw
}

// seedSessionOnlyAdmissionPair writes a ready external enrollment and one
// Device Session with no grants row: the migrated/session-only authority shape
// AdmissionGrantFor resolves through its fallback.
func seedSessionOnlyAdmissionPair(t *testing.T, raw *sql.DB, hostID, deviceID, workspaceID string, expiresAt time.Time, revoked bool, credential byte) {
	t.Helper()
	if _, err := raw.Exec(`INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
		 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES (?1, ?2, '1', 1, X'0102', X'0304', X'0506', ?3, 'enrollment_ready')`,
		hostID, workspaceID, "op-"+hostID); err != nil {
		t.Fatalf("seed enrollment %s: %v", hostID, err)
	}
	revokedValue := 0
	if revoked {
		revokedValue = 1
	}
	credentialHash := make([]byte, 32)
	for i := range credentialHash {
		credentialHash[i] = credential
	}
	if _, err := raw.Exec(`INSERT INTO device_sessions
		(session_id, workspace_id, region_id, device_id, key_fingerprint, authority_revision,
		 credential_hash, revision, expires_at, revoked)
		VALUES (?1, ?2, 'region', ?3, 'fingerprint', 'authority', ?4, 1, ?5, ?6)`,
		"session-"+deviceID, workspaceID, deviceID, credentialHash, expiresAt.UnixMilli(), revokedValue); err != nil {
		t.Fatalf("seed session %s: %v", deviceID, err)
	}
}

func seedGrantAdmissionPair(t *testing.T, raw *sql.DB, hostID, deviceID, workspaceID string) {
	t.Helper()
	if _, err := raw.Exec(`INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, generation, host_signing_public_key,
		 host_pq_public_key, relay_credential_hash, operation_id, state)
		VALUES (?1, ?2, '1', 1, X'0102', X'0304', X'0506', ?3, 'enrollment_ready')`,
		hostID, workspaceID, "op-"+hostID); err != nil {
		t.Fatalf("seed enrollment %s: %v", hostID, err)
	}
	if _, err := raw.Exec(`INSERT INTO devices (device_id) VALUES (?1)`, deviceID); err != nil {
		t.Fatalf("seed device %s: %v", deviceID, err)
	}
	if _, err := raw.Exec(`INSERT INTO grants
		(host_id, device_id, grant_generation, revocation_generation, enrollment_generation)
		VALUES (?1, ?2, 1, 0, 1)`, hostID, deviceID); err != nil {
		t.Fatalf("seed grant %s/%s: %v", hostID, deviceID, err)
	}
}

func newAdmissionForRealStore(t *testing.T, data *store.Store, ttl time.Duration) *Service {
	t.Helper()
	service, err := New(Dependencies{
		Store:  data,
		Config: Config{TTL: ttl},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission.New: %v", err)
	}
	return service
}

// TestWarmLoadsSessionOnlyAdmissionGrants proves startup warm is authoritative
// for migrated/session-only pairs: both an explicit grant and a live session
// fallback must be cached so realtime Check sees them as known and allowed.
func TestWarmLoadsSessionOnlyAdmissionGrants(t *testing.T) {
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	now := time.Now().UTC()
	seedGrantAdmissionPair(t, raw, "host-grant", "dev-grant", "ws-grant")
	seedSessionOnlyAdmissionPair(t, raw, "host-session", "dev-session", "ws-session", now.Add(time.Hour), false, 0x41)

	service := newAdmissionForRealStore(t, data, time.Hour)
	ctx := context.Background()
	if err := service.Warm(ctx); err != nil {
		t.Fatalf("Warm: %v", err)
	}
	if got := service.Counts(); got != 2 {
		t.Fatalf("warmed entries = %d, want 2 (grant + session-only fallback)", got)
	}
	for _, pair := range [][2]string{{"host-grant", "dev-grant"}, {"host-session", "dev-session"}} {
		allowed, known := service.Check(pair[0], pair[1])
		if !allowed || !known {
			t.Fatalf("Check(%s,%s) after Warm = allowed:%v known:%v, want allowed and known", pair[0], pair[1], allowed, known)
		}
	}
}

// TestReconcileHostWarmsSessionOnlyPair proves HostReady/eviction reconciliation
// installs a live session-only grant in the hot cache, while revoked and
// expired sessions are not warmed.
func TestReconcileHostWarmsSessionOnlyPair(t *testing.T) {
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	now := time.Now().UTC()
	seedSessionOnlyAdmissionPair(t, raw, "host-live", "dev-live", "ws-live", now.Add(time.Hour), false, 0x42)
	seedSessionOnlyAdmissionPair(t, raw, "host-revoked", "dev-revoked", "ws-revoked", now.Add(time.Hour), true, 0x43)
	seedSessionOnlyAdmissionPair(t, raw, "host-expired", "dev-expired", "ws-expired", now.Add(-time.Second), false, 0x44)

	service := newAdmissionForRealStore(t, data, time.Hour)
	ctx := context.Background()
	if err := service.ReconcileHost(ctx, "host-live"); err != nil {
		t.Fatalf("ReconcileHost(host-live): %v", err)
	}
	if got := service.Counts(); got != 1 {
		t.Fatalf("entries after reconciling live session-only host = %d, want 1", got)
	}
	if allowed, known := service.Check("host-live", "dev-live"); !allowed || !known {
		t.Fatalf("Check(host-live,dev-live) after ReconcileHost = allowed:%v known:%v, want allowed and known", allowed, known)
	}

	// Revoked and expired sessions are excluded from the authoritative list and
	// must not be installed as warm active entries.
	if err := service.ReconcileHost(ctx, "host-revoked"); err != nil {
		t.Fatalf("ReconcileHost(host-revoked): %v", err)
	}
	if err := service.ReconcileHost(ctx, "host-expired"); err != nil {
		t.Fatalf("ReconcileHost(host-expired): %v", err)
	}
	if got := service.Counts(); got != 1 {
		t.Fatalf("entries after reconciling revoked/expired hosts = %d, want 1", got)
	}
	for _, pair := range [][2]string{{"host-revoked", "dev-revoked"}, {"host-expired", "dev-expired"}} {
		if allowed, err := service.Authorize(ctx, pair[0], pair[1]); err != nil || allowed {
			t.Fatalf("Authorize(%s,%s) = allowed:%v err:%v, want denied without error", pair[0], pair[1], allowed, err)
		}
		if allowed, known := service.Check(pair[0], pair[1]); allowed && known {
			t.Fatalf("Check(%s,%s) allowed an unauthorized session-only pair", pair[0], pair[1])
		}
	}

	// A stale active cache entry for a session-only pair is re-evaluated from
	// durable authority once its TTL expires.
	shortLived := newAdmissionForRealStore(t, data, 20*time.Millisecond)
	if allowed, err := shortLived.Authorize(ctx, "host-live", "dev-live"); err != nil || !allowed {
		t.Fatalf("warm short-lived session-only grant: allowed=%v err=%v", allowed, err)
	}
	time.Sleep(80 * time.Millisecond)
	if allowed, err := shortLived.Authorize(ctx, "host-live", "dev-live"); err != nil || !allowed {
		t.Fatalf("session-only grant after TTL reload: allowed=%v err=%v", allowed, err)
	}
	if _, err := raw.Exec(`UPDATE device_sessions SET revoked = 1 WHERE device_id = 'dev-live'`); err != nil {
		t.Fatalf("revoke session: %v", err)
	}
	time.Sleep(80 * time.Millisecond)
	if allowed, err := shortLived.Authorize(ctx, "host-live", "dev-live"); err != nil || allowed {
		t.Fatalf("revoked session-only grant after TTL reload: allowed=%v err=%v", allowed, err)
	}
}

// TestReconcileReportsListFailure keeps Warm/Reconcile fail-closed when the
// durable list cannot be read.
func TestWarmFailsClosedOnListFailure(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	raw := openAdmissionSQLite(t, db)
	seedSessionOnlyAdmissionPair(t, raw, "host-live", "dev-live", "ws-live", time.Now().UTC().Add(time.Hour), false, 0x45)
	data.Close()
	service := newAdmissionForRealStore(t, data, time.Hour)
	if err := service.Warm(ctx); err == nil {
		t.Fatal("Warm succeeded with an unavailable store")
	}
	if allowed, known := service.Check("host-live", "dev-live"); allowed || known {
		t.Fatalf("Check after failed Warm = allowed:%v known:%v, want denied/unknown", allowed, known)
	}
}
