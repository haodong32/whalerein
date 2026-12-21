package s3payload_test

import (
	"context"
	"encoding/xml"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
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

// SweepIncompleteUploads receives an explicit clock; live-reservation
// ownership must be evaluated at that same instant. Using the service clock
// instead can treat an unexpired live reservation as expired at the passed
// instant and abort its provider upload.
func TestSweepUsesItsExplicitNowForLiveReservationOwnership(t *testing.T) {
	f := newFixture(t)
	original := f.now
	live, _ := f.reserve(31, []byte("live"))
	f.fake.setUploadInitiated(live.UploadID, original.Add(-time.Hour))
	// The service clock is far ahead, while the sweep's explicit now still sees
	// the reservation as live.
	f.now = original.Add(2 * time.Hour)
	explicitNow := original.Add(10 * time.Minute)

	swept, err := f.service.SweepIncompleteUploads(context.Background(), explicitNow)
	if err != nil {
		t.Fatalf("sweep: %v", err)
	}
	if swept != 0 {
		t.Fatalf("swept = %d, want 0", swept)
	}
	if _, ok := f.fake.upload(live.UploadID); !ok {
		t.Fatal("a live reserved upload was aborted using the wrong clock")
	}
}

// A live reservation beyond the bounded reconciliation page must still protect
// its provider upload. The incomplete-upload sweep owns a complete live set;
// using a capped sample would abort an active upload under a large backlog of
// expired rows.
func TestSweepProtectsLiveUploadBeyondTheReconciliationPage(t *testing.T) {
	f := newFixture(t)
	limits := store.PayloadLimits{
		MaxObjectBytes:   1 << 20,
		MaxHostBytes:     1 << 30,
		MaxNodeBytes:     1 << 30,
		MaxObjects:       1000,
		MaxActiveUploads: 1000,
	}
	var live store.PayloadObject
	for index := 0; index < 501; index++ {
		object, _, err := f.service.Reserve(
			context.Background(),
			f.reserveInput(1000+index, []byte("x")),
			partsOf([]byte("x")),
			limits,
		)
		if err != nil {
			t.Fatalf("reserve %d: %v", index, err)
		}
		live = object
	}
	// The first 500 rows fill the bounded reconciliation page with expired
	// rows; the newest live row is outside it.
	f.execSQL(
		"UPDATE temporary_ciphertext_objects SET state = 'expired' WHERE object_id <> ?",
		live.ObjectID,
	)
	f.fake.mu.Lock()
	for _, upload := range f.fake.uploads {
		upload.initiated = f.now.Add(-time.Hour)
	}
	f.fake.mu.Unlock()

	swept, err := f.service.SweepIncompleteUploads(context.Background(), f.now)
	if err != nil {
		t.Fatalf("sweep: %v", err)
	}
	if swept != 500 {
		t.Fatalf("swept = %d, want 500 expired uploads", swept)
	}
	if _, ok := f.fake.upload(live.UploadID); !ok {
		t.Fatal("a live reservation outside the reconciliation page was aborted")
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

// A failed abort must not prevent cleanup of a different upload. The sweep
// reports both failed operations while preserving the count of confirmed work.
func TestSweepContinuesAfterAbortFailureAndFollowsProviderCursor(t *testing.T) {
	ctx := context.Background()
	storage, _ := storetest.NewSQLite(t)
	now := time.Unix(1_800_000_000, 0).UTC()
	old := now.Add(-time.Hour).Format(time.RFC3339)
	type providerCalls struct{ firstPage, nextPage, aborted, denied int }
	var calls providerCalls
	var mu sync.Mutex

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		query := r.URL.Query()
		switch {
		case r.Method == http.MethodGet && query.Has("uploads"):
			if query.Get("prefix") != "relay/" {
				t.Errorf("unexpected prefix %q", query.Get("prefix"))
			}
			if query.Get("key-marker") == "" {
				calls.firstPage++
				w.Header().Set("Content-Type", "application/xml")
				_ = xml.NewEncoder(w).Encode(listUploadsResult{
					Bucket: "test-bucket", IsTruncated: true, NextKeyMarker: "relay/next", NextUploadIDMarker: "cursor",
					Uploads: []listUpload{
						{Key: "relay/undated", UploadID: "skip"},
						{Key: "relay/denied", UploadID: "denied", Initiated: old},
						{Key: "relay/aborted", UploadID: "aborted", Initiated: old},
					},
				})
				return
			}
			calls.nextPage++
			if query.Get("key-marker") != "relay/next" || query.Get("upload-id-marker") != "cursor" {
				t.Error("provider cursor did not survive pagination")
			}
			writeS3Error(w, http.StatusForbidden, "AccessDenied")
		case r.Method == http.MethodDelete && query.Get("uploadId") == "aborted":
			calls.aborted++
			w.WriteHeader(http.StatusNoContent)
		case r.Method == http.MethodDelete && query.Get("uploadId") == "denied":
			calls.denied++
			writeS3Error(w, http.StatusForbidden, "AccessDenied")
		default:
			t.Error("provider received an unexpected sweep operation")
			writeS3Error(w, http.StatusBadRequest, "InvalidRequest")
		}
	}))
	defer server.Close()
	service, err := s3payload.New(ctx, s3payload.Config{
		Endpoint: server.URL, Bucket: "test-bucket", Region: "us-east-1", Prefix: "relay",
		AccessKeyID: "fixture", SecretAccessKey: "fixture",
		ForcePathStyle: true, PresignTTL: time.Minute, Now: func() time.Time { return now },
	}, storage, nil)
	if err != nil {
		t.Fatal(err)
	}
	swept, err := service.SweepIncompleteUploads(ctx, time.Time{})
	if swept != 1 || !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("sweep = %d, %v, want one confirmed abort and an unavailable error", swept, err)
	}
	mu.Lock()
	defer mu.Unlock()
	if calls != (providerCalls{firstPage: 1, nextPage: 1, aborted: 1, denied: 1}) {
		t.Fatalf("provider calls = %+v", calls)
	}
}
