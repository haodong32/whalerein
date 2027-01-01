package s3payload_test

import (
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// wrongBytesUpload reserves the legit digest for a same-length evil body,
// declares the caller-chosen part MD5s over the evil bytes and uploads them.
// The fake provider accepts the parts and Complete, and Access's own
// upload-time metadata still names the legit reserved digest.
func wrongBytesUpload(t *testing.T, f *fixture, seed int) (store.PayloadObject, []s3payload.PartResult) {
	t.Helper()
	legit := []byte("AAAAAAAAAAAAAAAA")
	evil := []byte("BBBBBBBBBBBBBBBB")
	reservedDigest := payloadDigest(legit)
	in := f.reserveInput(seed, legit)
	in.Digest = reservedDigest
	object, grants, err := f.service.Reserve(context.Background(), in, partsOf(evil), f.limits())
	if err != nil {
		t.Fatalf("reserve: %v", err)
	}
	if len(grants) != 1 {
		t.Fatalf("grants = %d, want 1", len(grants))
	}
	etag := f.uploadOK(grants[0], evil)
	return object, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(evil))}}
}

// TestFinishRejectsWrongStoredBytesDespiteSelfAttestedMetadata is the
// regression for S3-2: the provider's HeadObject metadata still contains the
// reserved digest written by Access at CreateMultipartUpload, but the actual
// stored bytes hash differently. Finish must stream/hash the real bytes and
// reject publication; the row is fenced for cleanup and never planned/served.
func TestFinishRejectsWrongStoredBytesDespiteSelfAttestedMetadata(t *testing.T) {
	f := newFixture(t)
	object, parts := wrongBytesUpload(t, f, 905)

	if _, err := f.finish(905, parts); !errors.Is(err, s3payload.ErrFailed) {
		t.Fatalf("Finish(wrong stored bytes, self-attested metadata) = %v, want ErrFailed", err)
	}
	if stored := f.stored(905); stored.State != store.PayloadExpired {
		t.Fatalf("row after rejected wrong content = %s, want expired (fenced for cleanup)", stored.State)
	}
	if _, err := f.service.Plan(context.Background(), object.ObjectID, f.now); !errors.Is(err, s3payload.ErrExpired) {
		t.Fatalf("wrong content was plannable: %v", err)
	}
	stat, err := f.service.Stat(context.Background(), object.ObjectID, f.now)
	if err != nil || stat.Found {
		t.Fatalf("expired wrong content stat = %+v, %v; want not found", stat, err)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 {
		t.Fatalf("cleanup result = %+v, want deleted=1", result)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("wrong-content multipart upload survived cleanup: %d", f.fake.uploadCount())
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("wrong-content object bytes survived cleanup")
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.ReadyObjects != 0 {
		t.Fatalf("stats after wrong-content cleanup = %+v, want no ready object and charge released", stats)
	}
}

// TestRecoverRefusesToPublishWrongStoredBytes covers the reconciliation path:
// an ambiguous Complete leaves the row reserved; Recover then finds a completed
// provider object with matching self-attested metadata and length but wrong
// actual bytes. Recover must not publish it and must schedule confirmed
// cleanup instead.
func TestRecoverRefusesToPublishWrongStoredBytes(t *testing.T) {
	f := newFixture(t)
	object, parts := wrongBytesUpload(t, f, 906)
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(906, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("ambiguous finish = %v, want ErrPending", err)
	}
	if stored := f.stored(906); stored.State != store.PayloadReserved {
		t.Fatalf("ambiguous finish changed state to %s", stored.State)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if stored := f.stored(906); stored.State != store.PayloadExpired {
		t.Fatalf("Recover published or left reserved wrong content: state=%s", stored.State)
	}
	if stats := f.stats(); stats.ReadyObjects != 0 {
		t.Fatalf("Recover published wrong content: stats=%+v", stats)
	}
	if _, err := f.service.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("recovered wrong-content upload survived cleanup: %d", f.fake.uploadCount())
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("recovered wrong-content bytes survived cleanup")
	}
	if stats := f.stats(); stats.ChargedBytes != 0 {
		t.Fatalf("charge retained after wrong-content cleanup: %+v", stats)
	}
}

// TestFinishTrustsActualBytesOverCorruptUploadMetadata proves the converse:
// when the stored bytes are exactly the reserved ciphertext, stale or corrupted
// upload-time metadata cannot block publication, and Stat still reports the
// actual stored digest rather than the metadata value.
func TestFinishTrustsActualBytesOverCorruptUploadMetadata(t *testing.T) {
	f := newFixture(t)
	body := []byte("actual-ciphertext")
	object, grants := f.reserve(907, body)
	f.fake.setMetadataDigest(object.UploadKey, strings.Repeat("00", 32))
	etag := f.uploadOK(grants[0], body)
	published, err := f.finish(907, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}})
	if err != nil {
		t.Fatalf("Finish(actual bytes match reservation, corrupt metadata) = %v, want nil", err)
	}
	if published.State != store.PayloadReady || !bytes.Equal(published.Digest, payloadDigest(body)) {
		t.Fatalf("published object = %+v, want ready with reserved digest", published)
	}
	stat, err := f.service.Stat(context.Background(), object.ObjectID, f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("stat = %+v, %v; want actual stored digest %x", stat, err, payloadDigest(body))
	}
}

