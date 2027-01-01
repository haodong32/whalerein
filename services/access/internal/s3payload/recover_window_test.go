package s3payload_test

import (
	"bytes"
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestRecoverProtectsReservedUploadUntilPartGrantsExpire is the regression for
// the S3 upload-window mismatch: upload_timeout is shorter than presign_ttl,
// and direct part PUTs never advance the reservation row's updated_at. A
// legitimate multi-part upload whose parts are still inside their grant window
// must stay reserved across a Recover pass, and Finish with the valid receipts
// must publish it.
func TestRecoverProtectsReservedUploadUntilPartGrantsExpire(t *testing.T) {
	f := newFixture(t)
	start := f.now
	part1 := []byte("part-one-ciphertext-body")
	part2 := []byte("part-two-ciphertext-body")
	object, grants := f.reserve(901, part1, part2)
	if len(grants) != 2 {
		t.Fatalf("grants = %d, want 2", len(grants))
	}
	if !grants[0].ExpiresAt.After(start.Add(9 * time.Minute)) {
		t.Fatalf("first part grant expiry = %s, want ~10m presign ttl", grants[0].ExpiresAt.Sub(start))
	}
	if grants[0].ExpiresAt.Sub(start) <= 5*time.Second {
		t.Fatalf("precondition: fixture presign ttl %s must exceed upload_timeout", grants[0].ExpiresAt.Sub(start))
	}
	f.now = start.Add(3 * time.Second)
	parts := make([]s3payload.PartResult, 0, len(grants))
	for index, grant := range grants {
		body := part2
		if index == 0 {
			body = part1
		}
		etag := f.uploadOK(grant, body)
		parts = append(parts, s3payload.PartResult{Number: grant.Number, ETag: etag, Bytes: grant.Bytes})
	}
	// Recover at t+6s, past upload_timeout=5s but well inside the 10m grant window.
	f.now = start.Add(6 * time.Second)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if stored := f.stored(901); stored.State != store.PayloadReserved {
		t.Fatalf("live upload fenced after upload_timeout while grants are valid: state=%s", stored.State)
	}
	// Even later, while the part grants are still valid, Recover must not fence.
	f.now = start.Add(time.Minute)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover inside grant window: %v", err)
	}
	if stored := f.stored(901); stored.State != store.PayloadReserved {
		t.Fatalf("live upload fenced inside grant window: state=%s", stored.State)
	}
	f.now = start.Add(6 * time.Second)
	published, err := f.finish(901, parts)
	if err != nil {
		t.Fatalf("Finish(valid receipts, unexpired grants) = %v; state=%s", err, f.stored(901).State)
	}
	if published.State != store.PayloadReady || published.ObjectID != object.ObjectID {
		t.Fatalf("published object = %+v, want ready %s", published, object.ObjectID)
	}
	plan, err := f.service.Plan(context.Background(), object.ObjectID, f.now)
	if err != nil {
		t.Fatalf("plan after protected upload: %v", err)
	}
	if got := download(t, plan); !bytes.Equal(got, append(append([]byte(nil), part1...), part2...)) {
		t.Fatalf("served ciphertext = %q, want both parts in manifest order", got)
	}
}

// TestRecoverFencesAbandonedUploadAfterGrantWindowAndCleanupReleases proves the
// other half of the fence: once the effective grant window has elapsed, an
// abandoned prepared upload is still fenced, its provider multipart attempt is
// aborted and its charge is released only after confirmed cleanup.
func TestRecoverFencesAbandonedUploadAfterGrantWindowAndCleanupReleases(t *testing.T) {
	f := newFixture(t)
	start := f.now
	part1 := []byte("abandoned-part-one")
	part2 := []byte("abandoned-part-two")
	object, grants := f.reserve(902, part1, part2)
	if len(grants) != 2 {
		t.Fatalf("grants = %d, want 2", len(grants))
	}
	// One part was uploaded, then the client vanished without Finish.
	_ = f.uploadOK(grants[0], part1)
	effectiveWindow := 10 * time.Minute // fixture PresignTTL > UploadTimeout=5s
	f.now = start.Add(effectiveWindow + time.Second)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	stored := f.stored(902)
	if stored.State != store.PayloadExpired {
		t.Fatalf("abandoned upload past effective grant window state = %s, want expired", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes != int64(len(part1)+len(part2)) {
		t.Fatalf("recover released quota before confirmed cleanup: %+v", stats)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != int64(len(part1)+len(part2)) {
		t.Fatalf("cleanup result = %+v, want deleted=1 reclaimed=%d", result, len(part1)+len(part2))
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("abandoned multipart upload survived cleanup: %d", f.fake.uploadCount())
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.ReservedObjects != 0 {
		t.Fatalf("stats after cleanup = %+v, want charge released", stats)
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("abandoned object bytes survived cleanup")
	}
}
