package s3payload_test

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A reservation that never persisted a provider upload id (a crash between the
// durable admission and SetPayloadUploadID, or a failed cleanup write after a
// provider create failure) has no multipart upload for Recover to query against
// the provider. Once the upload window elapses it is still a stale reservation:
// reconciliation must fence it so cleanup can release the charge and the active
// upload slot. Leaving it reserved consumes object/host/node and upload-count
// quota until the object's retention deadline.
func TestRecoverFencesStaleReservationWithoutUploadID(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t)
	base := time.Now().UTC().Truncate(time.Millisecond)
	f.now = base
	stats, err := f.service.Stats(ctx)
	if err != nil {
		t.Fatalf("stats: %v", err)
	}
	const (
		staleID = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		freshID = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	)
	reserve := func(id, body string) store.PayloadObject {
		t.Helper()
		b := []byte(body)
		admission, err := f.store.ReservePayload(ctx, store.PayloadReservation{
			ObjectID: id, NodeID: "node-1", OwnerID: "node-1",
			HostID: "host-1", DeviceID: "device-1",
			RequestID: "request-" + id[:8], Purpose: "result",
			Length: int64(len(b)), ReservedBytes: int64(len(b)),
			Digest: payloadDigest(b), ExpiresAt: base.Add(time.Hour),
			Backend: store.ObjectBackendS3, UploadKey: "whalerein-relay/" + id,
			Destination: stats.Destination,
		}, f.limits())
		if err != nil || admission.Reason != "" {
			t.Fatalf("reserve %s: admission=%+v err=%v", id, admission, err)
		}
		if admission.Object.State != store.PayloadReserved || admission.Object.UploadID != "" {
			t.Fatalf("seeded %s state=%s upload_id=%q, want reserved without upload id", id, admission.Object.State, admission.Object.UploadID)
		}
		return admission.Object
	}
	reserve(staleID, "stale")
	reserve(freshID, "fresh")

	// Pin both row ages deterministically: the stale row is past the upload
	// window, while the fresh row is still inside it.
	f.execSQL(`UPDATE temporary_ciphertext_objects SET updated_at=? WHERE object_id=?`,
		base.Add(-time.Minute).UnixMilli(), staleID)
	f.execSQL(`UPDATE temporary_ciphertext_objects SET updated_at=? WHERE object_id=?`,
		base.UnixMilli(), freshID)
	f.now = base.Add(time.Second)

	if err := f.service.Recover(ctx); err != nil {
		t.Fatalf("recover: %v", err)
	}
	stale, err := f.store.GetPayload(ctx, staleID)
	if err != nil {
		t.Fatalf("read stale row: %v", err)
	}
	if stale.State != store.PayloadExpired {
		t.Fatalf("stale reservation without upload id state = %s, want expired so cleanup owns it", stale.State)
	}
	fresh, err := f.store.GetPayload(ctx, freshID)
	if err != nil {
		t.Fatalf("read fresh row: %v", err)
	}
	if fresh.State != store.PayloadReserved {
		t.Fatalf("fresh reservation state = %s, want reserved", fresh.State)
	}
	if got := f.stats(); got.ChargedBytes != 10 || got.ReservedObjects != 1 || got.PendingCleanup != 1 {
		t.Fatalf("quota before cleanup = %+v, want both charges and one pending cleanup", got)
	}

	result, err := f.service.Cleanup(ctx)
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("cleanup result = %+v, want the stale row's 5 bytes released", result)
	}
	if got := f.stats(); got.ChargedBytes != 5 || got.ReservedObjects != 1 {
		t.Fatalf("quota after cleanup = %+v, want only the fresh reservation charged", got)
	}
}
