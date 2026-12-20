// Package objectcleanup runs the shared ciphertext attachment lifecycle: expire
// elapsed objects, claim expired rows for one backend, delete their bytes
// through a backend hook, release the charge exactly once, and prune bounded
// tombstones. Both attachment transports (node-local files and object storage)
// use this pass, so quota, lease and tombstone semantics cannot drift apart.
package objectcleanup

import (
	"context"
	"errors"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// staleReaderLease bounds how long a reader lease may survive without a release.
// Downloads are bounded by object expiry and connection life; this only clears
// leases left by a crashed process.
const staleReaderLease = 6 * time.Hour

// Result is one cleanup pass summary. It carries aggregate counts only; object
// identities never appear here.
type Result struct {
	Expired        int
	Deleted        int
	Failed         int
	ReclaimedBytes int64
	Tombstones     int64
}

// Steps are the bounded, already-scoped store operations and the backend hook
// one pass uses. Expire and Claim are required; once rows are claimed, Delete is
// required too (a missing hook is a failure, never a charge release). Other nil
// hooks are skipped instead of failing the pass.
type Steps struct {
	// Batch bounds every statement in the pass.
	Batch int
	// Lease bounds a crashed cleanup worker holding a claimed row.
	Lease time.Duration
	// Retention is how long a released row stays as an idempotent tombstone.
	Retention time.Duration

	// Now overrides the wall clock in tests.
	Now func() time.Time

	// Expire moves one bounded batch of elapsed rows to expired.
	Expire func(ctx context.Context, now time.Time, limit int) ([]store.PayloadObject, error)
	// Claim leases one bounded batch of expired rows with no active reader.
	Claim func(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.PayloadObject, error)
	// Delete removes the backend copy of one claimed object. A nil error is the
	// only state in which the charge may be released.
	Delete func(ctx context.Context, object store.PayloadObject) error
	// MarkFailure keeps an object charged and schedules a bounded retry. The
	// backend decides the delay from the durable attempt count.
	MarkFailure func(ctx context.Context, object store.PayloadObject, now time.Time) error
	// MarkDeleted releases the charge after the bytes are gone.
	MarkDeleted func(ctx context.Context, objectID string, now time.Time) (bool, error)
	// Tombstones removes bounded released metadata. Nil skips the step.
	Tombstones func(ctx context.Context, before time.Time, limit int) (int64, error)
	// PruneLeases removes reader leases whose owner crashed, so an expired
	// object cannot stay pinned by an unreleasable lease. Nil skips the step.
	PruneLeases func(ctx context.Context, before time.Time, limit int) (int64, error)

	// Keep filters claimed rows this service owns. Nil keeps every row.
	Keep func(object store.PayloadObject) bool
}

// Sweep runs one lifecycle pass. The returned error joins every recoverable
// failure; a partial pass still releases every object it fully deleted.
func Sweep(ctx context.Context, steps Steps) (Result, error) {
	result := Result{}
	if steps.Batch <= 0 || steps.Expire == nil || steps.Claim == nil {
		return result, errors.New("object cleanup: batch, expire and claim are required")
	}
	now := timeNow(steps)
	if steps.PruneLeases != nil {
		if _, err := steps.PruneLeases(ctx, now.Add(-staleReaderLease), steps.Batch); err != nil {
			return result, err
		}
	}
	expired, err := steps.Expire(ctx, now, steps.Batch)
	if err != nil {
		return result, err
	}
	result.Expired = len(expired)
	claimed, err := steps.Claim(ctx, now, steps.Batch, steps.Lease)
	if err != nil {
		return result, err
	}
	var failures []error
	for _, object := range claimed {
		if steps.Keep != nil && !steps.Keep(object) {
			continue
		}
		if steps.Delete == nil {
			result.Failed++
			if markErr := markFailure(ctx, steps, object, now); markErr != nil {
				failures = append(failures, markErr)
			}
			failures = append(failures, errors.New("object cleanup: delete hook is required"))
			continue
		}
		if deleteErr := steps.Delete(ctx, object); deleteErr != nil {
			result.Failed++
			if markErr := markFailure(ctx, steps, object, now); markErr != nil {
				failures = append(failures, markErr)
			}
			failures = append(failures, deleteErr)
			continue
		}
		deleted, err := markDeleted(ctx, steps, object, now)
		if err != nil {
			result.Failed++
			if markErr := markFailure(ctx, steps, object, now); markErr != nil {
				failures = append(failures, markErr)
			}
			failures = append(failures, err)
			continue
		}
		if deleted {
			result.Deleted++
			result.ReclaimedBytes += object.Reserved
		}
	}
	if steps.Tombstones != nil {
		before := now.Add(-steps.Retention)
		tombstones, err := steps.Tombstones(ctx, before, steps.Batch)
		if err != nil {
			failures = append(failures, err)
		} else {
			result.Tombstones = tombstones
		}
	}
	return result, errors.Join(failures...)
}

func markFailure(ctx context.Context, steps Steps, object store.PayloadObject, now time.Time) error {
	if steps.MarkFailure == nil {
		return nil
	}
	return steps.MarkFailure(ctx, object, now)
}

func markDeleted(ctx context.Context, steps Steps, object store.PayloadObject, now time.Time) (bool, error) {
	if steps.MarkDeleted == nil {
		return false, errors.New("object cleanup: MarkDeleted is required")
	}
	return steps.MarkDeleted(ctx, object.ObjectID, now)
}

func timeNow(steps Steps) time.Time {
	if steps.Now != nil {
		return steps.Now().UTC()
	}
	return time.Now().UTC()
}
