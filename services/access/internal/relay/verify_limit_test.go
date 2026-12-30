package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/whalerein/whalerein/services/access/internal/auth"
)

func newLimitedService(t *testing.T, rate float64, burst int) (*Service, *fakeAuth, *fakeStore, *fakePayloads) {
	t.Helper()
	authority, metadata, payloads := newFakes()
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads,
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: 10 * time.Minute,
			VerifyRatePerSecond: rate, VerifyBurst: burst,
		},
		Now: func() time.Time { return testNow },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata, payloads
}

// TestVerifyRateLimitAppliesAfterAuthentication proves the bound only affects a
// Host that already proved its key: an unauthenticated request still gets the
// uniform 401 and never a 429, so the limiter cannot become an existence
// oracle.
func TestVerifyRateLimitAppliesAfterAuthentication(t *testing.T) {
	backend := &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	service, authority, metadata, _ := newLimitedService(t, 1, 2)
	service.backend = backend
	metadata.grant = testGrant()
	object := testObject()
	metadata.objects[object.ObjectID] = object
	request := verifyRequest(object)

	for attempt := 0; attempt < 2; attempt++ {
		if err := service.Verify(context.Background(), request); err != nil {
			t.Fatalf("verify %d = %v", attempt, err)
		}
	}
	if err := service.Verify(context.Background(), request); !errors.Is(err, ErrRateLimited) {
		t.Fatalf("third verify = %v, want ErrRateLimited", err)
	}
	if got := testutil.ToFloat64(service.metrics.RelayVerifyOutcomes.WithLabelValues("rate_limited")); got != 1 {
		t.Fatalf("rate_limited verify outcomes = %v, want 1", got)
	}

	// Authentication is checked before the budget: a missing or invalid
	// signature is still 401, never 429.
	unsigned := request
	unsigned.Signature = nil
	if err := service.Verify(context.Background(), unsigned); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unsigned verify under a drained budget = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = auth.ErrUnauthorized
	if err := service.Verify(context.Background(), request); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("invalid signature under a drained budget = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = nil

	// A different Host has its own budget.
	other := testObject()
	other.ObjectID = "fedcba9876543210fedcba9876543210"
	other.HostID = "host-2"
	metadata.objects[other.ObjectID] = other
	otherRequest := verifyRequest(other)
	if err := service.Verify(context.Background(), otherRequest); err != nil {
		t.Fatalf("unrelated host verify = %v", err)
	}
}

// TestVerifyRateLimitDoesNotDistinguishMissingObjects proves found and missing
// objects consume the same authenticated budget, so a 429 cannot reveal which
// one exists.
func TestVerifyRateLimitDoesNotDistinguishMissingObjects(t *testing.T) {
	service, _, metadata, _ := newLimitedService(t, 1, 1)
	service.backend = &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	metadata.grant = testGrant()
	object := testObject()
	metadata.objects[object.ObjectID] = object
	if err := service.Verify(context.Background(), verifyRequest(object)); err != nil {
		t.Fatal(err)
	}
	missing := verifyRequest(object)
	missing.ObjectID = "fedcba9876543210fedcba9876543210"
	missing.HostID = object.HostID
	if err := service.Verify(context.Background(), missing); !errors.Is(err, ErrRateLimited) {
		t.Fatalf("missing verify under a drained budget = %v, want ErrRateLimited", err)
	}
	existing := verifyRequest(object)
	if err := service.Verify(context.Background(), existing); !errors.Is(err, ErrRateLimited) {
		t.Fatalf("existing verify under a drained budget = %v, want ErrRateLimited", err)
	}
}

// TestVerifyRateLimitConfiguration proves zero values select the documented
// defaults and a negative rate disables the bound.
func TestVerifyRateLimitConfiguration(t *testing.T) {
	service, _, _, _ := newLimitedService(t, 0, 0)
	if service.verifyLimiter == nil || service.verifyLimiter.rate != defaultVerifyRatePerSecond ||
		service.verifyLimiter.burst != defaultVerifyBurst {
		t.Fatalf("default limiter = %+v", service.verifyLimiter)
	}

	disabled, _, _, _ := newLimitedService(t, -1, 0)
	if disabled.verifyLimiter != nil {
		t.Fatal("negative rate did not disable the limiter")
	}

	if _, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: &fakeStore{}, Payloads: &fakePayloads{},
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: 10 * time.Minute,
			VerifyRatePerSecond: 5, VerifyBurst: -1,
		},
	}); err == nil {
		t.Fatal("negative burst was accepted")
	}
}

func newFenceLimitedService(t *testing.T, rate float64, burst int) (*Service, *fakeAuth, *fakeStore) {
	t.Helper()
	authority, metadata, payloads := newFakes()
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads,
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: 10 * time.Minute,
			FenceRatePerSecond: rate, FenceBurst: burst,
		},
		Now: func() time.Time { return testNow },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata
}

