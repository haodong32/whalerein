package payload

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func readyObjectFixture(now time.Time, id string) store.PayloadObject {
	object := objectFixture(now)
	object.ObjectID = id
	object.State = store.PayloadReady
	return object
}

func containsString(values []string, wanted string) bool {
	for _, value := range values {
		if value == wanted {
			return true
		}
	}
	return false
}

// Recover must reach ready rows beyond the first CleanupBatch page. A healthy
// first page used to anchor every pass, so a missing-file row with a high id
// stayed ready and charged forever.
func TestRecoverPagesReadyRows(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	first := readyObjectFixture(now, "11111111111111111111111111111111")
	second := readyObjectFixture(now, "22222222222222222222222222222222")
	missing := readyObjectFixture(now, "99999999999999999999999999999999")
	ready := []store.PayloadObject{first, second, missing}
	var pages []string
	var cancelled []string
	db := &fakeStore{t: t,
		expireFn: func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		staleFn:  func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		readyPageFn: func(_ context.Context, after string, limit int) ([]store.PayloadObject, error) {
			pages = append(pages, after)
			out := make([]store.PayloadObject, 0, limit)
			for _, object := range ready {
				if object.ObjectID > after && len(out) < limit {
					out = append(out, object)
				}
			}
			return out, nil
		},
		getFn: func(_ context.Context, id string) (store.PayloadObject, error) {
			for _, object := range ready {
				if object.ObjectID == id {
					return object, nil
				}
			}
			return store.PayloadObject{}, errors.New("unexpected get")
		},
		cancelFn: func(_ context.Context, scope store.PayloadReadScope, _ time.Time) (store.PayloadObject, error) {
			cancelled = append(cancelled, scope.ObjectID)
			remaining := make([]store.PayloadObject, 0, len(ready))
			for _, object := range ready {
				if object.ObjectID != scope.ObjectID {
					remaining = append(remaining, object)
				}
			}
			ready = remaining
			return store.PayloadObject{}, nil
		},
	}
	config := testConfig(t.TempDir())
	config.CleanupBatch = 1
	service := newTestService(t, db, config, now)
	mustWriteFile(t, service.finalPath(first.ObjectID), []byte("body"))
	mustWriteFile(t, service.finalPath(second.ObjectID), []byte("body"))

	if err := service.Recover(context.Background()); err != nil {
		t.Fatalf("Recover: %v", err)
	}
	if !containsString(cancelled, missing.ObjectID) {
		t.Fatalf("missing-file ready row beyond the first page was not fenced; pages=%v cancelled=%v", pages, cancelled)
	}
	if len(pages) < 4 || pages[0] != "" || pages[1] != first.ObjectID || pages[2] != second.ObjectID {
		t.Fatalf("ready pages did not advance lexicographically: %v", pages)
	}

	// A repeated pass sees an empty ready set, does no work, and terminates.
	before := len(cancelled)
	pages = nil
	if err := service.Recover(context.Background()); err != nil {
		t.Fatalf("repeated Recover: %v", err)
	}
	if len(cancelled) != before {
		t.Fatalf("repeated pass re-cancelled rows: %v", cancelled)
	}
	if len(pages) < 1 || pages[0] != "" {
		t.Fatalf("repeated pass pages = %v, want a fresh scan of remaining rows", pages)
	}
}

