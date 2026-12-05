package relay

import (
	"context"
	"io"
	"log/slog"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/payload"
)

// StorageWorker is the deployment-selected cleanup and reconciliation seam.
// access-http uses the local payload service; s3 uses the relay backend. Both
// expose the same bounded, retryable operations.
type StorageWorker interface {
	Cleanup(context.Context) error
	Recover(context.Context) error
}

type payloadStorageWorker struct{ service *payload.Service }

func (w payloadStorageWorker) Cleanup(ctx context.Context) error {
	_, err := w.service.Cleanup(ctx)
	return err
}

func (w payloadStorageWorker) Recover(ctx context.Context) error { return w.service.Recover(ctx) }

type backendStorageWorker struct{ service *Service }

func (w backendStorageWorker) Cleanup(ctx context.Context) error { return w.service.Cleanup(ctx) }

func (w backendStorageWorker) Recover(ctx context.Context) error { return w.service.Recover(ctx) }

// NewPayloadStorageWorker drives the access-http local payload worker.
func NewPayloadStorageWorker(service *payload.Service) StorageWorker {
	return payloadStorageWorker{service: service}
}

// NewObjectBackendWorker drives the s3 provider adapter's cleanup and pending
// completion reconciliation.
func NewObjectBackendWorker(service *Service) StorageWorker {
	return backendStorageWorker{service: service}
}

// RunObjectStorage drains expired ciphertext and periodically repeats bounded
// reconciliation through the selected worker. Failed cleanup stays charged.
func RunObjectStorage(ctx context.Context, worker StorageWorker, stager *Stager, interval time.Duration, logger *slog.Logger) {
	if worker == nil || stager == nil {
		return
	}
	if interval <= 0 {
		interval = 30 * time.Second
	}
	if logger == nil {
		logger = slog.New(slog.NewTextHandler(io.Discard, nil))
	}
	tick := 0
	run := func() {
		if err := worker.Cleanup(ctx); err != nil && ctx.Err() == nil {
			logger.Warn("object storage cleanup failed", "error", err.Error())
		}
		// A revoked grant or ended session closes admission immediately; this
		// bounded sweep cancels the affected objects best-effort. Release was
		// already fenced by the directory's grant revision check.
		if cancelled, err := stager.SweepRevoked(ctx); err != nil && ctx.Err() == nil {
			logger.Warn("object revocation sweep failed", "error", err.Error())
		} else if cancelled > 0 {
			logger.Info("revoked ciphertext scopes cancelled", "count", cancelled)
		}
		tick++
		if tick%10 != 0 {
			return
		}
		if err := worker.Recover(ctx); err != nil && ctx.Err() == nil {
			logger.Warn("object storage reconciliation failed", "error", err.Error())
		}
	}
	run()
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			run()
		}
	}
}
