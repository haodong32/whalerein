package main

import (
	"context"
	"errors"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

// readinessSession reports whether the broker session and its subscriptions are ready.
type readinessSession interface{ Ready() bool }

// readinessPresence reports whether broker presence has been reconciled.
type readinessPresence interface{ Available() bool }

// readinessStorage reports whether temporary ciphertext storage can accept work.
type readinessStorage interface {
	Enabled() bool
	Ready(context.Context) error
}

// addReadinessChecks registers the broker readiness check and, when the operator
// enabled it, the storage check. Database readiness is registered separately
// because it owns the write probe.
func addReadinessChecks(registry *diagnostics.Readiness, session readinessSession, presence readinessPresence, storage readinessStorage) {
	registry.Add("broker", func(context.Context) error {
		if !session.Ready() {
			return errors.New("mqtt session is not ready")
		}
		if !presence.Available() {
			return errors.New("broker presence is not reconciled")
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
