package main

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
)

// A repeated HostReady whose signed summary was already recorded must not
// advance enrollment while the route attach is queued: only a successful
// attach (or an already-open exact generation) makes the enrollment ready.
func TestDuplicateHostReadyDoesNotAdvanceEnrollmentWhileAttachIsQueued(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC()
	ready, enrollment := managedReadyProof(t, "host-duplicate-ready", now)
	control := &processReadyControl{err: errors.New("route control unavailable")}
	summaries := 0
	routes := &route.Service{
		Enrollments: processReadyEnrollment{enrollment: enrollment},
		Control:     control, NodeID: "node-a", Incarnation: "inc-1",
		Now: func() time.Time { return now },
		Summary: func(context.Context, string, uint64, routeproof.Summary, time.Time) (bool, error) {
			summaries++
			// The first observation is recorded; the repeated signed summary is
			// treated as already recorded.
			return summaries == 1, nil
		},
	}
	enrolled := 0
	handleEnrollment := func(context.Context, string) error { enrolled++; return nil }
	replay := func(context.Context, string) error { return nil }

	if err := processHostReady(ctx, "host-duplicate-ready", ready, routes, nil, replay, handleEnrollment, nil); err == nil {
		t.Fatal("queued attach did not report an error")
	}
	if enrolled != 0 || routes.PendingCount() != 1 {
		t.Fatalf("after queued attach: enrolled=%d pending=%d, want 0/1", enrolled, routes.PendingCount())
	}

	// The Host repeats the exact same signed HostReady before the queued attach
	// reconciles. The directory summary is already recorded, so this is a
	// duplicate observation; it must not be mistaken for a successful attach.
	if err := processHostReady(ctx, "host-duplicate-ready", ready, routes, nil, replay, handleEnrollment, nil); err == nil {
		t.Fatal("duplicate HostReady reported success while its attach was queued")
	}
	if enrolled != 0 {
		t.Fatalf("duplicate HostReady advanced enrollment while the attach was queued: enrolled=%d", enrolled)
	}
	if routes.PendingCount() != 1 {
		t.Fatalf("duplicate HostReady dropped the queued attach: pending=%d", routes.PendingCount())
	}

	// Once the queued attach reconciles, the same duplicate HostReady is an
	// idempotent success because the exact route generation is open.
	control.err = nil
	if err := routes.Reconcile(ctx); err != nil {
		t.Fatalf("reconcile: %v", err)
	}
	if err := processHostReady(ctx, "host-duplicate-ready", ready, routes, nil, replay, handleEnrollment, nil); err != nil {
		t.Fatalf("duplicate HostReady after the route opened = %v", err)
	}
	if enrolled != 1 {
		t.Fatalf("ready duplicate HostReady enrollment writes = %d, want 1", enrolled)
	}
}
