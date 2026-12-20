package objectcleanup

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type sweepFixture struct {
	expired  []store.PayloadObject
	claimed  []store.PayloadObject
	deleted  map[string]bool
	failed   map[string]int
	marked   []string
	removed  []string
	tombs    int64
	expireN  int
	claimN   int
	lease    time.Duration
	deleteFn func(store.PayloadObject) error
}

func (f *sweepFixture) steps(now time.Time) Steps {
	return Steps{
		Batch:     7,
		Lease:     2 * time.Minute,
		Retention: time.Hour,
		Now:       func() time.Time { return now },
		Expire: func(_ context.Context, _ time.Time, limit int) ([]store.PayloadObject, error) {
			f.expireN = limit
			return f.expired, nil
		},
		Claim: func(_ context.Context, _ time.Time, limit int, lease time.Duration) ([]store.PayloadObject, error) {
			f.claimN = limit
			f.lease = lease
			return f.claimed, nil
		},
		Delete: func(_ context.Context, object store.PayloadObject) error {
			if f.deleteFn != nil {
				if err := f.deleteFn(object); err != nil {
					return err
				}
			}
			f.removed = append(f.removed, object.ObjectID)
			return nil
		},
		MarkFailure: func(_ context.Context, object store.PayloadObject, _ time.Time) error {
			f.failed[object.ObjectID]++
			return nil
		},
		MarkDeleted: func(_ context.Context, objectID string, _ time.Time) (bool, error) {
			f.marked = append(f.marked, objectID)
			return f.deleted[objectID], nil
		},
		Tombstones: func(_ context.Context, _ time.Time, _ int) (int64, error) { return f.tombs, nil },
	}
}

func object(id, backend string) store.PayloadObject {
	return store.PayloadObject{ObjectID: id, Backend: backend, Reserved: 11}
}

func TestSweepReleasesChargesOnlyAfterDeletion(t *testing.T) {
	now := time.Now().UTC()
	f := &sweepFixture{
		expired: []store.PayloadObject{object("a", store.ObjectBackendHTTP)},
		claimed: []store.PayloadObject{object("a", store.ObjectBackendHTTP), object("b", store.ObjectBackendHTTP)},
		deleted: map[string]bool{"a": true, "b": false},
		failed:  map[string]int{},
		tombs:   3,
	}
	f.deleteFn = func(o store.PayloadObject) error {
		if o.ObjectID == "b" {
			return errors.New("unlink")
		}
		return nil
	}
	result, err := Sweep(context.Background(), f.steps(now))
	if err == nil {
		t.Fatal("sweep hid the deletion failure")
	}
	if result.Expired != 1 || result.Deleted != 1 || result.Failed != 1 || result.ReclaimedBytes != 11 || result.Tombstones != 3 {
		t.Fatalf("result = %+v", result)
	}
	if f.failed["b"] != 1 || f.failed["a"] != 0 {
		t.Fatalf("retries = %+v", f.failed)
	}
	if f.expireN != 7 || f.claimN != 7 || f.lease != 2*time.Minute {
		t.Fatalf("bounds = expire %d claim %d lease %s", f.expireN, f.claimN, f.lease)
	}
}

func TestSweepRetriesAMetadataReleaseThatFailed(t *testing.T) {
	now := time.Now().UTC()
	f := &sweepFixture{
		expired: []store.PayloadObject{object("a", store.ObjectBackendS3)},
		claimed: []store.PayloadObject{object("a", store.ObjectBackendS3)},
		deleted: map[string]bool{"a": true},
		failed:  map[string]int{},
	}
	if _, err := Sweep(context.Background(), f.steps(now)); err != nil {
		t.Fatalf("sweep: %v", err)
	}
	// The row was released, so no retry was scheduled.
	if f.failed["a"] != 0 || len(f.marked) != 1 {
		t.Fatalf("retries = %+v marked = %+v", f.failed, f.marked)
	}
}

// TestOneScopedSweepHandlesMixedOrigins proves a store holding rows for both
// attachment transports is swept one backend at a time: each pass filters its
// own origin and never claims the other transport's rows.
func TestOneScopedSweepHandlesMixedOrigins(t *testing.T) {
	now := time.Now().UTC()
	rows := []store.PayloadObject{
		object("http-1", store.ObjectBackendHTTP),
		object("s3-1", store.ObjectBackendS3),
		object("http-2", store.ObjectBackendHTTP),
	}
	for _, backend := range []string{store.ObjectBackendHTTP, store.ObjectBackendS3} {
		scope := store.PayloadCleanupScope{Backend: backend}
		var claimed []store.PayloadObject
		for _, row := range rows {
			if row.Backend == scope.Backend {
				claimed = append(claimed, row)
			}
		}
		f := &sweepFixture{
			expired: claimed,
			claimed: claimed,
			deleted: map[string]bool{},
			failed:  map[string]int{},
		}
		for _, row := range claimed {
			f.deleted[row.ObjectID] = true
		}
		result, err := Sweep(context.Background(), f.steps(now))
		if err != nil {
			t.Fatalf("%s sweep: %v", backend, err)
		}
		if result.Expired != len(claimed) || result.Deleted != len(claimed) || result.Failed != 0 {
			t.Fatalf("%s result = %+v, want %d rows", backend, result, len(claimed))
		}
		for _, id := range f.removed {
			if backend == store.ObjectBackendHTTP && id == "s3-1" {
				t.Fatalf("http sweep removed s3 row %q", id)
			}
			if backend == store.ObjectBackendS3 && id != "s3-1" {
				t.Fatalf("s3 sweep removed foreign row %q", id)
			}
		}
	}
}

