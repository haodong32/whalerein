package s3payload_test

import (
	"context"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/access/internal/s3payload"
)

func TestStatReadsOnlyProviderMetadata(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(21, body)
	if _, err := f.finish(21, f.results(grants, body)); err != nil {
		t.Fatalf("finish: %v", err)
	}

	headBefore, getBefore := f.fake.readCounts()
	length, found, err := f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || !found || length != int64(len(body)) {
		t.Fatalf("stat = %d %v %v", length, found, err)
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
	length, found, err = f.service.Stat(context.Background(), objectID(21), f.now)
	if err != nil || found || length != 0 {
		t.Fatalf("hidden stat = %d %v %v", length, found, err)
	}
	f.assertNoSignatureFailures()
}

func TestStatDoesNotReadProvidersForUnpublishedRows(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.reserve(22, body)

	headBefore, getBefore := f.fake.readCounts()
	length, found, err := f.service.Stat(context.Background(), objectID(22), f.now)
	if err != nil || found || length != 0 {
		t.Fatalf("reserved stat = %d %v %v", length, found, err)
	}
	headAfter, getAfter := f.fake.readCounts()
	if headAfter != headBefore || getAfter != getBefore {
		t.Fatal("an unpublished row reached the provider")
	}

	if _, _, err := f.service.Stat(context.Background(), objectID(23), f.now); !errors.Is(err, s3payload.ErrNotFound) {
		t.Fatalf("unknown stat = %v, want ErrNotFound", err)
	}

	// A published row with no frozen provider key cannot be verified.
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'ready', upload_key = '' WHERE object_id = ?", objectID(22))
	if _, _, err := f.service.Stat(context.Background(), objectID(22), f.now); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("missing upload key = %v, want ErrConflict", err)
	}

	if _, _, err := f.service.Stat(context.Background(), "not-an-object-id", f.now); !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("invalid stat = %v, want ErrInvalid", err)
	}
}
