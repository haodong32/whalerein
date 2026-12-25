package s3payload_test

import (
	"context"
	"testing"
	"time"
)

// A part grant's signed URL and reported expiry must stay within the object's
// hard lifetime even when provider calls consume part of that lifetime before
// presigning. The reservation clock is sampled once before CreateMultipartUpload
// today, so a slow provider lets the presigned URL outlive the reservation.
func TestReserveClampsPartGrantLifetimeAfterSlowProvider(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	in := f.reserveInput(11, body)
	in.ExpiresAt = f.now.Add(90 * time.Second)
	// Provider work consumes the first 30s of the reservation before any part
	// is presigned.
	f.fake.setCreateHook(func() { f.now = f.now.Add(30 * time.Second) })

	object, grants, err := f.service.Reserve(context.Background(), in, partsOf(body), f.limits())
	if err != nil {
		t.Fatalf("reserve: %v", err)
	}
	if len(grants) != 1 {
		t.Fatalf("grants = %d, want 1", len(grants))
	}
	remaining := int(object.ExpiresAt.Sub(f.now).Seconds())
	if got := parsedExpiry(t, grants[0].URL); got > remaining {
		t.Fatalf("part URL lifetime %ds exceeds remaining object lifetime %ds", got, remaining)
	}
	if grants[0].ExpiresAt.After(object.ExpiresAt) {
		t.Fatalf("part grant expiration %v is after object expiration %v", grants[0].ExpiresAt, object.ExpiresAt)
	}
}
