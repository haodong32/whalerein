//go:build unix

package payload

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// readerBarrierStore lets two service Open calls both finish their pre-check
// against the same metadata snapshot before either transaction starts. It is a
// deterministic reproduction of the check-then-open race, not a timing test.
type readerBarrierStore struct {
	Store

	mu       sync.Mutex
	blocking bool
	waiting  int
	target   int
	arrived  chan struct{}
	release  chan struct{}
}

func (b *readerBarrierStore) GetPayload(ctx context.Context, id string) (store.PayloadObject, error) {
	object, err := b.Store.GetPayload(ctx, id)
	b.mu.Lock()
	if !b.blocking {
		b.mu.Unlock()
		return object, err
	}
	b.waiting++
	if b.waiting == b.target {
		close(b.arrived)
	}
	b.mu.Unlock()
	<-b.release
	return object, err
}

// TestConcurrentOpenEnforcesMaxReadersPerObject proves the reader cap is
// enforced atomically when two opens observe the same count below the limit.
// The service's pre-check alone is check-then-act: both callers pass it and
// the store then records more than MaxReadersPerObject leases for one object.
func TestConcurrentOpenEnforcesMaxReadersPerObject(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	barrier := &readerBarrierStore{
		Store: data, target: 2,
		arrived: make(chan struct{}), release: make(chan struct{}),
	}
	service, err := New(Dependencies{Store: barrier, Config: Config{
		Enabled:               true,
		RootDir:               t.TempDir(),
		NodeID:                "node-1",
		MaxObjectBytes:        1 << 20,
		MaxHostBytes:          4 << 20,
		MaxNodeBytes:          8 << 20,
		MaxObjects:            10,
		MaxActiveUploads:      4,
		FreeSpaceReserveBytes: 1,
		Retention:             time.Hour,
		CleanupInterval:       time.Second,
		CleanupBatch:          10,
		UploadTimeout:         20 * time.Millisecond,
		ReadTimeout:           time.Minute,
	}})
	if err != nil {
		t.Fatal(err)
	}
	body := []byte("sealed")
	digest := sha256.Sum256(body)
	object, err := service.Reserve(ctx, ReserveInput{
		HostID: "host-1", DeviceID: "device-1", RequestID: "request-1",
		Purpose: "result", Length: int64(len(body)), Digest: digest[:],
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := service.Write(ctx, Ref{ObjectID: object.ObjectID}, bytes.NewReader(body)); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Finish(ctx, Ref{ObjectID: object.ObjectID}); err != nil {
		t.Fatal(err)
	}

	// Fill the object up to one slot below the cap with real leases.
	now := time.Now().UTC()
	seeds := make([]string, 0, MaxReadersPerObject-1)
	for index := 0; index < MaxReadersPerObject-1; index++ {
		leaseID := fmt.Sprintf("seed-%02d", index)
		if _, err := data.OpenPayloadRead(ctx, store.PayloadReadScope{ObjectID: object.ObjectID}, leaseID, now); err != nil {
			t.Fatalf("seed lease %d: %v", index, err)
		}
		seeds = append(seeds, leaseID)
	}
	t.Cleanup(func() {
		for _, leaseID := range seeds {
			_ = data.ReleasePayloadRead(context.Background(), object.ObjectID, leaseID)
		}
	})

	barrier.mu.Lock()
	barrier.blocking = true
	barrier.mu.Unlock()
	type outcome struct {
		reader io.ReadCloser
		err    error
	}
	results := make(chan outcome, 2)
	for index := 0; index < 2; index++ {
		go func() {
			reader, _, err := service.Open(ctx, Ref{ObjectID: object.ObjectID})
			results <- outcome{reader: reader, err: err}
		}()
	}
	select {
	case <-barrier.arrived:
	case <-time.After(5 * time.Second):
		t.Fatal("concurrent opens did not both reach the metadata pre-check")
	}
	close(barrier.release)

	var readers []io.ReadCloser
	success, capacity := 0, 0
	for index := 0; index < 2; index++ {
		result := <-results
		switch {
		case result.err == nil:
			success++
			readers = append(readers, result.reader)
		case errors.Is(result.err, ErrCapacity):
			capacity++
		default:
			t.Fatalf("unexpected concurrent open error: %v", result.err)
		}
	}
	stored, err := data.GetPayload(ctx, object.ObjectID)
	if err != nil {
		t.Fatal(err)
	}
	for _, reader := range readers {
		_ = reader.Close()
	}
	if success != 1 || capacity != 1 {
		t.Fatalf("opens at limit-1 = %d success, %d capacity, want 1/1 (reader_count=%d)",
			success, capacity, stored.ReaderCount)
	}
	if stored.ReaderCount != MaxReadersPerObject {
		t.Fatalf("reader count = %d, want the %d bound", stored.ReaderCount, MaxReadersPerObject)
	}
}
