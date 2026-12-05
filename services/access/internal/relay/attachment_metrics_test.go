package relay

import (
	"context"
	"errors"
	"fmt"
	"io"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func attachmentMetricsRequest(objectID string) ObjectRequest {
	return ObjectRequest{
		ObjectID: objectID, RelayVersion: Epoch,
		SignedAtUnixMs: testNow.UnixMilli(), Signature: []byte("signed"),
	}
}

// TestAttachmentMetricsFollowObjectLifecycle exercises the whole attachment
// lifecycle on one small object and asserts the exact aggregate values. A
// backend failure after the delete proves the error result is counted without
// disturbing the earlier outcomes.
func TestAttachmentMetricsFollowObjectLifecycle(t *testing.T) {
	service, _, metadata, payloads := newTestService(t, true)
	metrics := service.metrics
	metadata.grant = testGrant()

	request := validReserveRequest()
	request.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
	request.PartID = "part-1"
	reservation, err := service.Reserve(context.Background(), request)
	if err != nil {
		t.Fatal(err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues("access-http", "ok")); got != 1 {
		t.Fatalf("reservations ok = %v, want 1", got)
	}

	object := testObject()
	object.ObjectID = reservation.ObjectID
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
	object.PartID = "part-1"
	object.State = store.PayloadReady
	metadata.objects[object.ObjectID] = object

	if _, err := service.Finish(context.Background(), FinishRequest{
		ObjectRequest:   attachmentMetricsRequest(object.ObjectID),
		CiphertextBytes: uint64(object.Length),
		SHA256:          object.Digest,
	}); err != nil {
		t.Fatal(err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReadyBytes); got != 4 {
		t.Fatalf("ready bytes = %v, want 4", got)
	}

	fetched, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := io.ReadAll(fetched.Body); err != nil {
		t.Fatal(err)
	}
	_ = fetched.Body.Close()
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("ok")); got != 1 {
		t.Fatalf("fetch ok = %v, want 1", got)
	}

	// Opening a stream and closing before EOF is not a successful download.
	abandoned, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID))
	if err != nil {
		t.Fatal(err)
	}
	_ = abandoned.Body.Close()
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("ok")); got != 1 {
		t.Fatalf("abandoned fetch counted as ok: %v", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("error")); got != 1 {
		t.Fatalf("fetch error = %v, want 1", got)
	}

	payloads.statLength = object.Length
	payloads.statFound = true
	payloads.statDigest = object.Digest
	if err := service.Verify(context.Background(), attachmentMetricsRequest(object.ObjectID)); err != nil {
		t.Fatal(err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentVerifications.WithLabelValues("found")); got != 1 {
		t.Fatalf("verify found = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.RelayVerifyOutcomes.WithLabelValues("found")); got != 1 {
		t.Fatalf("verify outcome found = %v, want 1", got)
	}

	if _, err := service.Delete(context.Background(), attachmentMetricsRequest(object.ObjectID)); err != nil {
		t.Fatal(err)
	}
	deleted := metadata.objects[object.ObjectID]
	deleted.State = store.PayloadDeleted
	metadata.objects[object.ObjectID] = deleted
	if err := service.Verify(context.Background(), attachmentMetricsRequest(object.ObjectID)); !errors.Is(err, ErrNotFound) {
		t.Fatalf("verify after delete = %v, want not found", err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentVerifications.WithLabelValues("missing")); got != 1 {
		t.Fatalf("verify missing = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.RelayVerifyOutcomes.WithLabelValues("not_found")); got != 1 {
		t.Fatalf("verify outcome not_found = %v, want 1", got)
	}

	payloads.openErr = fmt.Errorf("%w: provider unavailable", ErrProviderUnavailable)
	if _, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID)); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("fetch backend failure = %v, want provider unavailable", err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("error")); got != 2 {
		t.Fatalf("fetch error = %v, want 2", got)
	}

	ready := metadata.objects[object.ObjectID]
	ready.State = store.PayloadReady
	metadata.objects[object.ObjectID] = ready
	payloads.statErr = fmt.Errorf("%w: provider unavailable", ErrProviderUnavailable)
	if err := service.Verify(context.Background(), attachmentMetricsRequest(object.ObjectID)); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("verify backend failure = %v, want provider unavailable", err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentVerifications.WithLabelValues("error")); got != 1 {
		t.Fatalf("verify error = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.RelayVerifyOutcomes.WithLabelValues("error")); got != 1 {
		t.Fatalf("verify outcome error = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReadyBytes); got != 4 {
		t.Fatalf("ready bytes changed after failures: %v", got)
	}
}

// TestNonAttachmentObjectsDoNotTouchAttachmentMetrics keeps every other
// payload purpose out of the attachment series even when it goes through the
// same reserve, finish, fetch, verify and delete routes.
func TestNonAttachmentObjectsDoNotTouchAttachmentMetrics(t *testing.T) {
	service, _, metadata, payloads := newTestService(t, true)
	metrics := service.metrics
	metadata.grant = testGrant()

	reservation, err := service.Reserve(context.Background(), validReserveRequest())
	if err != nil {
		t.Fatal(err)
	}
	object := testObject()
	object.ObjectID = reservation.ObjectID
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT.String()
	metadata.objects[object.ObjectID] = object

	if _, err := service.Finish(context.Background(), FinishRequest{
		ObjectRequest:   attachmentMetricsRequest(object.ObjectID),
		CiphertextBytes: uint64(object.Length),
		SHA256:          object.Digest,
	}); err != nil {
		t.Fatal(err)
	}
	fetched, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID))
	if err != nil {
		t.Fatal(err)
	}
	_ = fetched.Body.Close()
	payloads.statLength = object.Length
	payloads.statFound = true
	payloads.statDigest = object.Digest
	if err := service.Verify(context.Background(), attachmentMetricsRequest(object.ObjectID)); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Delete(context.Background(), attachmentMetricsRequest(object.ObjectID)); err != nil {
		t.Fatal(err)
	}

	for _, mode := range []string{"access-http", "s3"} {
		for _, result := range []string{"ok", "error"} {
			if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues(mode, result)); got != 0 {
				t.Fatalf("reservations %s/%s = %v, want 0", mode, result, got)
			}
		}
	}
	if got := testutil.ToFloat64(metrics.AttachmentReadyBytes); got != 0 {
		t.Fatalf("ready bytes = %v, want 0", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("ok")); got != 0 {
		t.Fatalf("fetch ok = %v, want 0", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("error")); got != 0 {
		t.Fatalf("fetch error = %v, want 0", got)
	}
	for _, result := range []string{"found", "missing", "error"} {
		if got := testutil.ToFloat64(metrics.AttachmentVerifications.WithLabelValues(result)); got != 0 {
			t.Fatalf("verifications %s = %v, want 0", result, got)
		}
	}
}

// TestAttachmentReservationsRecordBackendMode proves the mode label follows
// the deployment backend and a backend reserve failure counts exactly once.
func TestAttachmentReservationsRecordBackendMode(t *testing.T) {
	backend := &fakeBackend{mode: BackendS3}
	service, _, metadata := newBackendService(t, backend)
	metrics := service.metrics
	metadata.grant = testGrant()

	request := validReserveRequest()
	request.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
	request.PartID = "part-1"
	request.PartIntents = []PartIntent{{Number: 1, Bytes: 4, MD5: partMD5(1)}}
	if _, err := service.Reserve(context.Background(), request); err != nil {
		t.Fatal(err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues("s3", "ok")); got != 1 {
		t.Fatalf("s3 reservations ok = %v, want 1", got)
	}

	backend.reserveErr = fmt.Errorf("%w: provider unavailable", ErrProviderUnavailable)
	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("reserve backend failure = %v, want provider unavailable", err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues("s3", "error")); got != 1 {
		t.Fatalf("s3 reservations error = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues("s3", "ok")); got != 1 {
		t.Fatalf("failed reserve changed the successful count: %v", got)
	}
}

// TestS3PlanIsNotADownloadMetric proves direct-read plan issuance is counted as
// a plan, not as a completed attachment download.
func TestS3PlanIsNotADownloadMetric(t *testing.T) {
	backend := &fakeBackend{
		mode:       BackendS3,
		plan:       DownloadPlan{URL: "https://provider/object", ExpiresAt: testNow.Add(time.Minute)},
		statLength: 4, statFound: true,
	}
	service, _, metadata := newBackendService(t, backend)
	metrics := service.metrics
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
	object.PartID = "part-1"
	metadata.objects[object.ObjectID] = object

	result, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID))
	if err != nil {
		t.Fatal(err)
	}
	if result.Plan == nil {
		t.Fatal("s3 fetch returned no plan")
	}
	if got := testutil.ToFloat64(metrics.AttachmentPlans.WithLabelValues("ok")); got != 1 {
		t.Fatalf("plans ok = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("ok")); got != 0 {
		t.Fatalf("plan issuance counted as a download: %v", got)
	}

	backend.planErr = fmt.Errorf("%w: provider unavailable", ErrProviderUnavailable)
	if _, err := service.Fetch(context.Background(), attachmentMetricsRequest(object.ObjectID)); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("plan failure = %v", err)
	}
	if got := testutil.ToFloat64(metrics.AttachmentPlans.WithLabelValues("error")); got != 1 {
		t.Fatalf("plans error = %v, want 1", got)
	}
}
