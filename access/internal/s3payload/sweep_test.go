package s3payload_test

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/access/internal/store"
)

// TestSweepAbortsOnlyStaleUnownedMultipartUploads proves the cleanup worker
// aborts provider uploads that no live reservation owns and leaves an active
// upload and a freshly created one alone.
func TestSweepAbortsOnlyStaleUnownedMultipartUploads(t *testing.T) {
	f := newFixture(t)

	// A live reservation protects its own upload even when it is old.
	live, _ := f.reserve(31, []byte("live"))
	// An orphan upload: its durable row is gone, so nothing owns the provider
	// multipart attempt.
	orphan, _ := f.reserve(32, []byte("orphan"))
	f.fake.setUploadInitiated(orphan.UploadID, f.now.Add(-time.Hour))
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'deleted' WHERE object_id = ?", orphan.ObjectID)
	// A fresh upload that is also unowned is younger than the upload timeout
	// and must survive this pass.
	fresh, _ := f.reserve(33, []byte("fresh"))
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'deleted' WHERE object_id = ?", fresh.ObjectID)
	f.fake.setUploadInitiated(live.UploadID, f.now.Add(-time.Hour))

	if _, err := f.service.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup: %v", err)
	}

	if _, ok := f.fake.upload(orphan.UploadID); ok {
		t.Fatal("stale unowned multipart upload survived the sweep")
	}
	if _, ok := f.fake.upload(live.UploadID); !ok {
		t.Fatal("live reservation upload was aborted")
	}
	if _, ok := f.fake.upload(fresh.UploadID); !ok {
		t.Fatal("fresh multipart upload was aborted")
	}
}

// TestRecoverSweepsAbandonedMultipartUploads proves the startup reconciliation
// path also aborts a stale unowned upload.
func TestRecoverSweepsAbandonedMultipartUploads(t *testing.T) {
	f := newFixture(t)
	object, _ := f.reserve(34, []byte("abandoned"))
	f.fake.setUploadInitiated(object.UploadID, f.now.Add(-time.Hour))
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'deleted' WHERE object_id = ?", object.ObjectID)

	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if _, ok := f.fake.upload(object.UploadID); ok {
		t.Fatal("startup sweep did not abort the abandoned upload")
	}
}

// TestCleanupSweepLeavesTombstonedRowsIntact keeps the sweep from releasing
// state the cleanup state machine still owns.
func TestCleanupSweepLeavesTombstonedRowsIntact(t *testing.T) {
	f := newFixture(t)
	object, _ := f.reserve(35, []byte("kept"))
	f.execSQL("UPDATE temporary_ciphertext_objects SET state = 'expired' WHERE object_id = ?", object.ObjectID)
	f.fake.setUploadInitiated(object.UploadID, f.now.Add(-time.Hour))

	if _, err := f.service.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	row, err := f.store.GetPayload(context.Background(), object.ObjectID)
	if err != nil {
		t.Fatal(err)
	}
	if row.State != store.PayloadDeleted {
		t.Fatalf("expired row state = %q, want deleted", row.State)
	}
}
