package blocks

import (
	"context"
	"log/slog"
	"path/filepath"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// migratedSessionStore opens a node-local store containing one permit-
// authorized Device session and one active relay block. It has no local grant
// row for the Device, which is exactly the migrated-Host state.
func migratedSessionStore(t *testing.T) *store.Store {
	t.Helper()
	ctx := context.Background()
	db, err := store.Open(ctx, filepath.Join(t.TempDir(), "blocks.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	now := time.Now().UTC()
	digest := make([]byte, 32)
	if err := db.AdmitDeviceSession(ctx, store.DeviceSession{
		ID: "session-1", WorkspaceID: "workspace-migrated", RegionID: "region-1",
		DeviceID: "device-1", KeyFingerprint: "fingerprint-1", AuthorityRevision: "authority-1",
		CredentialHash: digest, Revision: 1, ExpiresAt: now.Add(time.Hour),
	}, now); err != nil {
		t.Fatal(err)
	}
	if _, err := db.ApplyWorkspaceBlock(ctx, store.WorkspaceBlock{
		WorkspaceID: "workspace-migrated", Meter: meter.RelayMeter, Blocked: true,
		Reason: "quota_exhausted", Until: now.Add(time.Hour), Revision: 1, UpdatedAt: now,
	}); err != nil {
		t.Fatal(err)
	}
	return db
}

// A permit-authorized Device on a migrated Host must hit the relay block even
// though no local grant row exists.
func TestEnforcerRelayBlockUsesAMigratedDeviceSession(t *testing.T) {
	ctx := context.Background()
	db := migratedSessionStore(t)
	gate := &fakeBlockGate{}
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: time.Hour}, db, gate, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	until, blocked, err := enforcer.RelayBlock(ctx, "device-1", "")
	if err != nil || !blocked || !until.After(time.Now()) {
		t.Fatalf("relay block = %v, %v, %v", until, blocked, err)
	}
	// The same fallback feeds the blocked-principal kick set.
	if err := enforcer.Reconcile(ctx); err != nil {
		t.Fatal(err)
	}
	snapshot := gate.last()
	if _, ok := snapshot.devices["device-1"]; !ok {
		t.Fatalf("migrated session device was not blocked: %+v", snapshot.devices)
	}
	if _, ok := snapshot.devices["host-migrated"]; ok {
		t.Fatalf("a Host must never be blocked: %+v", snapshot.devices)
	}
}
