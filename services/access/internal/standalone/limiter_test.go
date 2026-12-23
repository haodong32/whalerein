package standalone

import (
	"strconv"
	"sync"
	"testing"
	"time"
)

func TestLimiterBurstThenRetryAfter(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	limiter := NewLimiter(1, 2, func() time.Time { return now })
	for attempt := 0; attempt < 2; attempt++ {
		if retry, ok := limiter.Allow("10.0.0.1"); !ok {
			t.Fatalf("attempt %d refused with retry %v", attempt, retry)
		}
	}
	retry, ok := limiter.Allow("10.0.0.1")
	if ok || retry < time.Second {
		t.Fatalf("third attempt ok=%t retry=%v", ok, retry)
	}
	// Another key has its own bucket.
	if _, ok := limiter.Allow("10.0.0.2"); !ok {
		t.Fatal("independent key refused")
	}
	// One second of refill restores exactly one token.
	now = now.Add(time.Second)
	if _, ok := limiter.Allow("10.0.0.1"); !ok {
		t.Fatal("refilled bucket still refused")
	}
}

func TestLimiterSharedBucketForUnknownClient(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	limiter := NewLimiter(1, 1, func() time.Time { return now })
	if _, ok := limiter.Allow(""); !ok {
		t.Fatal("first shared-bucket request refused")
	}
	if _, ok := limiter.Allow(""); ok {
		t.Fatal("shared bucket admitted more than its burst")
	}
	// A concrete address does not inherit the shared bucket.
	if _, ok := limiter.Allow("10.0.0.1"); !ok {
		t.Fatal("concrete address shared the unresolved bucket")
	}
}

func TestLimiterDefaultsAndNil(t *testing.T) {
	var nilLimiter *Limiter
	if _, ok := nilLimiter.Allow("anything"); !ok {
		t.Fatal("nil limiter refused")
	}
	limiter := NewLimiter(0, 0, nil)
	if limiter.rate != DefaultLimiterRatePerSecond || limiter.burst != DefaultLimiterBurst {
		t.Fatalf("defaults = %+v", limiter)
	}
}

func TestLimiterEvictsOldestBeyondCapacity(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	limiter := NewLimiter(100, 1, func() time.Time { return now })
	for index := 0; index < maxLimiterClients+50; index++ {
		limiter.Allow("client-" + strconv.Itoa(index))
		now = now.Add(time.Microsecond)
	}
	limiter.mu.Lock()
	size := len(limiter.clients)
	limiter.mu.Unlock()
	if size > maxLimiterClients {
		t.Fatalf("bucket map grew to %d", size)
	}
}

func TestLimiterIsConcurrencySafe(t *testing.T) {
	limiter := NewLimiter(1000, 100, nil)
	var wg sync.WaitGroup
	for index := 0; index < 100; index++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for attempt := 0; attempt < 10; attempt++ {
				limiter.Allow("shared-client")
			}
		}()
	}
	wg.Wait()
}

func TestRetryAfterSeconds(t *testing.T) {
	cases := map[time.Duration]string{
		0:                       "1",
		500 * time.Millisecond:  "1",
		time.Second:             "1",
		1500 * time.Millisecond: "2",
		3 * time.Second:         "3",
	}
	for input, want := range cases {
		if got := RetryAfterSeconds(input); got != want {
			t.Fatalf("RetryAfterSeconds(%v) = %q, want %q", input, got, want)
		}
	}
}
