package route

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// TestFreshSinceTracksOpenRouteAttachTime proves route freshness used to fence
// stale eviction lists: a route attached after the eviction snapshot is fresh,
// an older route is not, and a closed route is never fresh.
func TestFreshSinceTracksOpenRouteAttachTime(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	snapshotAt := time.Date(2027, 1, 1, 0, 0, 0, 0, time.UTC)
	attachAt := snapshotAt.Add(5 * time.Second)
	now := attachAt
	client := &fakeControl{}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	ready := readyProof(private, noise, attachAt)
	if err := service.Attach(context.Background(), "host", ready); err != nil {
		t.Fatalf("attach: %v", err)
	}
	if !service.FreshSince("host", snapshotAt) {
		t.Fatal("route attached after the snapshot was not reported fresh")
	}
	if service.FreshSince("host", attachAt) {
		t.Fatal("route opened at the snapshot instant was reported newer than it")
	}
	if service.FreshSince("host", snapshotAt.Add(10*time.Second)) {
		t.Fatal("older open route was reported fresh for a later snapshot")
	}
	if service.FreshSince("other-host", snapshotAt) {
		t.Fatal("unknown Host was reported fresh")
	}
	if service.FreshSince("", snapshotAt) {
		t.Fatal("empty Host was reported fresh")
	}
	var nilService *Service
	if nilService.FreshSince("host", snapshotAt) {
		t.Fatal("nil service reported fresh")
	}

	// A graceful close makes the route terminal; it is no longer a fresh or
	// spendable route even though it opened after the old snapshot.
	closing := readyProof(private, noise, attachAt)
	markClosing(closing, private)
	if err := service.Close(context.Background(), "host", closing); err != nil {
		t.Fatalf("close: %v", err)
	}
	if service.FreshSince("host", snapshotAt) {
		t.Fatal("closed route was reported fresh")
	}
}

// TestFreshSinceCoversInflightAndQueuedAttaches proves a returning Host is
// fresh while its attach is in flight and while it sits in the durable pending
// queue after a transient control failure, so an eviction list cannot delete
// its enrollment before the attach completes.
func TestFreshSinceCoversInflightAndQueuedAttaches(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Date(2027, 1, 1, 0, 0, 5, 0, time.UTC)
	snapshotAt := time.Date(2027, 1, 1, 0, 0, 0, 0, time.UTC)
	var service *Service
	inflightFresh := false
	attachCalls := 0
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attachCalls++
			if attachCalls == 1 {
				inflightFresh = service.FreshSince("host", snapshotAt)
			}
			if attachCalls <= 2 {
				return errors.New("route control unavailable")
			}
			return nil
		},
	}
	service = &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err == nil {
		t.Fatal("transient attach unexpectedly succeeded")
	}
	if !inflightFresh {
		t.Fatal("in-flight attach was not reported fresh")
	}
	if !service.FreshSince("host", snapshotAt) || !service.FreshSince("host", snapshotAt.Add(time.Hour)) {
		t.Fatal("queued returning attach was not reported fresh")
	}
	if service.PendingCount() != 1 {
		t.Fatalf("pending = %d, want 1", service.PendingCount())
	}
	now = now.Add(3 * time.Second)
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatalf("reconcile: %v", err)
	}
	if route, open := service.Route("host"); !open || route.GetGeneration() != 3 {
		t.Fatalf("route after reconcile = %+v open=%v", route, open)
	}
	if service.FreshSince("host", snapshotAt.Add(time.Hour)) {
		t.Fatal("route opened before a later snapshot was reported fresh for it")
	}
}
