package requests

import (
	"context"
	"errors"
	"reflect"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func pendingForwardRow(now time.Time, id string) store.Request {
	return store.Request{
		RequestID: id, HostID: "h1", DeviceID: "d1",
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		Status:          whalereinv1.OnlineStatus_received,
		ForwardState:    store.ForwardPending,
		ForwardAfter:    now,
		ForwardAttempts: 1,
		ExpiresAt:       now.Add(30 * time.Second),
	}
}

// TestForwardDueCancellationReleasesUnattemptedClaimsAndSchedulesInflight is
// the deterministic regression for the Submit-triggered batch whose request
// lane context expires while the first row is still being published. The
// in-flight row must finish its failure bookkeeping with a non-cancelled
// context so it is retried on its normal schedule, and every later row in the
// claimed batch must be returned to the pending queue immediately instead of
// sitting behind the claim lease until the command expires.
func TestForwardDueCancellationReleasesUnattemptedClaimsAndSchedulesInflight(t *testing.T) {
	f := newFixture(t)
	t0 := f.now
	f.store.claimRows = []store.Request{
		pendingForwardRow(t0, "r1"),
		pendingForwardRow(t0, "r2"),
		pendingForwardRow(t0, "r3"),
	}
	ctx, cancel := context.WithCancel(context.Background())
	entered := make(chan struct{})
	var once sync.Once
	f.relay.publish = func(ctx context.Context, _ *whalereinv1.HostRequest) error {
		once.Do(func() { close(entered) })
		<-ctx.Done()
		return ctx.Err()
	}

	done := make(chan error, 1)
	go func() { done <- f.service.ForwardDue(ctx) }()
	<-entered
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("ForwardDue returned %v after cancellation; want nil", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("ForwardDue did not return after its context was cancelled")
	}

	if len(f.relay.published) != 1 || f.relay.published[0].GetRequestId() != "r1" {
		t.Fatalf("published attempts = %d, want only the in-flight r1", len(f.relay.published))
	}
	if len(f.store.published) != 0 {
		t.Fatalf("MarkPublished called for failed publishes: %v", f.store.published)
	}
	if !reflect.DeepEqual(f.store.failures, []string{"r1"}) {
		t.Fatalf("MarkPublishFailure rows = %v, want [r1] only", f.store.failures)
	}
	for _, ctxErr := range f.store.failureCtxErrs {
		if ctxErr != nil {
			t.Fatalf("in-flight MarkPublishFailure used a cancelled context: %v", ctxErr)
		}
	}
	released := make([]string, 0, len(f.store.released))
	for _, claim := range f.store.released {
		released = append(released, claim.requestID)
		if !claim.claimedUntil.Equal(t0.Add(30 * time.Second)) {
			t.Fatalf("released %s with claim fence %s, want %s", claim.requestID, claim.claimedUntil, t0.Add(30*time.Second))
		}
		if !claim.now.Equal(t0) {
			t.Fatalf("released %s with now %s, want %s", claim.requestID, claim.now, t0)
		}
	}
	if !reflect.DeepEqual(released, []string{"r2", "r3"}) {
		t.Fatalf("released claims = %v, want [r2 r3] (r1 was attempted and is owned by MarkPublishFailure)", released)
	}
	if len(f.store.released) != 2 {
		t.Fatalf("release calls = %d, want 2", len(f.store.released))
	}

	// Once the host is reachable again and the new row is due, a fresh tick
	// publishes the released tail plus the newly created row; the in-flight row
	// is not immediately re-published by this batch.
	f.relay.publish = nil
	f.store.released = nil
	f.store.failures = nil
	f.store.failureCtxErrs = nil
	f.relay.published = nil
	f.store.claimRows = []store.Request{
		pendingForwardRow(t0, "r2"),
		pendingForwardRow(t0, "r3"),
		pendingForwardRow(t0, "new-request"),
	}
	if err := f.service.ForwardDue(context.Background()); err != nil {
		t.Fatalf("next tick after release: %v", err)
	}
	gotIDs := make([]string, 0, len(f.relay.published))
	for _, req := range f.relay.published {
		gotIDs = append(gotIDs, req.GetRequestId())
	}
	if want := []string{"r2", "r3", "new-request"}; !reflect.DeepEqual(gotIDs, want) {
		t.Fatalf("next tick published %v, want %v", gotIDs, want)
	}
	if len(f.store.published) != 3 {
		t.Fatalf("next tick MarkPublished = %v, want r2,r3,new-request", f.store.published)
	}
}

// TestForwardDueReleasesTailWhenBookkeepingFails proves a durable write error
// for the current row does not strand the rows behind it until the claim lease
// elapses: they are released before the error is returned.
func TestForwardDueReleasesTailWhenBookkeepingFails(t *testing.T) {
	f := newFixture(t)
	t0 := f.now
	f.store.claimRows = []store.Request{
		pendingForwardRow(t0, "r1"),
		pendingForwardRow(t0, "r2"),
		pendingForwardRow(t0, "r3"),
	}
	bookkeepingErr := errors.New("synthetic mark published failure")
	f.store.publishErr = bookkeepingErr

	err := f.service.ForwardDue(context.Background())
	if !errors.Is(err, bookkeepingErr) {
		t.Fatalf("ForwardDue error = %v, want %v", err, bookkeepingErr)
	}
	if len(f.relay.published) != 1 || f.relay.published[0].GetRequestId() != "r1" {
		t.Fatalf("published attempts = %d, want only r1", len(f.relay.published))
	}
	released := make([]string, 0, len(f.store.released))
	for _, claim := range f.store.released {
		released = append(released, claim.requestID)
	}
	if want := []string{"r2", "r3"}; !reflect.DeepEqual(released, want) {
		t.Fatalf("released claims = %v, want %v", released, want)
	}
	if len(f.store.published) != 0 {
		t.Fatalf("MarkPublished recorded rows despite error: %v", f.store.published)
	}
}

// TestForwardDueKeepsAttemptedFailureOutOfReleaseQueue guards against
// releasing a row whose publish was attempted: its outcome belongs to the
// publish-failure retry schedule so an ambiguous frame cannot be claimed again
// immediately.
func TestForwardDueKeepsAttemptedFailureOutOfReleaseQueue(t *testing.T) {
	f := newFixture(t)
	t0 := f.now
	f.store.claimRows = []store.Request{
		pendingForwardRow(t0, "r1"),
		pendingForwardRow(t0, "r2"),
	}
	f.relay.err = errors.New("host not acknowledging")
	if err := f.service.ForwardDue(context.Background()); err != nil {
		t.Fatalf("ForwardDue: %v", err)
	}
	if !reflect.DeepEqual(f.store.failures, []string{"r1", "r2"}) {
		t.Fatalf("MarkPublishFailure rows = %v, want both attempted rows", f.store.failures)
	}
	if len(f.store.released) != 0 {
		t.Fatalf("attempted rows were released: %+v", f.store.released)
	}
	for _, ctxErr := range f.store.failureCtxErrs {
		if ctxErr != nil {
			t.Fatalf("MarkPublishFailure used a cancelled context: %v", ctxErr)
		}
	}
}
