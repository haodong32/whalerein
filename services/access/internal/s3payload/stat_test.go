package s3payload_test

import (
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
)

func TestStatHashesStoredBytesAndReportsProviderMiss(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(21, body)
	if _, err := f.finish(21, f.results(grants, body)); err != nil {
		t.Fatalf("finish: %v", err)
	}

	headBefore, getBefore := f.fake.readCounts()
	stat, err := f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || !stat.Found || stat.Length != int64(len(body)) {
		t.Fatalf("stat = %+v %v", stat, err)
	}
	if !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("stat digest = %x, want actual stored %x", stat.SHA256, payloadDigest(body))
	}
	// Finish already stream-hashed the stored bytes and bound the digest to
	// (key, ETag, length). Stat on the unchanged object uses HeadObject only
	// and avoids a redundant GetObject.
	headAfter, getAfter := f.fake.readCounts()
	if headAfter != headBefore+1 {
		t.Fatalf("warm stat issued %d head calls, want 1", headAfter-headBefore)
	}
	if getAfter != getBefore {
		t.Fatalf("warm stat issued %d object GETs, want 0 (ETag cache hit)", getAfter-getBefore)
	}

	// After a process restart (cold verified cache), Stat falls back to
	// streaming and hashing the actual bytes once, then caches that ETag.
	f.restartService()
	headBefore, getBefore = f.fake.readCounts()
	stat, err = f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("cold stat = %+v %v", stat, err)
	}
	headAfter, getAfter = f.fake.readCounts()
	if headAfter != headBefore+1 || getAfter != getBefore+1 {
		t.Fatalf("cold stat issued head=%d get=%d, want 1/1", headAfter-headBefore, getAfter-getBefore)
	}
	headBefore, getBefore = f.fake.readCounts()
	stat, err = f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("re-warmed stat = %+v %v", stat, err)
	}
	headAfter, getAfter = f.fake.readCounts()
	if headAfter != headBefore+1 || getAfter != getBefore {
		t.Fatalf("re-warmed stat issued head=%d get=%d, want 1/0", headAfter-headBefore, getAfter-getBefore)
	}

	// A provider-side disappearance is a definitive miss without an error.
	f.fake.setHideObject(true)
	stat, err = f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || stat.Found || stat.Length != 0 {
		t.Fatalf("hidden stat = %+v %v", stat, err)
	}
	f.assertNoSignatureFailures()
}

// TestStatReportsActualStoredDigestNotSelfAttestedMetadata proves Stat reports
// the SHA-256 of the bytes the provider actually serves. Removing, rewriting
// or COS-prefixing the Access-written upload metadata no longer changes or
// hides the reported digest, and same-length provider-side corruption is
// surfaced verbatim so relay.Verify rejects it.
func TestStatReportsActualStoredDigestNotSelfAttestedMetadata(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	object, grants := f.reserve(24, body)
	if _, err := f.finish(24, f.results(grants, body)); err != nil {
		t.Fatalf("finish: %v", err)
	}
	key := object.UploadKey
	actualDigest := payloadDigest(body)

	stat, err := f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, actualDigest) {
		t.Fatalf("stat = %+v %v", stat, err)
	}

	// COS may echo custom metadata only as x-cos-meta-*; metadata is no longer
	// part of content proof, so the actual stored digest is reported either way.
	f.fake.setCOSOnlyMetadata(true)
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, actualDigest) {
		t.Fatalf("cos metadata stat = %+v %v", stat, err)
	}
	f.fake.setCOSOnlyMetadata(false)

	f.fake.setOmitMetadata(true)
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, actualDigest) {
		t.Fatalf("metadata-free stat = %+v %v", stat, err)
	}
	f.fake.setOmitMetadata(false)

	// Rewritten self-attested metadata cannot mask the actual bytes.
	f.fake.setMetadataDigest(key, strings.Repeat("00", 32))
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, actualDigest) {
		t.Fatalf("rewritten metadata stat = %+v %v", stat, err)
	}

	// Same-length provider-side corruption is reported as the actual stored
	// digest, which differs from the reserved one, so Verify rejects it.
	corrupt := []byte("HELLO")
	f.fake.setObjectBody(key, corrupt)
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || stat.Length != int64(len(corrupt)) {
		t.Fatalf("corrupted stat = %+v %v", stat, err)
	}
	if !bytes.Equal(stat.SHA256, payloadDigest(corrupt)) || bytes.Equal(stat.SHA256, actualDigest) {
		t.Fatalf("corrupted stat digest = %x, want actual stored %x (reserved %x)", stat.SHA256, payloadDigest(corrupt), actualDigest)
	}
}

func TestStatDoesNotReadProvidersForUnpublishedRows(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.reserve(22, body)

	headBefore, getBefore := f.fake.readCounts()
	stat, err := f.service.Stat(context.Background(), objectID(22), f.now)
	if err != nil || stat.Found || stat.Length != 0 {
		t.Fatalf("reserved stat = %+v %v", stat, err)
	}
	headAfter, getAfter := f.fake.readCounts()
	if headAfter != headBefore || getAfter != getBefore {
		t.Fatal("an unpublished row reached the provider")
	}

	if _, err := f.service.Stat(context.Background(), objectID(23), f.now); !errors.Is(err, s3payload.ErrNotFound) {
		t.Fatalf("unknown stat = %v, want ErrNotFound", err)
	}

	// A published row with no frozen provider key cannot be verified.
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'ready', upload_key = '' WHERE object_id = ?", objectID(22))
	if _, err := f.service.Stat(context.Background(), objectID(22), f.now); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("missing upload key = %v, want ErrConflict", err)
	}

	if _, err := f.service.Stat(context.Background(), "not-an-object-id", f.now); !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("invalid stat = %v, want ErrInvalid", err)
	}
}