// The managed-file scan must continue past the first batch*4 files so a high-id
// orphan is still removed while lower-id live files keep their slots.
func TestRecoverRemovesOrphanBeyondScanBatch(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	ids := []string{
		"11111111111111111111111111111111",
		"22222222222222222222222222222222",
		"33333333333333333333333333333333",
		"44444444444444444444444444444444",
	}
	orphanID := "ffffffffffffffffffffffffffffffff"
	objects := make(map[string]store.PayloadObject, len(ids))
	ready := make([]store.PayloadObject, 0, len(ids))
	for _, id := range ids {
		object := readyObjectFixture(now, id)
		objects[id] = object
		ready = append(ready, object)
	}
	db := &fakeStore{t: t,
		expireFn: func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		staleFn:  func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		readyPageFn: func(_ context.Context, after string, limit int) ([]store.PayloadObject, error) {
			out := make([]store.PayloadObject, 0, limit)
			for _, object := range ready {
				if object.ObjectID > after && len(out) < limit {
					out = append(out, object)
				}
			}
			return out, nil
		},
		getFn: func(_ context.Context, id string) (store.PayloadObject, error) {
			if object, ok := objects[id]; ok {
				return object, nil
			}
			if id == orphanID {
				return store.PayloadObject{}, store.ErrNotFound
			}
			return store.PayloadObject{}, errors.New("unexpected get")
		},
	}
	config := testConfig(t.TempDir())
	config.CleanupBatch = 1
	service := newTestService(t, db, config, now)
	for _, id := range ids {
		mustWriteFile(t, service.finalPath(id), []byte("body"))
	}
	mustWriteFile(t, service.finalPath(orphanID), []byte("orphan"))

	if err := service.Recover(context.Background()); err != nil {
		t.Fatalf("Recover: %v", err)
	}
	if _, err := os.Stat(service.finalPath(orphanID)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("orphan beyond scan batch was not removed: %v", err)
	}
	// A second pass must not fail or resurrect the orphan.
	if err := service.Recover(context.Background()); err != nil {
		t.Fatalf("repeated Recover: %v", err)
	}
	if _, err := os.Stat(service.finalPath(orphanID)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("orphan returned after repeated pass: %v", err)
	}
}

// A store that keeps returning the same full page must not loop Recover
// forever; the cursor guard stops once the page id no longer advances.
func TestRecoverStopsWhenReadyPageDoesNotAdvance(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	missing := readyObjectFixture(now, "99999999999999999999999999999999")
	pages := 0
	cancelled := 0
	db := &fakeStore{t: t,
		expireFn: func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		staleFn:  func(context.Context, time.Time, int) ([]store.PayloadObject, error) { return nil, nil },
		readyPageFn: func(context.Context, string, int) ([]store.PayloadObject, error) {
			pages++
			return []store.PayloadObject{missing}, nil
		},
		getFn: func(context.Context, string) (store.PayloadObject, error) {
			return store.PayloadObject{}, errors.New("unexpected get")
		},
		cancelFn: func(context.Context, store.PayloadReadScope, time.Time) (store.PayloadObject, error) {
			cancelled++
			return store.PayloadObject{}, nil
		},
	}
	config := testConfig(t.TempDir())
	config.CleanupBatch = 1
	service := newTestService(t, db, config, now)
	if err := service.Recover(context.Background()); err != nil {
		t.Fatalf("Recover: %v", err)
	}
	if pages > 2 || cancelled > 2 {
		t.Fatalf("Recover looped on a non-advancing cursor: pages=%d cancelled=%d", pages, cancelled)
	}
}

// The managed-file cursor must cross the tmp -> objects boundary without
// duplicating or skipping a prefix, even when a page is exactly full.
func TestScanManagedFilesPageContinuesAcrossPrefixes(t *testing.T) {
	now := time.Unix(1_700_000_000, 0).UTC()
	service := newTestService(t, &fakeStore{t: t}, testConfig(t.TempDir()), now)
	tmpIDs := []string{
		"11111111111111111111111111111111",
		"22222222222222222222222222222222",
	}
	objectIDs := []string{
		"33333333333333333333333333333333",
		"44444444444444444444444444444444",
		"55555555555555555555555555555555",
	}
	for index, id := range tmpIDs {
		name := id + "." + strings.Repeat(string(rune('a'+index)), 32) + ".tmp"
		mustWriteFile(t, filepath.Join(service.tmp, name), []byte("staged"))
	}
	for _, id := range objectIDs {
		mustWriteFile(t, service.finalPath(id), []byte("body"))
	}
	cursor := managedScanCursor{}
	var seen []string
	for pages := 0; ; pages++ {
		if pages > 10 {
			t.Fatal("managed-file scan did not terminate")
		}
		files, next, done, err := service.scanManagedFilesPage(cursor, 2)
		if err != nil {
			t.Fatalf("page %d: %v", pages, err)
		}
		for _, file := range files {
			seen = append(seen, file.ObjectID)
		}
		if done {
			break
		}
		if next == cursor {
			t.Fatalf("page %d did not advance: %+v", pages, next)
		}
		cursor = next
	}
	want := append(append([]string{}, tmpIDs...), objectIDs...)
	if !reflect.DeepEqual(seen, want) {
		t.Fatalf("scanned ids = %v, want %v", seen, want)
	}
}
