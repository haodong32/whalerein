package route

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
)

// A repeated signed readiness observation whose summary was already recorded
// must not report the route as attached unless the exact generation is open or
// a new attach was actually forwarded. The queued retry owns eventual
// readiness; returning nil here lets HostReady advance a pending enrollment
// before any route exists.
func TestDuplicateReadinessObservationWithoutOpenRouteIsNotAttached(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	failAttach := true
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			if failAttach {
				return errors.New("unavailable")
			}
			return nil
		},
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	summaryCalls := 0
	service.Summary = func(context.Context, string, uint64, routeproof.Summary, time.Time) (bool, error) {
		summaryCalls++
		// The directory accepts the first observation and treats every repeat
		// of the same signed summary as already recorded.
		return summaryCalls == 1, nil
	}
	proof := readyProof(private, noise, now)
	if err := service.Attach(context.Background(), "host", proof); err == nil || service.PendingCount() != 1 {
		t.Fatalf("first attach = err=%v pending=%d, want a queued failure", err, service.PendingCount())
	}

	// The Host repeats the same signed readiness observation while the attach
	// is still queued.
	if err := service.Attach(context.Background(), "host", proof); err == nil {
		t.Fatal("duplicate readiness observation reported success while its attach was still queued")
	}
	if _, open := service.Route("host"); open {
		t.Fatal("duplicate readiness observation made a route spendable without an attach")
	}
	if service.PendingCount() != 1 {
		t.Fatalf("duplicate readiness observation dropped the queued attach: pending=%d", service.PendingCount())
	}

	// Positive control: once the queued attach reconciles, the same duplicate
	// observation is an idempotent success because the exact route is open.
	failAttach = false
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatalf("reconcile: %v", err)
	}
	if err := service.Attach(context.Background(), "host", proof); err != nil {
		t.Fatalf("duplicate readiness observation after the route opened = %v", err)
	}
}

// An older signed observation that loses a race with a newer one must not
// report success while the newer attach is queued either.
func TestSupersededReadinessObservationWithoutOpenRouteIsNotAttached(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{onAttach: func(*whalereinv1.HostRouteAttach) error {
		return errors.New("unavailable")
	}}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	newest := now
	service.Summary = func(_ context.Context, _ string, _ uint64, _ routeproof.Summary, _ time.Time) (bool, error) {
		return false, nil
	}
	older := readyProof(private, noise, now)
	newer := readyProof(private, noise, now.Add(time.Second))
	// Seed the newer observation's queue entry directly so the older delayed
	// push is classified as stale while the attach is still pending.
	service.queueAttach(&whalereinv1.HostRouteAttach{
		HostId: "host", Generation: newer.GetRouteGeneration(),
		SummaryAtUnixMs: newer.GetSummaryAtUnixMs(), SummaryReceivedAtUnixMs: newest.UnixMilli(),
	})
	if err := service.Attach(context.Background(), "host", older); err == nil {
		t.Fatal("older readiness observation reported success while its attach was still queued")
	}
	if _, open := service.Route("host"); open {
		t.Fatal("older readiness observation made a route spendable without an attach")
	}
	if service.PendingCount() != 1 {
		t.Fatalf("older readiness observation dropped the queued attach: pending=%d", service.PendingCount())
	}
}
