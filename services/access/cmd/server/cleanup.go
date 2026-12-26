package main

import (
	"context"
	"log/slog"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type cleanupStore interface {
	ClearExpiredBodies(context.Context, time.Time) (int64, error)
	DeleteExpiredPairingTokens(context.Context, time.Time) (int64, error)
	DeleteExpiredStandaloneEnrollmentTokens(context.Context, time.Time) (int64, error)
	DeleteExpiredQueries(context.Context, time.Time) (int64, error)
	DeleteExpiredAttachmentFences(context.Context, time.Time, time.Time) (int64, error)
}

// maxCleanupRounds bounds one operation's catch-up work in a single tick, so a
// shutdown cannot be delayed indefinitely by a very large backlog.
const maxCleanupRounds = 100

// cleanupTask names one bounded retention statement and its operator-facing
// log lines.
type cleanupTask struct {
	operation string
	success   string
	failure   string
	// cutoff computes the retention boundary from the pass start time.
	cutoff func(time.Time) time.Time
	run    func(context.Context, time.Time, time.Time) (int64, error)
}

// runCleanup applies one pass immediately so a restart can resume retention work
// without waiting for the first interval. Each pass shares one cutoff time.
func runCleanup(ctx context.Context, db cleanupStore, interval, retention, fenceRetention time.Duration, logger *slog.Logger, metrics *diagnostics.Metrics) {
	if interval <= 0 {
		interval = time.Minute
	}
	if retention <= 0 {
		retention = 24 * time.Hour
	}
	if fenceRetention <= 0 {
		// Must stay longer than the default 24h object retention so cleanup
		// never drops a fence that still rejects a live object.
		fenceRetention = store.DefaultAttachmentFenceRetention
	}
	tasks := []cleanupTask{
		{operation: "bodies", success: "expired request bodies cleared", failure: "expired request body cleanup failed",
			cutoff: func(now time.Time) time.Time { return now },
			run: func(ctx context.Context, cutoff, _ time.Time) (int64, error) {
				return db.ClearExpiredBodies(ctx, cutoff)
			}},
		{operation: "tokens", success: "expired pairing tokens deleted", failure: "pairing token cleanup failed",
			cutoff: func(now time.Time) time.Time { return now.Add(-retention) },
			run: func(ctx context.Context, cutoff, _ time.Time) (int64, error) {
				return db.DeleteExpiredPairingTokens(ctx, cutoff)
			}},
		{operation: "enrollment_tokens", success: "expired standalone enrollment tokens deleted", failure: "standalone enrollment token cleanup failed",
			cutoff: func(now time.Time) time.Time { return now.Add(-retention) },
			run: func(ctx context.Context, cutoff, _ time.Time) (int64, error) {
				return db.DeleteExpiredStandaloneEnrollmentTokens(ctx, cutoff)
			}},
		// Read-only request identities have a finite window. Control identities
		// are never part of this sweep, even when their payloads have expired.
		{operation: "queries", success: "expired query records deleted", failure: "query record cleanup failed",
			cutoff: func(now time.Time) time.Time { return now.Add(-24 * time.Hour) },
			run: func(ctx context.Context, cutoff, _ time.Time) (int64, error) {
				return db.DeleteExpiredQueries(ctx, cutoff)
			}},
		// Fence rows are safe to prune only after every object they could
		// reject has expired. The configuration enforces fence_retention >
		// storage.retention; this is the same bounded drain as payloads.
		{operation: "fences", success: "expired attachment fences deleted", failure: "attachment fence cleanup failed",
			cutoff: func(now time.Time) time.Time { return now.Add(-fenceRetention) },
			run:    db.DeleteExpiredAttachmentFences},
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	cleanup := func() {
		now := time.Now().UTC()
		for _, task := range tasks {
			drainCleanupTask(ctx, task, now, logger, metrics)
		}
	}
	// The first pass runs immediately: after a long pause (a restart or a
	// suspended worker) the backlog is drained without waiting one interval.
	cleanup()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			cleanup()
		}
	}
}

// drainCleanupTask repeats one bounded statement until it returns fewer rows
// than the batch bound. A full batch is the backlog signal: it is counted and
// logged so an alert can fire even though the work keeps making progress.
func drainCleanupTask(ctx context.Context, task cleanupTask, now time.Time, logger *slog.Logger, metrics *diagnostics.Metrics) {
	cutoff := task.cutoff(now)
	for round := 0; round < maxCleanupRounds; round++ {
		count, err := task.run(ctx, cutoff, now)
		if err != nil {
			logger.Warn(task.failure, "error", err.Error())
			return
		}
		metrics.CleanupBatch(task.operation, int(count))
		if count > 0 {
			logger.Info(task.success, "count", count, "operation", task.operation)
		}
		if count < store.CleanupBatchSize {
			metrics.CleanupCompleted(task.operation)
			return
		}
		metrics.CleanupBacklog()
		logger.Warn("retention cleanup batch reached its bound; more work remains", "operation", task.operation)
		if ctx.Err() != nil {
			return
		}
	}
	logger.Warn("retention cleanup stopped after the per-tick round limit", "operation", task.operation)
}
