package main

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// An external-mode node whose revocation cursor cannot be refreshed refuses
// new managed sessions, so it must not advertise readiness. Once a sync proves
// the cursor current, /readyz recovers without a restart.
func TestExternalReadinessFailsUntilRevocationCursorIsFresh(t *testing.T) {
	var stale atomic.Bool
	stale.Store(true)
	cloud := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/api/v1/nodes/heartbeat":
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, "{}")
		case "/api/v1/nodes/revocations":
			if stale.Load() {
				http.Error(w, "control unavailable", http.StatusServiceUnavailable)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"entries":[],"next":0,"compactedThrough":0}`)
		default:
			w.WriteHeader(http.StatusNoContent)
		}
	}))
	defer cloud.Close()

	port := freePort(t)
	cfg := externalConfig(validKey(t))
	cfg.Listen = fmt.Sprintf("127.0.0.1:%d", port)
	cfg.PublicURL = fmt.Sprintf("https://127.0.0.1:%d", port)
	cfg.External.ControlURL = cloud.URL
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Incarnation = "inc-1"
	cfg.External.RequireDeviceSession = true
	cfg.External.SessionEnvironment = "fixture"
	cfg.External.SessionAuthorityRevision = "1"
	cfg.External.Sync = config.Default().External.Sync
	cfg.DatabasePath = "fixture"
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Cleanup.Interval = config.Duration(time.Hour)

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
	defer cancel()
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
	base := fmt.Sprintf("http://127.0.0.1:%d", port)

	// Cold/stale node: the revocation gate refuses all new managed sessions, so
	// readiness must report the failing gate instead of 200.
	if err := waitFor(t, 5*time.Second, func() bool {
		response, err := http.Get(base + "/readyz")
		if err != nil {
			return false
		}
		defer response.Body.Close()
		body, _ := io.ReadAll(response.Body)
		return response.StatusCode == http.StatusServiceUnavailable &&
			strings.Contains(string(body), `"revocation"`)
	}); err != nil {
		cancel()
		t.Fatalf("stale revocation cursor was not reported by /readyz: %v logs=%s", err, logs.String())
	}

	// Once the control plane answers, the periodic pull proves the cursor
	// current and readiness recovers.
	stale.Store(false)
	if err := waitFor(t, 12*time.Second, func() bool {
		response, err := http.Get(base + "/readyz")
		if err != nil {
			return false
		}
		defer response.Body.Close()
		return response.StatusCode == http.StatusOK
	}); err != nil {
		cancel()
		t.Fatalf("fresh revocation cursor did not restore readiness: %v logs=%s", err, logs.String())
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
