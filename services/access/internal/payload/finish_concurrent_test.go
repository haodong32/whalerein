//go:build unix

package payload

import (
	"bytes"
	"context"
	"crypto/sha256"
	"os"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestConcurrentLocalFinishBothPublishIdempotently is the regression for the
// concurrent local Finish rename race. Two Finish calls for one reservation can
// both claim the same staged path and verify it; one wins os.Rename(temp,final)
// and the other must observe the verified committed object and return the same
// ready result instead of a raw rename ENOENT (HTTP 500) that would make Core's
// abort guard DELETE the bytes the sibling just published.
func TestConcurrentLocalFinishBothPublishIdempotently(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	for attempt := 0; attempt < 3; attempt++ {
		st, _ := storetest.NewSQLite(t)
		service := newTestService(t, st, concurrentFinishConfig(t.TempDir()), now)
		body := bytes.Repeat([]byte{0x5a}, 16<<20)
		digest := sha256.Sum256(body)
		object, err := service.Reserve(ctx, ReserveInput{
			HostID: "host-1", DeviceID: "device-1", RequestID: "request-1", Purpose: "result",
			Length: int64(len(body)), Digest: digest[:],
		})
		if err != nil {
			t.Fatalf("reserve: %v", err)
		}
		ref := Ref{ObjectID: object.ObjectID}
		if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
			t.Fatalf("write: %v", err)
		}
		start := make(chan struct{})
		results := make([]Object, 2)
		errs := make([]error, 2)
		var wg sync.WaitGroup
		for i := 0; i < 2; i++ {
			wg.Add(1)
			go func(i int) {
				defer wg.Done()
				<-start
				results[i], errs[i] = service.Finish(ctx, ref)
			}(i)
		}
		close(start)
		wg.Wait()
		final, getErr := st.GetPayload(ctx, object.ObjectID)
		if getErr != nil || final.State != "ready" {
			t.Fatalf("attempt %d: stored state=%q err=%v, want ready", attempt+1, final.State, getErr)
		}
		for i, err := range errs {
			if err != nil {
				t.Fatalf("attempt %d: finish%d = %v, want idempotent success; other=%v", attempt+1, i, err, errs[1-i])
			}
			if results[i].ObjectID != object.ObjectID || results[i].State != "ready" {
				t.Fatalf("attempt %d: finish%d result = %+v, want ready %s", attempt+1, i, results[i], object.ObjectID)
			}
		}
		committed, err := os.ReadFile(service.finalPath(object.ObjectID))
		if err != nil {
			t.Fatalf("attempt %d: read committed object: %v", attempt+1, err)
		}
		if !bytes.Equal(committed, body) {
			t.Fatalf("attempt %d: committed bytes differ from the staged body", attempt+1)
		}
		// Claim lifecycle from BUG-020 must stay balanced after the race: the
		// winner completed one claim, the loser released its claim, no staged
		// mapping or retired path is left, and no temp file is orphaned.
		service.mu.Lock()
		finishing, staged, retired := len(service.finishing), len(service.staged), len(service.retired)
		service.mu.Unlock()
		if finishing != 0 || staged != 0 || retired != 0 {
			t.Fatalf("attempt %d: claim state leaked after concurrent finish: finishing=%d staged=%d retired=%d", attempt+1, finishing, staged, retired)
		}
		if entries, err := os.ReadDir(service.tmp); err != nil || len(entries) != 0 {
			t.Fatalf("attempt %d: tmp entries after concurrent finish = %v err=%v", attempt+1, entries, err)
		}
	}
}

// TestFinishAfterReadyRemainsIdempotent covers the reverse ordering: a late
// Finish after the sibling already published returns the ready object without
// touching the staged map or filesystem.
func TestFinishAfterReadyRemainsIdempotent(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	st, _ := storetest.NewSQLite(t)
	service := newTestService(t, st, concurrentFinishConfig(t.TempDir()), now)
	body := []byte("late-finish-body")
	digest := sha256.Sum256(body)
	object, err := service.Reserve(ctx, ReserveInput{
		HostID: "host-1", DeviceID: "device-1", RequestID: "request-1", Purpose: "result",
		Length: int64(len(body)), Digest: digest[:],
	})
	if err != nil {
		t.Fatalf("reserve: %v", err)
	}
	ref := Ref{ObjectID: object.ObjectID}
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("write: %v", err)
	}
	first, err := service.Finish(ctx, ref)
	if err != nil || first.State != "ready" {
		t.Fatalf("first finish = %+v, %v", first, err)
	}
	second, err := service.Finish(ctx, ref)
	if err != nil || second.State != "ready" || second.ObjectID != first.ObjectID {
		t.Fatalf("late finish = %+v, %v; want ready %s", second, err, first.ObjectID)
	}
	committed, err := os.ReadFile(service.finalPath(object.ObjectID))
	if err != nil || !bytes.Equal(committed, body) {
		t.Fatalf("committed bytes after late finish = %q, %v", committed, err)
	}
	service.mu.Lock()
	finishing, staged, retired := len(service.finishing), len(service.staged), len(service.retired)
	service.mu.Unlock()
	if finishing != 0 || staged != 0 || retired != 0 {
		t.Fatalf("claim state after late finish: finishing=%d staged=%d retired=%d", finishing, staged, retired)
	}
	if entries, err := os.ReadDir(service.tmp); err != nil || len(entries) != 0 {
		t.Fatalf("tmp entries after late finish = %v err=%v", entries, err)
	}
}

func concurrentFinishConfig(root string) Config {
	cfg := testConfig(root)
	cfg.MaxObjectBytes = 64 << 20
	cfg.MaxHostBytes = 128 << 20
	cfg.MaxNodeBytes = 128 << 20
	cfg.UploadTimeout = time.Minute
	return cfg
}
