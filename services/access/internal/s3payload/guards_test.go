package s3payload

// Internal tests pin the fail-closed guards. Every exported entry point is
// called before New() wires a store and client, so a nil service must report
// unavailable instead of panicking on a nil dereference.

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestNilServiceReportsUnavailable(t *testing.T) {
	var service *Service
	ctx := context.Background()
	now := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)

	if _, err := service.Plan(ctx, "0123456789abcdef0123456789abcdef", now); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Plan on a nil service: %v", err)
	}
	if err := service.Cancel(ctx, "0123456789abcdef0123456789abcdef", now); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Cancel on a nil service: %v", err)
	}
	if _, _, err := service.Reserve(ctx, ReserveInput{}, nil, store.PayloadLimits{}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Reserve on a nil service: %v", err)
	}
	if _, err := service.Finish(ctx, "0123456789abcdef0123456789abcdef", nil, now); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Finish on a nil service: %v", err)
	}
	if _, err := service.Cleanup(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Cleanup on a nil service: %v", err)
	}
	if err := service.Recover(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Recover on a nil service: %v", err)
	}
	if _, err := service.Stats(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Stats on a nil service: %v", err)
	}
	if err := service.Ready(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Ready on a nil service: %v", err)
	}
}

func TestUnwiredServiceReportsUnavailable(t *testing.T) {
	// A partially constructed service (no client) must fail readiness instead
	// of advertising a provider it cannot reach.
	service := &Service{config: Config{UploadTimeout: time.Minute}}
	if err := service.Ready(context.Background()); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("Ready without a client: %v", err)
	}
}
