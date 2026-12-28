package main

import (
	"context"
	"errors"
	"testing"
	"time"
)

type flakyHostReconciler struct {
	failuresRemaining int
	calls             int
	err               error
}

func (f *flakyHostReconciler) ReconcileHost(_ context.Context, _ string) error {
	f.calls++
	if f.failuresRemaining > 0 {
		f.failuresRemaining--
		return f.err
	}
	return nil
}

func TestReconcileHostWithRetryRecoversFromTransientError(t *testing.T) {
	reconciler := &flakyHostReconciler{
		failuresRemaining: 2,
		err:               errors.New("sqlite busy"),
	}
	if err := reconcileHostWithRetry(context.Background(), reconciler, "host-a", 3, time.Millisecond); err != nil {
		t.Fatalf("expected retry to succeed, got %v", err)
	}
	if reconciler.calls != 3 {
		t.Fatalf("calls = %d, want 3", reconciler.calls)
	}
}

func TestReconcileHostWithRetryReturnsErrorWhenExhaustedOrCanceled(t *testing.T) {
	wantErr := errors.New("db down")
	reconciler := &flakyHostReconciler{failuresRemaining: 5, err: wantErr}
	if err := reconcileHostWithRetry(context.Background(), reconciler, "host-a", 3, time.Millisecond); !errors.Is(err, wantErr) {
		t.Fatalf("err = %v, want %v", err, wantErr)
	}
	if reconciler.calls != 3 {
		t.Fatalf("calls = %d, want 3", reconciler.calls)
	}

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	canceled := &flakyHostReconciler{failuresRemaining: 5, err: wantErr}
	if err := reconcileHostWithRetry(ctx, canceled, "host-a", 3, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatalf("err = %v, want context.Canceled", err)
	}
	if canceled.calls != 1 {
		t.Fatalf("canceled calls = %d, want 1", canceled.calls)
	}
}
