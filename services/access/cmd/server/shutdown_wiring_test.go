package main

import (
	"context"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestRunServerWithStoreRunErrCancelsProductionServiceContext pins the actual
// production wiring in server.go, not just a test-injected lifecycle. It runs
// the real startup path, captures the service context/cancel function the
// production process creates, and closes the public listener before Serve
// starts so runServices exits through its runErr path with the outer context
// still live. The shared service context must be canceled by that shutdown; an
// overlay reverting serviceCtx to the outer context or making cancelService a
// no-op leaves it live (or cancels the outer context) and fails this test.
func TestRunServerWithStoreRunErrCancelsProductionServiceContext(t *testing.T) {
	cloud := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/v1/nodes/heartbeat" {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte("{}"))
			return
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer cloud.Close()

	cfg := externalConfig(validKey(t))
	cfg.External.ControlURL = cloud.URL
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Incarnation = "inc-1"
	cfg.External.SessionEnvironment = "fixture"
	cfg.External.SessionAuthorityRevision = "1"
	cfg.External.Sync = config.Default().External.Sync
	cfg.DatabasePath = "fixture"
	cfg.PublicURL = "https://access.example.com"
	cfg.Listen = "127.0.0.1:0"
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Cleanup.Interval = config.Duration(time.Hour)

	path := filepath.Join(t.TempDir(), "access.db")
	type wiring struct {
		serviceCtx context.Context
		cancel     context.CancelFunc
	}
	captured := make(chan wiring, 1)
	ops := startupStoreOps{
		open: func(ctx context.Context, _ string) (*store.Store, error) {
			return store.Open(ctx, path)
		},
		migrate: func(ctx context.Context, db *store.Store) error { return db.MigrateSQLite(ctx) },
		close:   func(db *store.Store) { db.Close() },
		cleanup: func(ctx context.Context, _ cleanupStore, _, _, _ time.Duration, _ *slog.Logger, _ *diagnostics.Metrics) {
			<-ctx.Done()
		},
		wired: func(serviceCtx context.Context, cancelService context.CancelFunc, publicListener net.Listener) {
			captured <- wiring{serviceCtx: serviceCtx, cancel: cancelService}
			if err := publicListener.Close(); err != nil {
				t.Errorf("close public listener: %v", err)
			}
		},
	}

	parentCtx, cancelParent := context.WithCancel(context.Background())
	defer cancelParent()
	result := make(chan error, 1)
	startedAt := time.Now()
	go func() {
		result <- runServerWithStore(parentCtx, cfg, slog.New(slog.NewTextHandler(&syncBuffer{}, nil)), ops)
	}()

	var got wiring
	select {
	case got = <-captured:
	case <-time.After(5 * time.Second):
		t.Fatal("production wiring hook did not run")
	}
	if got.serviceCtx == nil || got.cancel == nil {
		t.Fatalf("production wiring returned nil context/cancel: %+v", got)
	}
	if got.serviceCtx.Done() == nil {
		t.Fatal("production service context is not cancellable")
	}

	select {
	case err := <-result:
		if err == nil || !strings.Contains(err.Error(), "public server") {
			t.Fatalf("runErr path did not report the public server failure: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("runErr shutdown did not finish")
	}
	if elapsed := time.Since(startedAt); elapsed >= 5*time.Second {
		t.Fatalf("runErr shutdown took %s", elapsed)
	}
	if got.serviceCtx.Err() == nil {
		t.Fatal("production service context was not canceled on the runErr path")
	}
	if parentCtx.Err() != nil {
		t.Fatal("runErr shutdown canceled the outer context instead of the shared service context")
	}
}