// TestContentReadFailureStaysPendingThenRecoverPublishes covers the provider
// read-failure branches of content verification: after Complete, a failed
// authenticated GET keeps the reservation pending (never published on a guess
// and never fenced on an unproven outcome); Stat reports ErrUnavailable; Recover
// keeps the row reserved while the read fails and publishes once it succeeds.
// Note: the upload-time self-attested metadata matches the reservation here;
// only the actual-byte read fails.
func TestContentReadFailureStaysPendingThenRecoverPublishes(t *testing.T) {
	f := newFixture(t)
	body := []byte("read-failure-ciphertext")
	object, grants := f.reserve(908, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}}
	f.fake.setFailure(&f.fake.failGet, true)
	if _, err := f.finish(908, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("Finish with failing content read = %v, want ErrPending", err)
	}
	if stored := f.stored(908); stored.State != store.PayloadReserved {
		t.Fatalf("content read failure changed row state to %s, want reserved", stored.State)
	}
	if err := f.service.Recover(context.Background()); err == nil {
		t.Fatal("Recover hid a content read failure")
	}
	if stored := f.stored(908); stored.State != store.PayloadReserved {
		t.Fatalf("Recover fenced a row whose content read failed: state=%s", stored.State)
	}
	f.fake.setFailure(&f.fake.failGet, false)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("Recover after content read recovered: %v", err)
	}
	if stored := f.stored(908); stored.State != store.PayloadReady {
		t.Fatalf("row after successful Recover content verification = %s, want ready", stored.State)
	}
	if stats := f.stats(); stats.ReadyObjects != 1 || stats.ChargedBytes == 0 {
		t.Fatalf("stats after recovered publication = %+v", stats)
	}
	// On a cold cache (after restart), Stat hashes the actual bytes: a failing
	// content GET is unavailable (never a fabricated digest), and recovers to
	// the real digest.
	f.restartService()
	f.fake.setFailure(&f.fake.failGet, true)
	if _, err := f.service.Stat(context.Background(), object.ObjectID, f.now); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("Stat with failing content read = %v, want ErrUnavailable", err)
	}
	f.fake.setFailure(&f.fake.failGet, false)
	stat, err := f.service.Stat(context.Background(), object.ObjectID, f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("Stat after content read recovered = %+v, %v", stat, err)
	}
}

// TestStatReportsMissingWhenObjectVanishesBetweenHeadAndContentRead covers the
// race where HeadObject sees the object but it disappears before the content
// GET: Stat answers Found=false (missing) rather than an unavailable error.
func TestStatReportsMissingWhenObjectVanishesBetweenHeadAndContentRead(t *testing.T) {
	f := newFixture(t)
	body := []byte("vanishing-object")
	object, grants := f.reserve(909, body)
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(909, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	key := object.UploadKey
	f.restartService()
	f.fake.setHeadHook(func() { f.fake.removeObject(key) })
	stat, err := f.service.Stat(context.Background(), object.ObjectID, f.now)
	f.fake.setHeadHook(nil)
	if err != nil || stat.Found || stat.Length != 0 || len(stat.SHA256) != 0 {
		t.Fatalf("Stat after object vanished between Head and GET = %+v, %v; want missing", stat, err)
	}
}

// TestFinishRetryAfterLostResponseRejectsWrongStoredBytes covers the
// reconcileAfterMissingUpload definitive-mismatch branch: the first Complete
// commits wrong bytes but loses its response; retrying Finish lands on
// NoSuchUpload, finds the completed provider object, hashes its actual bytes,
// rejects them, and fences the row for confirmed cleanup.
func TestFinishRetryAfterLostResponseRejectsWrongStoredBytes(t *testing.T) {
	f := newFixture(t)
	object, parts := wrongBytesUpload(t, f, 910)
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(910, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("ambiguous finish = %v, want ErrPending", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	if _, err := f.finish(910, parts); !errors.Is(err, s3payload.ErrFailed) {
		t.Fatalf("Finish retry after lost response with wrong bytes = %v, want ErrFailed", err)
	}
	if stored := f.stored(910); stored.State != store.PayloadExpired {
		t.Fatalf("row after rejected retry = %s, want expired", stored.State)
	}
	if _, err := f.service.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("rejected retry upload survived cleanup: %d", f.fake.uploadCount())
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("rejected retry wrong bytes survived cleanup")
	}
}

// TestFinishRetryAfterLostResponseWithContentReadFailureStaysPending covers
// the reconcileAfterMissingUpload non-definitive read-failure branch: the retry
// lands on NoSuchUpload, finds the completed object, but the content GET fails;
// the row stays reserved and Recover publishes once reads recover.
func TestFinishRetryAfterLostResponseWithContentReadFailureStaysPending(t *testing.T) {
	f := newFixture(t)
	body := []byte("retry-read-failure")
	object, grants := f.reserve(911, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}}
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(911, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("ambiguous finish = %v, want ErrPending", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	f.fake.setFailure(&f.fake.failGet, true)
	if _, err := f.finish(911, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("retry with failing content read = %v, want ErrPending", err)
	}
	if stored := f.stored(911); stored.State != store.PayloadReserved {
		t.Fatalf("read failure during retry changed state to %s, want reserved", stored.State)
	}
	f.fake.setFailure(&f.fake.failGet, false)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if stored := f.stored(911); stored.State != store.PayloadReady {
		t.Fatalf("row after recovered retry = %s, want ready", stored.State)
	}
	if stat, err := f.service.Stat(context.Background(), object.ObjectID, f.now); err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("stat after recovered retry = %+v, %v", stat, err)
	}
}
