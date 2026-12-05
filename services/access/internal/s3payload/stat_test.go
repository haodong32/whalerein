package s3payload_test

import (
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
)

func TestStatReadsOnlyProviderMetadata(t *testing.T) {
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
		t.Fatalf("stat digest = %x, want %x", stat.SHA256, payloadDigest(body))
	}
	headAfter, getAfter := f.fake.readCounts()
	if headAfter != headBefore+1 {
		t.Fatalf("stat issued %d head calls, want 1", headAfter-headBefore)
	}
	if getAfter != getBefore {
		t.Fatalf("stat issued %d object GETs; verify must not download", getAfter-getBefore)
	}

	// A provider-side disappearance is a definitive miss without an error.
	f.fake.setHideObject(true)
	stat, err = f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || stat.Found || stat.Length != 0 {
		t.Fatalf("hidden stat = %+v %v", stat, err)
	}
	f.assertNoSignatureFailures()
}

// TestStatReportsAndRejectsProviderContentMetadata proves the S3 adapter reads
// the ciphertext digest recorded at upload and reports an absent digest as
// unverifiable rather than inventing a match.
func TestStatReportsAndRejectsProviderContentMetadata(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	object, grants := f.reserve(24, body)
	if _, err := f.finish(24, f.results(grants, body)); err != nil {
		t.Fatalf("finish: %v", err)
	}
	key := object.UploadKey

	stat, err := f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("stat = %+v %v", stat, err)
	}

	// COS may echo custom metadata only as x-cos-meta-*, which the AWS SDK does
	// not deserialize into Metadata; the adapter must still read it.
	f.fake.setCOSOnlyMetadata(true)
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || !bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("cos metadata stat = %+v %v", stat, err)
	}
	f.fake.setCOSOnlyMetadata(false)

	f.fake.setOmitMetadata(true)
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || len(stat.SHA256) != 0 {
		t.Fatalf("metadata-free stat = %+v %v", stat, err)
	}
	f.fake.setOmitMetadata(false)

	// A metadata digest that disagrees with the reservation is still reported
	// verbatim; the relay, not the adapter, decides that it is a mismatch.
	f.fake.setMetadataDigest(key, strings.Repeat("00", 32))
	stat, err = f.service.Stat(context.Background(), objectID(24), f.now)
	if err != nil || !stat.Found || bytes.Equal(stat.SHA256, payloadDigest(body)) {
		t.Fatalf("rewritten metadata stat = %+v %v", stat, err)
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
