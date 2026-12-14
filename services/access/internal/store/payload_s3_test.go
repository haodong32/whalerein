package store_test

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func reserveS3Payload(t *testing.T, data *store.Store, ctx context.Context, id string, expires time.Time) store.PayloadObject {
	t.Helper()
	digest := make([]byte, 32)
	admission, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: id, NodeID: "node", OwnerID: "node", HostID: "host",
		Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 5, ReservedBytes: 5,
		Digest: digest, ExpiresAt: expires, Backend: store.ObjectBackendS3,
		UploadKey: "relay/" + id, Destination: "bucket|endpoint|relay",
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	})
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve s3 = %#v, %v", admission, err)
	}
	return admission.Object
}

// TestPayloadS3HelpersCoverTheLifecycle exercises the additive S3 statements
// the provider adapter composes, through the same SQLite runtime Access uses.
func TestPayloadS3HelpersCoverTheLifecycle(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	first := reserveS3Payload(t, data, ctx, "0123456789abcdef0123456789abcdef", now.Add(time.Hour))
	reserveS3Payload(t, data, ctx, "11111111111111111111111111111111", now.Add(time.Hour))

	recorded, err := data.SetPayloadUploadID(ctx, first.ObjectID, "upload-1", now)
	if err != nil || recorded.UploadID != "upload-1" {
		t.Fatalf("set upload id = %#v, %v", recorded, err)
	}
	if _, err := data.SetPayloadUploadID(ctx, first.ObjectID, "upload-2", now); err == nil {
		t.Fatal("second upload id overwrote the frozen attempt")
	}
	pending, err := data.S3PendingUploads(ctx, 10)
	if err != nil || len(pending) != 1 || pending[0].ObjectID != first.ObjectID {
		t.Fatalf("pending uploads = %#v, %v", pending, err)
	}
	stale, err := data.StaleReservedPayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(time.Minute), 10)
	if err != nil || len(stale) != 2 {
		t.Fatalf("stale reserved = %#v, %v", stale, err)
	}
	stats, err := data.S3PayloadStats(ctx, now)
	if err != nil || stats.ReservedObjects != 2 || stats.ReservedBytes != 10 || stats.ActiveUploads != 1 {
		t.Fatalf("stats = %#v, %v", stats, err)
	}
	if list, err := data.S3PendingUploads(ctx, 0); err != nil || list != nil {
		t.Fatalf("zero limit = %#v, %v", list, err)
	}
	if list, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 0); err != nil || list != nil {
		t.Fatalf("zero expire = %#v, %v", list, err)
	}
	if list, err := data.StaleReservedPayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 0); err != nil || list != nil {
		t.Fatalf("zero stale = %#v, %v", list, err)
	}

	expired, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(2*time.Hour), 1)
	if err != nil || len(expired) != 1 {
		t.Fatalf("expire = %#v, %v", expired, err)
	}
	claimed, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(2*time.Hour), 10, time.Minute)
	if err != nil || len(claimed) != 1 || claimed[0].State != store.PayloadExpired {
		t.Fatalf("claim = %#v, %v", claimed, err)
	}
	if list, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 0, 0); err != nil || list != nil {
		t.Fatalf("zero claim = %#v, %v", list, err)
	}
	if _, err := data.MarkPayloadDeleted(ctx, claimed[0].ObjectID, now.Add(2*time.Hour)); err != nil {
		t.Fatal(err)
	}
	deleted, err := data.DeletePayloadTombstones(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(3*time.Hour), 10)
	if err != nil || deleted != 1 {
		t.Fatalf("tombs = %d, %v", deleted, err)
	}
	if n, err := data.DeletePayloadTombstones(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 0); err != nil || n != 0 {
		t.Fatalf("zero tombs = %d, %v", n, err)
	}
}
