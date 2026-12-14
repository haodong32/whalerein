package store_test

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func reserveReadyPayload(t *testing.T, data *store.Store, ctx context.Context, objectID, backend, destination string, now time.Time) {
	t.Helper()
	digest := make([]byte, 32)
	reservation := store.PayloadReservation{
		ObjectID: objectID, NodeID: "node", OwnerID: "node", HostID: "host",
		Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 5, ReservedBytes: 5,
		Digest: digest, ExpiresAt: now.Add(time.Hour), Backend: backend, Destination: destination,
	}
	limits := store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	}
	admission, err := data.ReservePayload(ctx, reservation, limits)
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve %s = %#v, %v", objectID, admission, err)
	}
	if _, err := data.ConfirmPayloadReady(ctx, objectID, 5, digest, now); err != nil {
		t.Fatalf("confirm %s: %v", objectID, err)
	}
}

// A lease left behind by a crashed reader must not pin an expired object and
// its charge forever; pruning repairs the derived reader count.
func TestPruneStaleReaderLeasesUnpinsExpiredObjects(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	objectID := "0123456789abcdef0123456789abcdef"
	reserveReadyPayload(t, data, ctx, objectID, store.ObjectBackendHTTP, "", now)
	if _, err := data.OpenPayloadRead(ctx, store.PayloadReadScope{ObjectID: objectID}, "lease-a", now); err != nil {
		t.Fatalf("open read: %v", err)
	}
	// A fresh lease is kept and still blocks cleanup.
	if removed, err := data.PruneStalePayloadReaderLeases(ctx, now.Add(-time.Hour), 10); err != nil || removed != 0 {
		t.Fatalf("prune fresh = %d, %v", removed, err)
	}
	if _, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP}, now.Add(2*time.Hour), 10); err != nil {
		t.Fatalf("expire: %v", err)
	}
	if claimed, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP}, now.Add(2*time.Hour), 10, time.Minute); err != nil || len(claimed) != 0 {
		t.Fatalf("claim with live reader = %d, %v", len(claimed), err)
	}
	// The crashed reader's lease is old enough to prune; the object becomes claimable.
	if removed, err := data.PruneStalePayloadReaderLeases(ctx, now.Add(time.Hour), 10); err != nil || removed != 1 {
		t.Fatalf("prune stale = %d, %v", removed, err)
	}
	object, err := data.GetPayload(ctx, objectID)
	if err != nil || object.ReaderCount != 0 {
		t.Fatalf("reader count = %d, %v", object.ReaderCount, err)
	}
	claimed, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP}, now.Add(2*time.Hour), 10, time.Minute)
	if err != nil || len(claimed) != 1 || claimed[0].ObjectID != objectID {
		t.Fatalf("claim after prune = %#v, %v", claimed, err)
	}
}

// Cleanup is bound to the destination the rows were written for; another
// bucket/prefix must never be expired, claimed or tombstoned by this config.
func TestPayloadCleanupIsBoundToItsDestination(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	const destinationA = "bucket-a|endpoint|relay"
	const destinationB = "bucket-b|endpoint|relay"
	objectA := "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	objectB := "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	reserveReadyPayload(t, data, ctx, objectA, store.ObjectBackendS3, destinationA, now)
	reserveReadyPayload(t, data, ctx, objectB, store.ObjectBackendS3, destinationB, now)

	scopeA := store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: destinationA}
	expired, err := data.ExpirePayloads(ctx, scopeA, now.Add(2*time.Hour), 10)
	if err != nil || len(expired) != 1 || expired[0].ObjectID != objectA {
		t.Fatalf("expire = %#v, %v", expired, err)
	}
	other, err := data.GetPayload(ctx, objectB)
	if err != nil || other.State != store.PayloadReady {
		t.Fatalf("foreign destination was mutated: %#v, %v", other, err)
	}
	claimed, err := data.ClaimPayloadCleanup(ctx, scopeA, now.Add(2*time.Hour), 10, time.Minute)
	if err != nil || len(claimed) != 1 || claimed[0].ObjectID != objectA {
		t.Fatalf("claim = %#v, %v", claimed, err)
	}
	if _, err := data.MarkPayloadDeleted(ctx, objectA, now.Add(2*time.Hour)); err != nil {
		t.Fatalf("mark deleted: %v", err)
	}
	if count, err := data.DeletePayloadTombstones(ctx, scopeA, now.Add(3*time.Hour), 10); err != nil || count != 1 {
		t.Fatalf("tombstones = %d, %v", count, err)
	}
	if _, err := data.GetPayload(ctx, objectB); err != nil {
		t.Fatalf("foreign destination row disappeared: %v", err)
	}
}
