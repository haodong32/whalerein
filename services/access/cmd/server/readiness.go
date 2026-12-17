package main

import (
	"context"
	"errors"
	"sync/atomic"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

// readinessTransport reports whether the in-process WebSocket transport is ready.
type readinessTransport interface{ Ready() bool }

// readinessStorage reports whether temporary ciphertext storage can accept work.
type readinessStorage interface {
	Enabled() bool
	Ready(context.Context) error
}

// addReadinessChecks registers the transport readiness check and, when the
// operator enabled it, the storage check. Database readiness is registered
// separately because it owns the write probe.
func addReadinessChecks(registry *diagnostics.Readiness, transport readinessTransport, storage readinessStorage) {
	registry.Add("transport", func(context.Context) error {
		if !transport.Ready() {
			return errors.New("transport is not ready")
		}
		return nil
	})
	if storage != nil && storage.Enabled() {
		registry.Add("storage", storage.Ready)
	}
}

// wsTransportReadiness reports whether the WebSocket transport can serve.
//
// The default deployment mounts the WebSocket handler on the public HTTPS
// server, so a /readyz request already proves that server is serving. A
// dedicated ws.listen starts in a background goroutine after the public
// listener opens; it is ready only while that serve loop is live.
type wsTransportReadiness struct {
	mounted bool
	serving atomic.Bool
}

func (w *wsTransportReadiness) Ready() bool {
	return w != nil && (w.mounted || w.serving.Load())
}

func (w *wsTransportReadiness) setServing(serving bool) {
	if w != nil {
		w.serving.Store(serving)
	}
}

// addRevocationReadiness registers the external-mode revocation freshness
// gate. A node that cannot prove its cursor current refuses new managed
// sessions, so /readyz must fail until a sync records a fresh timestamp. The
// check is not registered in Standalone mode, which has no revocation channel.
func addRevocationReadiness(registry *diagnostics.Readiness, fresh func(time.Time) bool, now func() time.Time) {
	registry.Add("revocation", func(context.Context) error {
		if fresh == nil || now == nil || !fresh(now()) {
			return errors.New("revocation cursor is not fresh")
		}
		return nil
	})
}

// httpTimeouts keeps the listener bounds at least as large as the configured
// payload transfer timeout plus a small grace when storage is enabled, without
// changing the behavior of any other route.
func httpTimeouts(read, write time.Duration, storageEnabled bool, upload, storageRead time.Duration) (time.Duration, time.Duration) {
	if !storageEnabled {
		return read, write
	}
	if bounded := upload + 5*time.Second; bounded > read {
		read = bounded
	}
	if bounded := storageRead + 5*time.Second; bounded > write {
		write = bounded
	}
	return read, write
}
