package store_test

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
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
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "", now, 0); err == nil {
		t.Fatal("empty scope was accepted")
	}

	for want := int64(1); want <= 3; want++ {
		got, err := data.BumpAttachmentFence(ctx, "host-1", "session-a", now, 0)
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

// TestDeleteExpiredAttachmentFencesPrunesOnlyOldRows proves retention cleanup
// removes fence rows older than the cutoff without touching a live scope.
func TestDeleteExpiredAttachmentFencesPrunesOnlyOldRows(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	old := now.Add(-31 * 24 * time.Hour)
	recent := now.Add(-time.Hour)

	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-old", old, 0); err != nil {
		t.Fatal(err)
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-2", "session-old-other", old.Add(-24*time.Hour), 0); err != nil {
		t.Fatal(err)
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-recent", recent, 0); err != nil {
		t.Fatal(err)
	}

	deleted, err := data.DeleteExpiredAttachmentFences(ctx, now.Add(-store.DefaultAttachmentFenceRetention), now)
	if err != nil || deleted != 2 {
		t.Fatalf("prune = %d, %v, want 2", deleted, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-old"); err != nil || generation != 0 {
		t.Fatalf("old fence survived: %d, %v", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-old-other"); err != nil || generation != 0 {
		t.Fatalf("old fence on another host survived: %d, %v", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-recent"); err != nil || generation != 1 {
		t.Fatalf("recent fence = %d, %v, want 1", generation, err)
	}

	if _, err := data.DeleteExpiredAttachmentFences(ctx, time.Time{}, now); err == nil {
		t.Fatal("zero retention cutoff was accepted")
	}
}

// TestAttachmentFencePerHostCapEvictsOldest keeps one Host from growing the
// table without bound while preserving the newest generations and every other
// Host's rows.
func TestAttachmentFencePerHostCapEvictsOldest(t *testing.T) {
	data, ctx := openSQLite(t)
	base := time.Now().UTC().Add(-time.Hour)
	const maxPerHost = 2

	// session-a is bumped three times and becomes the oldest row; session-b is
	// bumped twice and is newer; session-c is the newest.
	for i := 0; i < 3; i++ {
		if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-a", base.Add(time.Duration(i)*time.Minute), maxPerHost); err != nil {
			t.Fatal(err)
		}
	}
	for i := 3; i < 5; i++ {
		if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-b", base.Add(time.Duration(i)*time.Minute), maxPerHost); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-c", base.Add(5*time.Minute), maxPerHost); err != nil {
		t.Fatal(err)
	}

	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-a"); err != nil || generation != 0 {
		t.Fatalf("oldest fence = %d, %v, want evicted", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-b"); err != nil || generation != 2 {
		t.Fatalf("newest surviving generation = %d, %v, want 2", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-c"); err != nil || generation != 1 {
		t.Fatalf("new fence = %d, %v, want 1", generation, err)
	}

	// A second Host keeps its own independent cap and rows.
	if _, err := data.BumpAttachmentFence(ctx, "host-2", "session-a", base, maxPerHost); err != nil {
		t.Fatal(err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-a"); err != nil || generation != 1 {
		t.Fatalf("foreign host fence = %d, %v, want 1", generation, err)
	}

	// The explicit trim applies the same cap on demand.
	if _, err := data.TrimAttachmentFences(ctx, "host-1", 1); err != nil {
		t.Fatal(err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-b"); err != nil || generation != 0 {
		t.Fatalf("trimmed fence = %d, %v, want evicted", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-c"); err != nil || generation != 1 {
		t.Fatalf("newest fence after trim = %d, %v, want 1", generation, err)
	}
}

// TestTrimAttachmentFencesRejectsAnEmptyHost keeps a malformed call from
// deleting every Host's rows.
func TestTrimAttachmentFencesRejectsAnEmptyHost(t *testing.T) {
	data, ctx := openSQLite(t)
	if _, err := data.TrimAttachmentFences(ctx, "", 1); err == nil {
		t.Fatal("empty host id was accepted")
	}
}

// TestAttachmentFenceCapKeepsFencesThatProtectLiveObjects keeps the per-Host
// cap from resurrecting ciphertext: a fence row still referenced by a live
// attachment object must survive eviction, while an unreferenced old row is
// still evicted to bound the table.
func TestAttachmentFenceCapKeepsFencesThatProtectLiveObjects(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	const maxPerHost = 1

	// session-live is fenced, then an object reserved before that fence is
	// still live. Evicting the row would make the object readable again.
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-live", now.Add(-time.Hour), maxPerHost); err != nil {
		t.Fatal(err)
	}
	if _, err := data.ReservePayload(ctx, store.PayloadReservation{
		ObjectID: "00112233445566778899aabbccddeeff", NodeID: "node-1", OwnerID: "node-1",
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		MessageID: "message-1", Purpose: "PAYLOAD_PURPOSE_ATTACHMENT_PART", PartID: "part-1",
		Length: 4, ReservedBytes: 4, Digest: make([]byte, 32), ExpiresAt: now.Add(time.Hour),
		AttachmentScope: "session-live", AttachmentFenceGeneration: 0,
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 1 << 20, MaxNodeBytes: 1 << 20,
		MaxObjects: 8, MaxActiveUploads: 4,
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-1", "session-new", now, maxPerHost); err != nil {
		t.Fatal(err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-1", "session-live"); err != nil || generation != 1 {
		t.Fatalf("fence protecting a live object = %d, %v; want 1", generation, err)
	}

	// An old fence with no live object is still evicted.
	if _, err := data.BumpAttachmentFence(ctx, "host-2", "session-idle", now.Add(-time.Hour), maxPerHost); err != nil {
		t.Fatal(err)
	}
	if _, err := data.BumpAttachmentFence(ctx, "host-2", "session-newer", now, maxPerHost); err != nil {
		t.Fatal(err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-idle"); err != nil || generation != 0 {
		t.Fatalf("unreferenced oldest fence = %d, %v; want evicted", generation, err)
	}
	if generation, err := data.AttachmentFenceGeneration(ctx, "host-2", "session-newer"); err != nil || generation != 1 {
		t.Fatalf("newest unreferenced fence = %d, %v; want 1", generation, err)
	}
}
