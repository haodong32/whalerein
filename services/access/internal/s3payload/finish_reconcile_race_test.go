package s3payload_test

import (
	"bytes"
	"context"
	"sync/atomic"
	"testing"
)

// A periodic Recover pass can confirm a reserved object while Finish has
// already completed the provider upload and is between its HeadObject proof
// and its local ready confirmation. Finish must return the ready object
// idempotently rather than reporting the object as expired. The fake provider
// head hook runs Recover exactly at that interleaving.
func TestFinishRacingRecoverReturnsTheReadyObject(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(70, body)
	parts := f.results(grants, body)

	var reconciling atomic.Bool
	var reconcileErr error
	hookDone := make(chan struct{})
	f.fake.setHeadHook(func() {
		if reconciling.CompareAndSwap(false, true) {
			reconcileErr = f.service.Recover(context.Background())
			close(hookDone)
		}
	})
	finished, err := f.finish(70, parts)
	f.fake.setHeadHook(nil)
	<-hookDone
	if reconcileErr != nil {
		t.Fatalf("concurrent recover: %v", reconcileErr)
	}
	// Recover legitimately confirmed the exact verified object first, so the
	// finish outcome is a ready object, never an expiry refusal.
	if err != nil {
		t.Fatalf("finish after concurrent recover: %v", err)
	}
	if finished.ObjectID != objectID(70) || finished.State != "ready" {
		t.Fatalf("finished object = %+v", finished)
	}
	if stored := f.stored(70); stored.State != "ready" {
		t.Fatalf("stored object = %+v, want ready", stored)
	}
	// The object remains readable through the normal plan path.
	plan, err := f.service.Plan(context.Background(), objectID(70), f.now)
	if err != nil {
		t.Fatalf("plan after racing finish: %v", err)
	}
	if got := download(t, plan); !bytes.Equal(got, body) {
		t.Fatal("downloaded ciphertext differs")
	}
}

// Two Finish requests for the same reservation can overlap (for example a
// client retry while the first request is still completing). The second must
// observe the first confirmation as an idempotent success, not as expiry.
func TestConcurrentDuplicateFinishBothReportReady(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(71, body)
	parts := f.results(grants, body)

	var racing atomic.Bool
	var duplicateErr error
	hookDone := make(chan struct{})
	f.fake.setCompleteHook(func() {
		if racing.CompareAndSwap(false, true) {
			_, duplicateErr = f.finish(71, parts)
			close(hookDone)
		}
	})
	finished, err := f.finish(71, parts)
	f.fake.setCompleteHook(nil)
	<-hookDone
	if duplicateErr != nil {
		t.Fatalf("concurrent duplicate finish: %v", duplicateErr)
	}
	if err != nil {
		t.Fatalf("first finish after duplicate confirmation: %v", err)
	}
	if finished.ObjectID != objectID(71) || finished.State != "ready" {
		t.Fatalf("finished object = %+v", finished)
	}
	if stored := f.stored(71); stored.State != "ready" {
		t.Fatalf("stored object = %+v, want ready", stored)
	}
}
