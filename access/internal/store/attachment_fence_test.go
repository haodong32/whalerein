package store_test

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/access/internal/store"
)

// TestAttachmentFenceIsAtomicAndPersisted proves the Host-scoped generation is
// absent before the first fence, strictly increasing afterwards, and stored on
// the attachment object alongside its scope.
func TestAttachmentFenceIsAtomicAndPersisted(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()

	generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-a")
	if err != nil || generation != 0 {
		t.Fatalf("initial generation = %d, %v", generation, err)
	}
	if _, err := data.AttachmentFenceGeneration(ctx, "", "session-a"); err == nil {
		t.Fatal("empty host id was accepted")
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "", now); err == nil {
		t.Fatal("empty scope was accepted")
	}

	for want := int64(1); want <= 3; want++ {
		got, err := data.BumpAttachmentFence(ctx, "host-1", "session-a", now)
		if err != nil || got != want {
			t.Fatalf("bump = %d, %v, want %d", got, err, want)
		}
	}
	generation, err = data.AttachmentFenceGeneration(ctx, "host-1", "session-a")
	if err != nil || generation != 3 {
		t.Fatalf("read after bumps = %d, %v", generation, err)
	}
	// Another Host or scope has an independent counter.
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-a"); err != nil || generation != 0 {
		t.Fatalf("foreign host generation = %d, %v", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-b"); err != nil || generation != 0 {
		t.Fatalf("foreign scope generation = %d, %v", generation, err)
	}

	digest := make([]byte, 32)
	object, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: "0123456789abcdef0123456789abcdef", NodeID: "node-1", OwnerID: "node-1",
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		MessageID: "message-1", Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		Length: 4, ReservedBytes: 4, Digest: digest, ExpiresAt: now.Add(time.Hour),
		AttachmentScope: "session-a", AttachmentFenceGeneration: 3,
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 1 << 20, MaxNodeBytes: 1 << 20,
		MaxObjects: 8, MaxActiveUploads: 4,
	})
	if err != nil {
		t.Fatalf("reserve: %v", err)
	}
	if object.Object.AttachmentScope != "session-a" || object.Object.AttachmentFenceGeneration != 3 {
		t.Fatalf("stored scope/generation = %q/%d", object.Object.AttachmentScope, object.Object.AttachmentFenceGeneration)
	}
	stored, err := data.GetPayload(ctx, "0123456789abcdef0123456789abcdef")
	if err != nil || stored.AttachmentScope != "session-a" || stored.AttachmentFenceGeneration != 3 {
		t.Fatalf("read back = %#v, %v", stored, err)
	}
}

// TestAttachmentFenceRejectsNegativeGeneration keeps a corrupt or malicious
// reservation from looking older than every fence.
func TestAttachmentFenceRejectsNegativeGeneration(t *testing.T) {
	data, ctx := openSQLite(t)
	_, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: "fedcba9876543210fedcba9876543210", NodeID: "node-1", OwnerID: "node-1",
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		MessageID: "message-1", Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		Length: 4, ReservedBytes: 4, Digest: make([]byte, 32), ExpiresAt: time.Now().UTC().Add(time.Hour),
		AttachmentScope: "session-a", AttachmentFenceGeneration: -1,
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 1 << 20, MaxNodeBytes: 1 << 20,
		MaxObjects: 8, MaxActiveUploads: 4,
	})
	if err == nil {
		t.Fatal("negative fence generation was accepted")
	}
}

// TestReleaseHostSignatureAllowsBoundedRetry proves the explicit release makes
// one consumed signature usable again, which is the mechanism a relay retry
// relies on after a transient store failure.
func TestReleaseHostSignatureAllowsBoundedRetry(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	hash := make([]byte, 32)
	hash[0] = 1
	consumed, err := data.ConsumeHostSignature(ctx, hash, "host-1", "whalerein/v1/relay|reserve", "device-1", now.UnixMilli(), now)
	if err != nil || !consumed {
		t.Fatalf("first consume = %v, %v", consumed, err)
	}
	consumed, err = data.ConsumeHostSignature(ctx, hash, "host-1", "whalerein/v1/relay|reserve", "device-1", now.UnixMilli(), now)
	if err != nil || consumed {
		t.Fatalf("replayed consume = %v, %v", consumed, err)
	}
	if err := data.ReleaseHostSignature(ctx, hash); err != nil {
		t.Fatal(err)
	}
	consumed, err = data.ConsumeHostSignature(ctx, hash, "host-1", "whalerein/v1/relay|reserve", "device-1", now.UnixMilli(), now)
	if err != nil || !consumed {
		t.Fatalf("consume after release = %v, %v", consumed, err)
	}
	if err := data.ReleaseHostSignature(ctx, []byte("short")); err == nil {
		t.Fatal("short signature hash was accepted")
	}
}