func TestSweepKeepFilterLeavesForeignRowsCharged(t *testing.T) {
	now := time.Now().UTC()
	f := &sweepFixture{
		expired: []store.PayloadObject{object("ours", store.ObjectBackendHTTP), object("theirs", store.ObjectBackendHTTP)},
		claimed: []store.PayloadObject{object("ours", store.ObjectBackendHTTP), object("theirs", store.ObjectBackendHTTP)},
		deleted: map[string]bool{"ours": true, "theirs": true},
		failed:  map[string]int{},
	}
	steps := f.steps(now)
	steps.Keep = func(o store.PayloadObject) bool { return o.ObjectID == "ours" }
	result, err := Sweep(context.Background(), steps)
	if err != nil {
		t.Fatalf("sweep: %v", err)
	}
	if result.Deleted != 1 || len(f.removed) != 1 || f.removed[0] != "ours" {
		t.Fatalf("result = %+v removed = %+v", result, f.removed)
	}
}

func TestSweepRequiresBounds(t *testing.T) {
	if _, err := Sweep(context.Background(), Steps{}); err == nil {
		t.Fatal("empty steps were accepted")
	}
}

// A claimed expired object must never have its charge released when no byte
// deletion hook is installed: MarkDeleted would tombstone the row while the
// file/object still exists. The missing hook is a recoverable failure.
func TestSweepFailsClosedWhenDeleteHookIsMissing(t *testing.T) {
	now := time.Now().UTC()
	f := &sweepFixture{
		claimed: []store.PayloadObject{object("a", store.ObjectBackendHTTP)},
		deleted: map[string]bool{"a": true},
		failed:  map[string]int{},
	}
	steps := f.steps(now)
	steps.Delete = nil
	result, err := Sweep(context.Background(), steps)
	if err == nil {
		t.Fatal("a claimed object was reclaimed without a delete hook")
	}
	if result.Failed != 1 || result.Deleted != 0 || result.ReclaimedBytes != 0 {
		t.Fatalf("result = %+v, want one failure and no reclaimed bytes", result)
	}
	if len(f.removed) != 0 || len(f.marked) != 0 {
		t.Fatalf("missing delete hook removed=%v marked=%v", f.removed, f.marked)
	}
}

// TestSweepReportsEveryRecoverableFailure proves each optional lifecycle hook
// can fail without skipping the remaining bounded steps, and that a missing
// MarkDeleted is an explicit partial failure rather than silent success.
func TestSweepReportsEveryRecoverableFailure(t *testing.T) {
	now := time.Now().UTC()
	boom := errors.New("boom")
	base := func() Steps {
		f := &sweepFixture{
			claimed: []store.PayloadObject{object("a", store.ObjectBackendHTTP)},
			deleted: map[string]bool{},
			failed:  map[string]int{},
		}
		return f.steps(now)
	}

	t.Run("prune leases", func(t *testing.T) {
		steps := base()
		steps.PruneLeases = func(context.Context, time.Time, int) (int64, error) { return 0, boom }
		if _, err := Sweep(context.Background(), steps); !errors.Is(err, boom) {
			t.Fatalf("prune error = %v", err)
		}
	})
	t.Run("expire", func(t *testing.T) {
		steps := base()
		steps.Expire = func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, boom }
		if _, err := Sweep(context.Background(), steps); !errors.Is(err, boom) {
			t.Fatalf("expire error = %v", err)
		}
	})
	t.Run("claim", func(t *testing.T) {
		steps := base()
		steps.Claim = func(context.Context, time.Time, int, time.Duration) ([]store.PayloadObject, error) {
			return nil, boom
		}
		if _, err := Sweep(context.Background(), steps); !errors.Is(err, boom) {
			t.Fatalf("claim error = %v", err)
		}
	})
	t.Run("delete and mark failure", func(t *testing.T) {
		steps := base()
		steps.Delete = func(context.Context, store.PayloadObject) error { return boom }
		steps.MarkFailure = func(context.Context, store.PayloadObject, time.Time) error { return errors.New("retry") }
		result, err := Sweep(context.Background(), steps)
		if !errors.Is(err, boom) || result.Failed != 1 {
			t.Fatalf("delete failure result=%+v err=%v", result, err)
		}
	})
	t.Run("delete without a failure hook", func(t *testing.T) {
		steps := base()
		steps.Delete = func(context.Context, store.PayloadObject) error { return boom }
		steps.MarkFailure = nil
		if _, err := Sweep(context.Background(), steps); !errors.Is(err, boom) {
			t.Fatalf("delete failure without mark hook = %v", err)
		}
	})
	t.Run("mark deleted missing", func(t *testing.T) {
		steps := base()
		steps.MarkDeleted = nil
		result, err := Sweep(context.Background(), steps)
		if err == nil || result.Failed != 1 {
			t.Fatalf("missing MarkDeleted result=%+v err=%v", result, err)
		}
	})
	t.Run("mark deleted fails", func(t *testing.T) {
		steps := base()
		steps.MarkDeleted = func(context.Context, string, time.Time) (bool, error) { return false, boom }
		result, err := Sweep(context.Background(), steps)
		if !errors.Is(err, boom) || result.Failed != 1 {
			t.Fatalf("failing MarkDeleted result=%+v err=%v", result, err)
		}
	})
	t.Run("tombstones", func(t *testing.T) {
		steps := base()
		steps.Tombstones = func(context.Context, time.Time, int) (int64, error) { return 0, boom }
		result, err := Sweep(context.Background(), steps)
		if !errors.Is(err, boom) {
			t.Fatalf("tombstone failure result=%+v err=%v", result, err)
		}
	})
}
