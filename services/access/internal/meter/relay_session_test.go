package meter

import (
	"context"
	"log/slog"
	"path/filepath"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Relay usage and object metering resolve a workspace through the same meter
// seam. A permit-authorized Device on a migrated Host has no local grant row,
// so the store's session fallback is what keeps its bytes attributed.
func TestWorkspaceForDeviceAttributesAMigratedDeviceSession(t *testing.T) {
	ctx := context.Background()
	db, err := store.Open(ctx, filepath.Join(t.TempDir(), "meter.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	now := time.Now().UTC()
	if err := db.AdmitDeviceSession(ctx, store.DeviceSession{
		ID: "session-1", WorkspaceID: "workspace-migrated", RegionID: "region-1",
		DeviceID: "device-1", KeyFingerprint: "fingerprint-1", AuthorityRevision: "authority-1",
		CredentialHash: make([]byte, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}, now); err != nil {
		t.Fatal(err)
	}
	m, err := New(Config{}, db, &fakeReporter{}, diagnostics.NewMetrics(), slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	workspace, err := m.WorkspaceForDevice(ctx, "", "device-1")
	if err != nil || workspace != "workspace-migrated" {
		t.Fatalf("workspace = %q err = %v", workspace, err)
	}
}
