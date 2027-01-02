package relay

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// blockingFenceStore embeds the real SQLite store and pauses the relay's
// generation read for (host-1, session-a) after it captured the value. The
// test uses the pause to run a fence-eviction sweep before the reservation row
// is inserted, deterministically reproducing the eviction/generation-reset
// interleaving without sleeping.
type blockingFenceStore struct {
	*store.Store
	read  chan struct{}
	evict chan struct{}
	once  sync.Once
	saved int64
}

func (s *blockingFenceStore) AttachmentFenceGeneration(ctx context.Context, hostID, scope string) (int64, error) {
	generation, err := s.Store.AttachmentFenceGeneration(ctx, hostID, scope)
	if err == nil && hostID == "host-1" && scope == "session-a" {
		s.once.Do(func() {
			s.saved = generation
			close(s.read)
			<-s.evict
		})
	}
	return generation, err
}

// TestAttachmentFenceEvictionDuringReserveStillFences drives both legal fence
// row eviction paths - DeleteExpiredAttachmentFences and TrimAttachmentFences -
// between Reserve's generation read and the reservation insert. The generation
// stored with the reservation must be the one observed atomically inside the
// reservation transaction (zero after eviction), so a later Host fence advances
// the scope to generation 1 and refuses the object instead of the stored
// generation 2 outliving the reset counter.
func TestAttachmentFenceEvictionDuringReserveStillFences(t *testing.T) {
	for _, tc := range []struct {
		name  string
		setup func(t *testing.T, ctx context.Context, db *store.Store, now time.Time)
		evict func(ctx context.Context, db *store.Store, now time.Time) error
	}{
		{
			name: "DeleteExpiredAttachmentFences",
			setup: func(t *testing.T, ctx context.Context, db *store.Store, now time.Time) {
				t.Helper()
				old := now.Add(-40 * 24 * time.Hour)
				for i := 0; i < 2; i++ {
					if _, err := db.BumpAttachmentFence(ctx, "host-1", "session-a", old, 0); err != nil {
						t.Fatalf("bump old fence: %v", err)
					}
				}
			},
			evict: func(ctx context.Context, db *store.Store, now time.Time) error {
				deleted, err := db.DeleteExpiredAttachmentFences(ctx, now.Add(time.Hour), now)
				if err != nil {
					return fmt.Errorf("delete expired fences: %w", err)
				}
				if deleted != 1 {
					return fmt.Errorf("deleted expired fences = %d, want 1", deleted)
				}
				return nil
			},
		},
		{
			name: "TrimAttachmentFences",
			setup: func(t *testing.T, ctx context.Context, db *store.Store, now time.Time) {
				t.Helper()
				old := now.Add(-48 * time.Hour)
				for i := 0; i < 2; i++ {
					if _, err := db.BumpAttachmentFence(ctx, "host-1", "session-a", old, 0); err != nil {
						t.Fatalf("bump old fence: %v", err)
					}
				}
				// A newer sibling scope makes session-a the eviction candidate
				// under a per-Host cap of one.
				if _, err := db.BumpAttachmentFence(ctx, "host-1", "session-b", now.Add(-time.Hour), 0); err != nil {
					t.Fatalf("bump newer sibling fence: %v", err)
				}
			},
			evict: func(ctx context.Context, db *store.Store, now time.Time) error {
				deleted, err := db.TrimAttachmentFences(ctx, "host-1", 1)
				if err != nil {
					return fmt.Errorf("trim fences: %w", err)
				}
				if deleted != 1 {
					return fmt.Errorf("trimmed fences = %d, want 1", deleted)
				}
				return nil
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			db, _ := storetest.NewSQLite(t)
			if _, err := db.EnsureHost(ctx, "host-1"); err != nil {
				t.Fatal(err)
			}
			now := time.Now().UTC()
			if err := db.CreatePairedDevice(ctx, "host-1", "device-1", "fp", []byte("auth-device-1"), now); err != nil {
				t.Fatal(err)
			}
			storage, err := payload.New(payload.Dependencies{Store: db, Config: payload.Config{
				Enabled: true, RootDir: t.TempDir(), NodeID: "node-1",
				MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
				MaxObjects: 10, MaxActiveUploads: 4, FreeSpaceReserveBytes: 1,
				Retention: time.Hour, CleanupInterval: time.Minute, CleanupBatch: 10,
				UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
			}})
			if err != nil {
				t.Fatal(err)
			}
			wrapped := &blockingFenceStore{Store: db, read: make(chan struct{}), evict: make(chan struct{})}
			service, err := New(Dependencies{
				Auth: &fakeAuth{}, Store: wrapped, Payloads: storage,
				Config: Config{
					Enabled: true, NodeID: "node-1", Retention: time.Hour,
					UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
				},
			})
			if err != nil {
				t.Fatal(err)
			}
			tc.setup(t, ctx, db, now)

			body := []byte("ciphertext-body")
			digest := sha256.Sum256(body)
			signedAt := time.Now().UnixMilli()
			type outcome struct {
				res Reservation
				err error
			}
			done := make(chan outcome, 1)
			go func() {
				res, err := service.Reserve(ctx, ReserveRequest{
					RelayVersion: Epoch, HostID: "host-1", DeviceID: "device-1",
					ChannelID:       "channel-1",
					Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART,
					PartID:          "part-1",
					AttachmentScope: "session-a",
					CiphertextBytes: uint64(len(body)), SHA256: digest[:],
					ExpiresAtUnixMs: time.Now().Add(5 * time.Minute).UnixMilli(),
					SignedAtUnixMs:  signedAt, Signature: []byte("signed"),
				})
				done <- outcome{res, err}
			}()
			var releaseOnce sync.Once
			release := func() { releaseOnce.Do(func() { close(wrapped.evict) }) }
			defer release()
			select {
			case <-wrapped.read:
			case <-time.After(5 * time.Second):
				t.Fatal("Reserve did not read the attachment fence generation")
			}
			if wrapped.saved != 2 {
				t.Fatalf("captured generation = %d, want 2", wrapped.saved)
			}
			// The sweep runs while Reserve is paused after capturing generation
			// 2 and before its reservation transaction starts.
			if err := tc.evict(ctx, db, now); err != nil {
				t.Fatal(err)
			}
			release()
			var got outcome
			select {
			case got = <-done:
			case <-time.After(5 * time.Second):
				t.Fatal("Reserve did not finish after the eviction")
			}
			if got.err != nil {
				t.Fatalf("reserve failed: %v", got.err)
			}
			request := ObjectRequest{
				ObjectID: got.res.ObjectID, RelayVersion: Epoch,
				SignedAtUnixMs: signedAt, Signature: []byte("signed"),
			}
			target, err := service.PrepareUpload(ctx, UploadRequest{
				ObjectRequest: request, ContentLength: int64(len(body)), HasContentLength: true,
			})
			if err != nil {
				t.Fatalf("prepare upload: %v", err)
			}
			if err := service.Upload(ctx, target, bytes.NewReader(body)); err != nil {
				t.Fatalf("upload: %v", err)
			}
			if _, err := service.Finish(ctx, FinishRequest{
				ObjectRequest: request, CiphertextBytes: uint64(len(body)), SHA256: digest[:],
			}); err != nil {
				t.Fatalf("finish: %v", err)
			}
			// The Host fences the scope again; with the evicted row gone the
			// live counter restarts at generation 1.
			if err := service.Fence(ctx, FenceRequest{
				RelayVersion: Epoch, HostID: "host-1", Scope: "session-a",
				SignedAtUnixMs: time.Now().UnixMilli(), Signature: []byte("signed"),
			}); err != nil {
				t.Fatalf("fence: %v", err)
			}
			live, err := db.AttachmentFenceGeneration(ctx, "host-1", "session-a")
			if err != nil || live != 1 {
				t.Fatalf("live generation after re-fence = %d, %v; want 1", live, err)
			}
			stored, err := db.GetPayload(ctx, request.ObjectID)
			if err != nil {
				t.Fatalf("read stored object: %v", err)
			}
			result, err := service.Fetch(ctx, request)
			if err == nil {
				_ = result.Body.Close()
				t.Fatalf("fenced attachment still readable: live gen=%d, object gen=%d, state=%s",
					live, stored.AttachmentFenceGeneration, stored.State)
			}
			if !errors.Is(err, ErrForbidden) {
				t.Fatalf("fetch after re-fence = %v, want ErrForbidden", err)
			}
			if stored.AttachmentFenceGeneration != 0 {
				t.Fatalf("reservation recorded fence generation %d after eviction, want 0", stored.AttachmentFenceGeneration)
			}
		})
	}
}
