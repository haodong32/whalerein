package main

import (
	"context"
	"io"
	"log/slog"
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

// TestRunServerWithStoreReportsAnInvalidSyncBaseURL proves the startup path
// surfaces a sync misconfiguration instead of silently serving without a
// channel. The legacy control client accepts the same relative URL, so the
// failure is attributable to the sync client.
func TestRunServerWithStoreReportsAnInvalidSyncBaseURL(t *testing.T) {
	cfg := config.Default()
	cfg.Mode = "external"
	cfg.External.ControlURL = "not-an-absolute-url"
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Incarnation = "inc-1"
	cfg.DatabasePath = "fixture"
	ops := startupStoreOps{
		open:    func(context.Context, string) (*store.Store, error) { return store.NewWithPool(nil), nil },
		migrate: func(context.Context, *store.Store) error { return nil },
		close:   func(*store.Store) {},
		cleanup: func(context.Context, cleanupStore, time.Duration, time.Duration, time.Duration, *slog.Logger, *diagnostics.Metrics) {
		},
	}
	err := runServerWithStore(context.Background(), cfg, slog.New(slog.NewTextHandler(io.Discard, nil)), ops)
	if err == nil || !strings.Contains(err.Error(), "node sync client") {
		t.Fatalf("startup error = %v", err)
	}
}

// TestRunServerWithStoreStartsTheSyncChannel proves a configured external node
// starts the durable channel alongside the legacy control client and shuts
// both down cleanly. The fake Cloud answers the sync poll with an empty
// response, so the channel exercises its real request and decode path.
func TestRunServerWithStoreStartsTheSyncChannel(t *testing.T) {
	polls := make(chan struct{}, 8)
	cloud := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/v1/nodes/sync" {
			select {
			case polls <- struct{}{}:
			default:
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, "{}")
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
	cfg.External.Meter.Enabled = true
	cfg.External.Sync = config.Default().External.Sync
	cfg.DatabasePath = "fixture"
	cfg.PublicURL = "https://access.example.com"
	cfg.Broker.URL = "tcp://127.0.0.1:1"
	cfg.Listen = "127.0.0.1:0"
	cfg.InternalListen = "127.0.0.1:0"
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Cleanup.Interval = config.Duration(time.Hour)
	cfg.Line.HeartbeatInterval = config.Duration(time.Hour)
	cfg.Line.ReconcileInterval = config.Duration(time.Hour)
	cfg.Presence.CacheTTL = config.Duration(time.Second)

	path := filepath.Join(t.TempDir(), "access.db")
	ops := startupStoreOps{
		open: func(ctx context.Context, _ string) (*store.Store, error) {
			return store.Open(ctx, path)
		},
		migrate: func(ctx context.Context, db *store.Store) error { return db.MigrateSQLite(ctx) },
		close:   func(db *store.Store) { db.Close() },
		cleanup: func(ctx context.Context, _ cleanupStore, _, _, _ time.Duration, _ *slog.Logger, _ *diagnostics.Metrics) {
			<-ctx.Done()
		},
	}
	ctx, cancel := context.WithCancel(context.Background())
	result := make(chan error, 1)
	logs := &syncBuffer{}
	go func() {
		result <- runServerWithStore(ctx, cfg, slog.New(slog.NewTextHandler(logs, nil)), ops)
	}()
	deadline := time.Now().Add(5 * time.Second)
	for !strings.Contains(logs.String(), "access listening") && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if !strings.Contains(logs.String(), "access listening") {
		cancel()
		t.Fatalf("server did not start: %s", logs.String())
	}
	select {
	case <-polls:
	case <-time.After(5 * time.Second):
		cancel()
		t.Fatalf("sync channel did not poll Cloud: %s", logs.String())
	}
	cancel()
	select {
	case err := <-result:
		if err != nil {
			t.Fatalf("shutdown: %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("server did not stop")
	}
}
