package relay

import (
	"context"
	"io"
	"log/slog"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type payloadWorkerStore struct {
	onReconcile func()
}

func (payloadWorkerStore) ReservePayload(context.Context, store.PayloadReservation, store.PayloadLimits) (store.PayloadAdmission, error) {
	return store.PayloadAdmission{}, nil
}
func (payloadWorkerStore) GetPayload(context.Context, string) (store.PayloadObject, error) {
	return store.PayloadObject{}, store.ErrNotFound
}
func (payloadWorkerStore) ConfirmPayloadReady(context.Context, string, int64, []byte, time.Time) (store.PayloadObject, error) {
	return store.PayloadObject{}, store.ErrNotFound
}
func (payloadWorkerStore) OpenPayloadRead(context.Context, store.PayloadReadScope, string, time.Time) (store.PayloadObject, error) {
	return store.PayloadObject{}, store.ErrNotFound
}
func (payloadWorkerStore) ReleasePayloadRead(context.Context, string, string) error { return nil }
func (payloadWorkerStore) CancelPayload(context.Context, store.PayloadReadScope, time.Time) (store.PayloadObject, error) {
	return store.PayloadObject{}, store.ErrNotFound
}
func (payloadWorkerStore) ExpirePayloads(context.Context, store.PayloadCleanupScope, time.Time, int) ([]store.PayloadObject, error) {
	return nil, nil
}
func (payloadWorkerStore) ClaimPayloadCleanup(context.Context, store.PayloadCleanupScope, time.Time, int, time.Duration) ([]store.PayloadObject, error) {
	return nil, nil
}
func (payloadWorkerStore) MarkPayloadCleanupFailure(context.Context, string, time.Time, time.Duration) error {
	return nil
}
func (payloadWorkerStore) MarkPayloadDeleted(context.Context, string, time.Time) (bool, error) {
	return false, nil
}
func (payloadWorkerStore) DeletePayloadTombstones(context.Context, store.PayloadCleanupScope, time.Time, int) (int64, error) {
	return 0, nil
}
func (payloadWorkerStore) StaleReservedPayloads(context.Context, store.PayloadCleanupScope, time.Time, int) ([]store.PayloadObject, error) {
	return nil, nil
}
func (payloadWorkerStore) PruneStalePayloadReaderLeases(context.Context, time.Time, int) (int64, error) {
	return 0, nil
}

func (s payloadWorkerStore) ReadyPayloadPage(context.Context, string, string, int) ([]store.PayloadObject, error) {
	s.onReconcile()
	return nil, nil
}
func (payloadWorkerStore) PayloadStats(context.Context, string, time.Time) (store.PayloadStats, error) {
	return store.PayloadStats{}, nil
}

func TestRunObjectStorageCleansReconcilesAndStops(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	dir := t.TempDir()
	service, err := payload.New(payload.Dependencies{
		Store: payloadWorkerStore{onReconcile: cancel}, Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
		Config: payload.Config{
			Enabled: true, RootDir: dir, NodeID: "node", MaxObjectBytes: 1 << 20,
			MaxHostBytes: 2 << 20, MaxNodeBytes: 4 << 20, MaxObjects: 4, MaxActiveUploads: 2,
			FreeSpaceReserveBytes: 1, Retention: time.Hour, CleanupInterval: time.Minute,
			CleanupBatch: 2, UploadTimeout: time.Minute, ReadTimeout: time.Minute,
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	stager, err := NewStagerWithBackend(nil, nil, StagerConfig{})
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		RunObjectStorage(ctx, NewPayloadStorageWorker(service), stager, time.Millisecond, slog.New(slog.NewTextHandler(io.Discard, nil)))
	}()
	select {
	case <-done:
		if ctx.Err() != context.Canceled {
			t.Fatal("worker stopped before reconciliation")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("payload storage worker did not reconcile and stop")
	}
}
