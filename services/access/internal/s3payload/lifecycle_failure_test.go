package s3payload_test

// These tests pin the failure gaps that a successful multipart round-trip does
// not exercise: a rejected part PUT, a Finish that omits part of the frozen
// manifest, an object beyond the configured limit, quoted provider ETags and the
// single-key deletion used by retention cleanup.

import (
	"bytes"
	"context"
	"errors"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestPartUploadFailureLeavesReservationUnreadyAndRetrySucceeds(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	object, grants := f.reserve(60, bodies...)

	f.fake.setFailure(&f.fake.failPart, true)
	response, err := f.upload(grants[0], bodies[0])
	if err != nil {
		t.Fatalf("failed part upload: %v", err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusInternalServerError {
		t.Fatalf("part failure status = %d", response.StatusCode)
	}

	stored := f.stored(60)
	if stored.State != store.PayloadReserved || stored.ReadyAt != nil {
		t.Fatalf("failed part published the reservation: %+v", stored)
	}
	if stats := f.stats(); stats.ReadyObjects != 0 || stats.ActiveUploads != 1 {
		t.Fatalf("failed part changed ready state: %+v", stats)
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("failed part created a provider object")
	}
	if f.fake.uploadCount() != 1 {
		t.Fatalf("failed part lost the multipart upload: %d", f.fake.uploadCount())
	}

	// A retry of the same part must still be able to complete the reservation.
	f.fake.setFailure(&f.fake.failPart, false)
	results := f.results(grants, bodies...)
	ready, err := f.finish(60, results)
	if err != nil {
		t.Fatalf("finish after retrying the part: %v", err)
	}
	if ready.State != store.PayloadReady || ready.Length != int64(len(bodies[0])+len(bodies[1])) {
		t.Fatalf("retry did not publish: %+v", ready)
	}
	f.assertNoSignatureFailures()
}

func TestPartUploadNetworkFailureThenAbortLeavesNoOrphan(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	object, grants := f.reserve(61, bodies...)

	f.fake.setFailure(&f.fake.partHangup, true)
	if _, err := f.upload(grants[0], bodies[0]); err == nil {
		t.Fatal("part upload over a dropped connection reported success")
	}
	if stored := f.stored(61); stored.State != store.PayloadReserved || stored.ReadyAt != nil {
		t.Fatalf("network failure published the reservation: %+v", stored)
	}

	f.fake.setFailure(&f.fake.partHangup, false)
	if err := f.service.Cancel(context.Background(), objectID(61), f.now); err != nil {
		t.Fatalf("cancel after failed part: %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatal("abort left a multipart upload behind")
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("aborted object left a provider object behind")
	}
	if _, _, aborts, _ := f.fake.counters(); aborts == 0 {
		t.Fatal("cancel did not attempt a multipart abort")
	}
	if stored := f.stored(61); stored.State != store.PayloadDeleted {
		t.Fatalf("cancelled object state = %s", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.PendingCleanup != 0 {
		t.Fatalf("abort released accounting differently: %+v", stats)
	}
}

func TestFinishWithMissingOrPartialPartIsRejectedThenCleanupAborts(t *testing.T) {
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	cases := []struct {
		name  string
		parts func(results []s3payload.PartResult) []s3payload.PartResult
	}{
		{
			name: "missing part",
			parts: func(results []s3payload.PartResult) []s3payload.PartResult {
				return results[:1]
			},
		},
		{
			name: "partial part bytes",
			parts: func(results []s3payload.PartResult) []s3payload.PartResult {
				out := append([]s3payload.PartResult(nil), results...)
				out[0].Bytes--
				return out
			},
		},
	}
	for index, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			f := newFixture(t)
			seed := 70 + index
			object, grants := f.reserve(seed, bodies...)
			results := f.results(grants, bodies...)

			_, err := f.finish(seed, testCase.parts(results))
			if !errors.Is(err, s3payload.ErrContractMismatch) {
				t.Fatalf("expected contract mismatch, got %v", err)
			}
			if stored := f.stored(seed); stored.State != store.PayloadReserved || stored.ReadyAt != nil {
				t.Fatalf("rejected finish published the reservation: %+v", stored)
			}
			if _, completes, _, _ := f.fake.counters(); completes != 0 {
				t.Fatalf("rejected finish reached CompleteMultipartUpload: %d", completes)
			}
			if _, ok := f.fake.object(object.UploadKey); ok {
				t.Fatal("rejected finish created a provider object")
			}

			// Expiry cleanup is the durable path that aborts the incomplete
			// upload and settles the charge only after provider confirmation.
			f.now = f.now.Add(2 * time.Hour)
			result, err := f.service.Cleanup(context.Background())
			if err != nil {
				t.Fatalf("cleanup: %v", err)
			}
			if result.Deleted != 1 || result.ReclaimedBytes != int64(len(bodies[0])+len(bodies[1])) {
				t.Fatalf("cleanup result: %+v", result)
			}
			if f.fake.uploadCount() != 0 {
				t.Fatal("cleanup left the incomplete multipart upload behind")
			}
			if _, ok := f.fake.object(object.UploadKey); ok {
				t.Fatal("cleanup left an orphan provider object")
			}
			if stored := f.stored(seed); stored.State != store.PayloadDeleted {
				t.Fatalf("cleanup state = %s", stored.State)
			}
		})
	}
}

func TestCiphertextOverMaxObjectBytesIsRejectedBeforeMultipart(t *testing.T) {
	f := newFixture(t)
	limits := f.limits()
	body := make([]byte, limits.MaxObjectBytes+1)
	for index := range body {
		body[index] = byte(index)
	}
	in := f.reserveInput(80, body)

	_, _, err := f.service.Reserve(context.Background(), in, partsOf(body), limits)
	if !errors.Is(err, s3payload.ErrTooLarge) {
		t.Fatalf("expected too large, got %v", err)
	}
	if creates, _, _, _ := f.fake.counters(); creates != 0 {
		t.Fatalf("over-limit reservation created %d multipart uploads", creates)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("over-limit reservation left %d multipart uploads", f.fake.uploadCount())
	}
	if _, err := f.store.GetPayload(context.Background(), objectID(80)); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("over-limit reservation persisted a row: %v", err)
	}
	if stats := f.stats(); stats.ReservedObjects != 0 || stats.ChargedBytes != 0 || stats.ActiveUploads != 0 {
		t.Fatalf("over-limit reservation changed accounting: %+v", stats)
	}
}

func TestQuotedETagRoundTripsThroughFinish(t *testing.T) {
	f := newFixture(t)
	body := []byte("quoted-etag")
	object, grants := f.reserve(81, body)

	etag := f.uploadOK(grants[0], body)
	if !strings.HasPrefix(etag, `"`) || !strings.HasSuffix(etag, `"`) {
		t.Fatalf("provider ETag is not quoted: %q", etag)
	}
	ready, err := f.finish(81, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}})
	if err != nil {
		t.Fatalf("finish with quoted etag: %v", err)
	}
	if ready.State != store.PayloadReady {
		t.Fatalf("quoted etag finish state: %s", ready.State)
	}
	plan, err := f.service.Plan(context.Background(), object.ObjectID, f.now)
	if err != nil {
		t.Fatalf("plan: %v", err)
	}
	if got := download(t, plan); !bytes.Equal(got, body) {
		t.Fatalf("downloaded body after quoted etag finish: %q", got)
	}
	f.assertNoSignatureFailures()
}

