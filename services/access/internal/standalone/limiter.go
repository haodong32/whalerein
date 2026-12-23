package standalone

import (
	"sync"
	"time"
)

// Per-client-IP enrollment limiter defaults. The public enrollment endpoint is
// unauthenticated by design (the token is the credential), so a bounded bucket
// per resolved client address stops token guessing and database churn without
// becoming an oracle that hides the documented 401/409/410 states.
const (
	// DefaultLimiterRatePerSecond is the sustained enrollment rate per client.
	DefaultLimiterRatePerSecond = 1.0
	// DefaultLimiterBurst is the short enrollment burst per client. It is large
	// enough for a scripted multi-Host enrollment (`--uses`) and small enough
	// that a brute-force loop trips immediately.
	DefaultLimiterBurst = 10
	// maxLimiterClients bounds the in-memory bucket map. The oldest bucket is
	// evicted first, so a spoofed-address flood cannot grow it without bound.
	maxLimiterClients = 4096
	// sharedLimiterKey is the fail-closed bucket for an unresolved client
	// address, so an unknown address never receives an unlimited allowance.
	sharedLimiterKey = "shared"
)

// limiterBucket is one token bucket.
type limiterBucket struct {
	tokens  float64
	updated time.Time
}

// Limiter is a bounded per-client token bucket for the enrollment endpoint. It
// is safe for concurrent use and has no background goroutine.
type Limiter struct {
	mu      sync.Mutex
	rate    float64
	burst   float64
	now     func() time.Time
	clients map[string]*limiterBucket
}

// NewLimiter builds a limiter. ratePerSecond <= 0 or burst <= 0 selects the
// documented defaults; a nil clock uses the wall clock.
func NewLimiter(ratePerSecond float64, burst int, now func() time.Time) *Limiter {
	if ratePerSecond <= 0 {
		ratePerSecond = DefaultLimiterRatePerSecond
	}
	if burst <= 0 {
		burst = DefaultLimiterBurst
	}
	if now == nil {
		now = func() time.Time { return time.Now().UTC() }
	}
	return &Limiter{
		rate:    ratePerSecond,
		burst:   float64(burst),
		now:     now,
		clients: make(map[string]*limiterBucket),
	}
}

// Allow consumes one token for key. It reports whether the request may proceed
// and, when refused, how long until the bucket refills one token. A nil limiter
// and an empty key fall back to the shared bucket rather than allowing
// unlimited access.
func (l *Limiter) Allow(key string) (time.Duration, bool) {
	if l == nil {
		return 0, true
	}
	if key == "" {
		key = sharedLimiterKey
	}
	now := l.now()
	l.mu.Lock()
	defer l.mu.Unlock()
	bucket, ok := l.clients[key]
	if !ok {
		if len(l.clients) >= maxLimiterClients {
			l.evictOldestLocked()
		}
		bucket = &limiterBucket{tokens: l.burst, updated: now}
		l.clients[key] = bucket
	} else {
		elapsed := now.Sub(bucket.updated).Seconds()
		if elapsed > 0 {
			bucket.tokens += elapsed * l.rate
			if bucket.tokens > l.burst {
				bucket.tokens = l.burst
			}
		}
		bucket.updated = now
	}
	if bucket.tokens >= 1 {
		bucket.tokens--
		return 0, true
	}
	missing := 1 - bucket.tokens
	retry := time.Duration(missing / l.rate * float64(time.Second))
	if retry < time.Second {
		retry = time.Second
	}
	return retry, false
}

// evictOldestLocked drops the least recently updated bucket. The caller holds
// l.mu.
func (l *Limiter) evictOldestLocked() {
	var oldestKey string
	var oldest time.Time
	for key, bucket := range l.clients {
		if oldestKey == "" || bucket.updated.Before(oldest) {
			oldestKey, oldest = key, bucket.updated
		}
	}
	if oldestKey != "" {
		delete(l.clients, oldestKey)
	}
}
