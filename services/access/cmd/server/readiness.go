package main

import (
	"context"
	"errors"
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