func TestCleanupDeletesCompletedObjectWithSingleDeleteObject(t *testing.T) {
	f := newFixture(t)
	body := []byte("retained")
	object, grants := f.reserve(82, body)
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(82, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: int64(len(body))}}); err != nil {
		t.Fatalf("finish: %v", err)
	}

	f.now = f.now.Add(2 * time.Hour)
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != int64(len(body)) {
		t.Fatalf("cleanup result: %+v", result)
	}
	single, batch := f.fake.deleteCounts()
	if single != 1 {
		t.Fatalf("expected one DeleteObject call, got %d", single)
	}
	if batch != 0 {
		t.Fatalf("cleanup used batch DeleteObjects %d times", batch)
	}
	if _, ok := f.fake.object(object.UploadKey); ok {
		t.Fatal("retention cleanup left the provider object behind")
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.DeletedObjects != 1 {
		t.Fatalf("cleanup accounting: %+v", stats)
	}
}

// TestFinishFailureAbortsMultipartPromptly proves a definitive completion
// rejection and an ambiguous completion both abort the provider multipart
// upload before the cleanup worker runs.
func TestFinishFailureAbortsMultipartPromptly(t *testing.T) {
	for _, tc := range []struct {
		name       string
		definitive bool
		hangup     bool
	}{
		{"definitive rejection", true, false},
		{"ambiguous completion", false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			body := []byte("abort-promptly")
			object, grants := f.reserve(41, body)
			results := f.results(grants, body)
			f.fake.setFailure(&f.fake.completeDefinitive, tc.definitive)
			f.fake.setFailure(&f.fake.completeHangup, tc.hangup)

			if _, err := f.finish(41, results); err == nil {
				t.Fatal("finish succeeded after a failed completion")
			}
			if _, ok := f.fake.upload(object.UploadID); ok {
				t.Fatal("multipart upload survived the failed finish")
			}
			f.assertNoSignatureFailures()
		})
	}
}

func TestCleanupThrottlesIncompleteMultipartSweep(t *testing.T) {
	f := newFixture(t)
	if _, err := f.service.Cleanup(context.Background()); err != nil {
		t.Fatalf("first cleanup: %v", err)
	}
	// Seed an orphan multipart upload older than UploadTimeout right after the
	// first pass; a second cleanup 30s later should skip ListMultipartUploads.
	f.fake.mu.Lock()
	f.fake.uploads["up-orphan"] = &fakeUpload{
		key:       "whalerein-relay/orphan",
		initiated: f.now.Add(-10 * time.Minute),
		parts:     map[int32]fakePart{},
	}
	f.fake.mu.Unlock()
	f.now = f.now.Add(30 * time.Second)
	res, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("second cleanup: %v", err)
	}
	if res.Swept != 0 {
		t.Fatalf("expected throttled sweep within 10m window, got swept=%d", res.Swept)
	}
	if _, ok := f.fake.upload("up-orphan"); !ok {
		t.Fatal("expected orphan upload to wait for next 10m sweep window")
	}

	// Once 10 minutes elapse, Cleanup runs the multipart sweep and aborts it.
	f.now = f.now.Add(10 * time.Minute)
	res, err = f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("third cleanup: %v", err)
	}
	if res.Swept != 1 {
		t.Fatalf("expected orphan upload swept after 10m, got swept=%d", res.Swept)
	}
	if _, ok := f.fake.upload("up-orphan"); ok {
		t.Fatal("orphan upload survived the 10m sweep")
	}
}
