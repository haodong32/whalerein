package main

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestRunServerRejectsHTTPRootDirChangeWithRetainedObjects exercises the
// operator journey end to end: an access-http node with a reserved ciphertext
// object refuses to start on a different storage.root_dir instead of silently
// adopting the new root and orphaning the object. Restarting on the same root
// keeps working, and a drained node may move the root.
func TestRunServerRejectsHTTPRootDirChangeWithRetainedObjects(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	rootA := filepath.Join(t.TempDir(), "payloads-a")
	rootB := filepath.Join(t.TempDir(), "payloads-b")
	cfg := config.Default()
	cfg.Listen = "127.0.0.1:0"
	cfg.AdminListen = "127.0.0.1:0"
	cfg.WS.Listen = "not-an-address"
	cfg.Storage.Backend = config.StorageBackendAccessHTTP
	cfg.Storage.Enabled = true
	cfg.Storage.RootDir = rootA
	cfg.DatabasePath = filepath.Join(t.TempDir(), "access.db")

	// First start adopts rootA, then stops at the deliberately invalid WS
	// listener so the test can inspect the durable binding.
	if err := runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "listen ws") {
		t.Fatalf("first startup = %v, want listen ws failure after binding", err)
	}
	db, err := store.Open(context.Background(), cfg.DatabasePath)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	binding, err := db.ObjectTransport(context.Background())
	if err != nil || !binding.Found || binding.Backend != store.ObjectBackendHTTP || binding.Destination != rootA {
		t.Fatalf("binding after first startup = %#v, err=%v", binding, err)
	}

	ctx := context.Background()
	const object = "0123456789abcdef0123456789abcdef"
	outcome, err := db.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: object, NodeID: "access", OwnerID: "access", HostID: "host-1",
		Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 16, ReservedBytes: 16,
		Digest: make([]byte, 32), ExpiresAt: time.Now().Add(time.Hour),
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	})
	if err != nil || outcome.Reason != "" {
		t.Fatalf("retained access-http object = %#v, err=%v", outcome, err)
	}

	// A restart on the same root still reaches the WS listener.
	if err := runServerWithStore(ctx, cfg, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "listen ws") {
		t.Fatalf("same-root restart = %v, want listen ws failure after binding", err)
	}
	// Moving root_dir while the object is retained must fail startup at the
	// storage binding, before any listener or recovery runs.
	changed := cfg
	changed.Storage.RootDir = rootB
	if err := runServerWithStore(ctx, changed, logger, defaultStartupStoreOps()); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("restart with changed HTTP root_dir = %v, want ErrObjectBackendMismatch", err)
	}
	if binding, err := db.ObjectTransport(ctx); err != nil || binding.Destination != rootA {
		t.Fatalf("binding after refused root change = %#v, err=%v", binding, err)
	}

	// Expiry alone keeps the binding fenced while cleanup is pending.
	if _, err := db.ExpirePayloads(ctx, store.PayloadCleanupScope{
		Backend: store.ObjectBackendHTTP, OwnerID: "access",
	}, time.Now().Add(2*time.Hour), 10); err != nil {
		t.Fatalf("expire: %v", err)
	}
	if err := runServerWithStore(ctx, changed, logger, defaultStartupStoreOps()); !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("restart with changed root while cleanup pending = %v, want ErrObjectBackendMismatch", err)
	}
	// Draining the object allows the operator to move the root.
	if deleted, err := db.MarkPayloadDeleted(ctx, object, time.Now().Add(2*time.Hour)); err != nil || !deleted {
		t.Fatalf("mark deleted = %v, err=%v", deleted, err)
	}
	if err := runServerWithStore(ctx, changed, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "listen ws") {
		t.Fatalf("drained root change = %v, want listen ws failure after binding", err)
	}
	if binding, err := db.ObjectTransport(ctx); err != nil || binding.Destination != rootB {
		t.Fatalf("binding after drained root change = %#v, err=%v", binding, err)
	}
}