// TestFenceRateLimitAppliesAfterAuthentication proves the fence budget drains
// only signed Host calls and a drained budget never turns a missing key into
// 429. An unauthenticated caller still sees the uniform 401.
func TestFenceRateLimitAppliesAfterAuthentication(t *testing.T) {
	service, authority, metadata := newFenceLimitedService(t, 1, 2)

	for attempt := 0; attempt < 2; attempt++ {
		if err := service.Fence(context.Background(), fenceRequest("session-a")); err != nil {
			t.Fatalf("fence %d = %v", attempt, err)
		}
	}
	if err := service.Fence(context.Background(), fenceRequest("session-b")); !errors.Is(err, ErrFenceRateLimited) {
		t.Fatalf("third fence = %v, want ErrFenceRateLimited", err)
	}
	if generation := metadata.fences[metadata.fenceKey("host-1", "session-b")]; generation != 0 {
		t.Fatalf("rate-limited fence wrote generation %d", generation)
	}

	unsigned := fenceRequest("session-a")
	unsigned.Signature = nil
	if err := service.Fence(context.Background(), unsigned); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unsigned fence under a drained budget = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = auth.ErrUnauthorized
	if err := service.Fence(context.Background(), fenceRequest("session-a")); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("invalid signature under a drained budget = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = nil

	// A different Host has its own fence budget.
	other := fenceRequest("session-a")
	other.HostID = "host-2"
	if err := service.Fence(context.Background(), other); err != nil {
		t.Fatalf("unrelated host fence = %v", err)
	}
}

func TestFenceRetryableFailureReleasesTheSignedRequestForRetry(t *testing.T) {
	// The rate limiter rejects after authentication but before any fence write.
	// The same signed request must remain retryable instead of becoming a
	// one-time signature replay against a fence that never advanced.
	limited, authority, _ := newFenceLimitedService(t, 1, 1)
	if err := limited.Fence(context.Background(), fenceRequest("session-a")); err != nil {
		t.Fatalf("first signed fence: %v", err)
	}
	authority.released = nil
	retry := fenceRequest("session-b")
	if err := limited.Fence(context.Background(), retry); !errors.Is(err, ErrFenceRateLimited) {
		t.Fatalf("rate-limited fence = %v, want ErrFenceRateLimited", err)
	}
	if len(authority.released) != 1 || authority.released[0].AttachmentScope != "session-b" {
		t.Fatalf("released relay signatures = %+v, want the rate-limited request", authority.released)
	}

	// A transient metadata failure also produced no durable fence and must
	// release the signature so the Host can retry the identical request.
	service, authority, metadata := newFenceLimitedService(t, 0, 0)
	metadata.bumpFenceErr = errors.New("temporary sqlite outage")
	retry = fenceRequest("session-a")
	if err := service.Fence(context.Background(), retry); err == nil {
		t.Fatal("store failure was not reported")
	}
	if len(authority.released) != 1 || authority.released[0].AttachmentScope != "session-a" {
		t.Fatalf("released relay signatures = %+v, want the failed store mutation", authority.released)
	}
	metadata.bumpFenceErr = nil
	if err := service.Fence(context.Background(), retry); err != nil {
		t.Fatalf("retrying the same signed request after recovery: %v", err)
	}
	if generation := metadata.fences[metadata.fenceKey("host-1", "session-a")]; generation != 1 {
		t.Fatalf("fence generation = %d, want 1 after retry", generation)
	}
}

func TestFinishRetryableFailureReleasesTheSignedRequestForRetry(t *testing.T) {
	service, authority, metadata, payloads := newLimitedService(t, 0, 0)
	metadata.grant = testGrant()
	object := testObject()
	metadata.objects[object.ObjectID] = object
	payloads.finishErr = ErrProviderUnavailable

	req := FinishRequest{
		ObjectRequest:   verifyRequest(object),
		CiphertextBytes: uint64(object.Length),
		SHA256:          object.Digest,
	}
	if _, err := service.Finish(context.Background(), req); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("transient finish failure = %v, want ErrProviderUnavailable", err)
	}
	if len(authority.released) != 1 || authority.released[0].ObjectID != object.ObjectID {
		t.Fatalf("released relay signatures = %+v, want %s", authority.released, object.ObjectID)
	}
}

// TestFenceRateLimitConfiguration proves zero values select the documented
// fence defaults, a negative rate disables the bound, and the per-Host cap
// rejects a negative value.
func TestFenceRateLimitConfiguration(t *testing.T) {
	service, _, _ := newFenceLimitedService(t, 0, 0)
	if service.fenceLimiter == nil || service.fenceLimiter.rate != defaultFenceRatePerSecond ||
		service.fenceLimiter.burst != defaultFenceBurst {
		t.Fatalf("default fence limiter = %+v", service.fenceLimiter)
	}

	disabled, _, _ := newFenceLimitedService(t, -1, 0)
	if disabled.fenceLimiter != nil {
		t.Fatal("negative fence rate did not disable the limiter")
	}

	if _, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: &fakeStore{}, Payloads: &fakePayloads{},
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: 10 * time.Minute,
			FenceRatePerSecond: 5, FenceBurst: -1,
		},
	}); err == nil {
		t.Fatal("negative fence burst was accepted")
	}
	if _, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: &fakeStore{}, Payloads: &fakePayloads{},
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: 10 * time.Minute,
			FenceMaxPerHost: -1,
		},
	}); err == nil {
		t.Fatal("negative fence_max_per_host was accepted")
	}
}
