package store_test

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Retention cleanup must never delete a fence row that a live reservation still
// references: reading the row back as generation zero would make ciphertext the
// Host explicitly fenced readable again. The per-Host cap already preserves
// such rows; the age-based sweep must apply the same guard.
func TestDeleteExpiredAttachmentFencesKeepsAFenceProtectingALiveObject(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	old := now.Add(-31 * 24 * time.Hour)

	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-live", old, 0); err != nil {
		t.Fatal(err)
	}
	// A 40-day reservation made before that fence (so its recorded generation
	// is zero) under a retention longer than the 30-day default fence
	// retention. The object expires eight days from now, while the fence row is
	// already 31 days old and therefore inside the age sweep's cutoff.
	if _, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: "00112233445566778899aabbccddeeff", NodeID: "node-1", OwnerID: "node-1",
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		MessageID: "message-1", Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		Length: 4, ReservedBytes: 4, Digest: make([]byte, 32), ExpiresAt: now.Add(8 * 24 * time.Hour),
		AttachmentScope: "session-live", AttachmentFenceGeneration: 0,
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 1 << 20, MaxNodeBytes: 1 << 20,
		MaxObjects: 8, MaxActiveUploads: 4,
	}); err != nil {
		t.Fatal(err)
	}
	// An old fence with no live object still drains, so the guard does not
	// stop retention progress.
	if _, err := data.BumpAttachmentFence(ctx, "host-2", "session-idle", old, 0); err != nil {
		t.Fatal(err)
	}

	deleted, err := data.DeleteExpiredAttachmentFences(ctx, now.Add(-store.DefaultAttachmentFenceRetention), now)
	if err != nil {
		t.Fatal(err)
	}
	if deleted != 1 {
		t.Fatalf("deleted = %d, want only the unreferenced idle fence", deleted)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-live"); err != nil || generation != 1 {
		t.Fatalf("fence protecting a live object = %d, %v; want 1", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-idle"); err != nil || generation != 0 {
		t.Fatalf("unreferenced old fence = %d, %v; want pruned", generation, err)
	}

	// Advancing the injected clock past the object's expiry makes the fence
	// eligible for pruning without waiting on wall-clock time.
	afterExpiry := now.Add(9 * 24 * time.Hour)
	deleted, err = data.DeleteExpiredAttachmentFences(ctx, afterExpiry.Add(-store.DefaultAttachmentFenceRetention), afterExpiry)
	if err != nil {
		t.Fatal(err)
	}
	if deleted != 1 {
		t.Fatalf("deleted after expiry = %d, want 1", deleted)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-live"); err != nil || generation != 0 {
		t.Fatalf("expired fence = %d, %v; want pruned", generation, err)
	}
}
