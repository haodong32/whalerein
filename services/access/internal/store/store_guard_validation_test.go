package store_test

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A removal operation id names exactly one target. When a local removal already
// bound it to another Host, the foreign tombstone must be refused instead of
// leaving one operation id pointing at two Hosts.
func TestRecordForeignHostRemovalRejectsDivergedLocalOperation(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	const host, workspace = "host-local-removal", "workspace"

	enrollCloudHost(t, s, workspace, host, "1", "op-local-removal", now)
	if _, err := s.DisableEnrollmentWithTarget(ctx, host, "rm-op-shared", nil, now); err != nil {
		t.Fatalf("local removal: %v", err)
	}
	// Missing identities are a documented no-op for the tombstone writer.
	if err := s.RecordForeignHostRemoval(ctx, "", "rm-op-shared", nil, now); err != nil {
		t.Fatalf("empty host removal = %v, want nil", err)
	}
	if err := s.RecordForeignHostRemoval(ctx, "host-foreign-removal", "rm-op-shared", nil, now); !errors.Is(err, store.ErrTargetMismatch) {
		t.Fatalf("diverged removal = %v, want ErrTargetMismatch", err)
	}
}

// Clearing a Device key fence without its workspace, Host and Device scope, or
// without a replacement generation, would erase another workspace's protection.
func TestClearCloudDeviceRevocationValidatesScope(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()

	if err := s.ClearCloudDeviceRevocation(ctx, "", "host", "device", 1); err == nil {
		t.Fatal("clear without a workspace was accepted")
	}
	if err := s.ClearCloudDeviceRevocation(ctx, "workspace", "host", "device", 0); err == nil {
		t.Fatal("clear without a replacement key generation was accepted")
	}
}

// The retention sweep fills in the current clock when the caller omits it, so a
// zero timestamp prunes instead of comparing every row against year zero.
func TestDeleteExpiredAttachmentFencesDefaultsTheCutoffClock(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()

	deleted, err := s.DeleteExpiredAttachmentFences(ctx, time.Now().UTC().Add(-time.Hour), time.Time{})
	if err != nil || deleted != 0 {
		t.Fatalf("expired fence sweep = deleted=%d err=%v, want 0 nil", deleted, err)
	}
}
