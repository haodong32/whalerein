//go:build unix

package payload

import (
	"bytes"
	"context"
	"crypto/sha256"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// confirmBarrierStore pauses the first ready confirmation until a second
// Finish retry is also in the confirmation window, then lets the first publish
// and the second observe the already-ready row.
type confirmBarrierStore struct {
	*store.Store
	mu        sync.Mutex
	calls     int
	both      chan struct{}
	firstDone chan struct{}
}

func (b *confirmBarrierStore) ConfirmPayloadReady(ctx context.Context, id string, length int64, digest []byte, now time.Time) (store.PayloadObject, error) {
	b.mu.Lock()
	b.calls++
	call := b.calls
	b.mu.Unlock()
	switch call {
	case 1:
		<-b.both
		ready, err := b.Store.ConfirmPayloadReady(ctx, id, length, digest, now)
		close(b.firstDone)
		return ready, err
	case 2:
		close(b.both)
		<-b.firstDone
		return b.Store.ConfirmPayloadReady(ctx, id, length, digest, now)
	default:
		return b.Store.ConfirmPayloadReady(ctx, id, length, digest, now)
	}
}

// A file renamed before the metadata commit can be published by Recover while
// a client Finish retry reaches the confirmation step. Losing that race is an
// idempotent success: the object is ready and matches the staged ciphertext,
// so Finish must not report it as expired.
func TestConcurrentFinishAfterRenamedFileBothReportReady(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	db, _ := storetest.NewSQLite(t)
	barrier := &confirmBarrierStore{Store: db, both: make(chan struct{}), firstDone: make(chan struct{})}
	root := t.TempDir()
	service := newTestService(t, barrier, testConfig(root), now)
	body := []byte("sealed")
	digest := sha256.Sum256(body)
	object, err := service.Reserve(ctx, ReserveInput{
		HostID: "host-1", DeviceID: "device-1", RequestID: "request-1", Purpose: "result",
		Length: int64(len(body)), Digest: digest[:],
	})
	if err != nil {
		t.Fatal(err)
	}
	ref := Ref{ObjectID: object.ObjectID}
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatal(err)
	}
	// Simulate a crash after the staged file was renamed but before the ready
	// metadata commit, leaving the durable row reserved.
	tempPath, ok := service.stagedPath(object.ObjectID)
	if !ok {
		t.Fatal("no staged path")
	}
	finalPath := service.finalPath(object.ObjectID)
	if err := os.MkdirAll(filepath.Dir(finalPath), 0o750); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tempPath, finalPath); err != nil {
		t.Fatal(err)
	}
	service.clearStaged(object.ObjectID)

	errs := make([]error, 2)
	var wg sync.WaitGroup
	for i := range errs {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			_, errs[i] = service.Finish(ctx, ref)
		}(i)
	}
	wg.Wait()
	for i, err := range errs {
		if err != nil {
			t.Fatalf("concurrent finish %d: %v", i, err)
		}
	}
	opened, object, err := service.Open(ctx, ref)
	if err != nil {
		t.Fatalf("open published object: %v", err)
	}
	defer func() { _ = opened.Close() }()
	if object.State != store.PayloadReady || object.Length != int64(len(body)) || !bytes.Equal(object.Digest, digest[:]) {
		t.Fatalf("published object = %+v", object)
	}
	got := make([]byte, len(body))
	if _, err := opened.Read(got); err != nil {
		t.Fatalf("read published object: %v", err)
	}
	if !bytes.Equal(got, body) {
		t.Fatal("published bytes differ")
	}
}
