package relay

import (
	"math"
	"sync"
	"time"
)

const (
	// defaultVerifyRatePerSecond and defaultVerifyBurst bound verify without
	// turning a high-frequency Host into a provider amplifier. A Host that
	// legitimately verifies more often must configure a higher bound.
	defaultVerifyRatePerSecond = 20.0
	defaultVerifyBurst         = 40
	// defaultFenceRatePerSecond and defaultFenceBurst bound fence calls per
	// authenticated Host. A compromised Host can otherwise insert unlimited
	// attachment_fences rows even though each row is small.
	defaultFenceRatePerSecond = 20.0
	defaultFenceBurst         = 40
	// maxLimiterHosts bounds each in-memory limiter. Oldest entries are
	// evicted first, so a Host scanning random ids cannot grow the map without
	// bound; eviction only resets that Host's tokens.
	maxLimiterHosts = 4096
)

// hostLimiter is a bounded per-Host token bucket shared by the verify and fence
// budgets. It is deliberately keyed by an already authenticated Host id: an
// unauthenticated caller never allocates state and still sees the uniform 401,
// so the limiter cannot become an object existence oracle.
type hostLimiter struct {
	mu      sync.Mutex
	entries map[string]*hostBucket
	rate    float64
	burst   float64
	now     func() time.Time
}

type hostBucket struct {
	tokens  float64
	updated time.Time
}

func newHostLimiter(rate float64, burst int) *hostLimiter {
	if rate <= 0 || burst <= 0 {
		return nil
	}
	return &hostLimiter{
		entries: make(map[string]*hostBucket),
		rate:    rate,
		burst:   float64(burst),
		now:     time.Now,
	}
}

// allow consumes one token for host. A nil limiter always allows, which is how
// a deployment disables the bound.
func (l *hostLimiter) allow(hostID string) bool {
	if l == nil || hostID == "" {
		return true
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	now := l.now()
	bucket, ok := l.entries[hostID]
	if !ok {
		if len(l.entries) >= maxLimiterHosts {
			l.evictOldestLocked()
		}
		bucket = &hostBucket{tokens: l.burst, updated: now}
		l.entries[hostID] = bucket
	}
	elapsed := now.Sub(bucket.updated).Seconds()
	if elapsed > 0 {
		bucket.tokens = math.Min(l.burst, bucket.tokens+elapsed*l.rate)
	}
	bucket.updated = now
	if bucket.tokens < 1 {
		return false
	}
	bucket.tokens--
	return true
}

func (l *hostLimiter) evictOldestLocked() {
	var oldestKey string
	var oldest time.Time
	for key, bucket := range l.entries {
		if oldestKey == "" || bucket.updated.Before(oldest) {
			oldestKey, oldest = key, bucket.updated
		}
	}
	if oldestKey != "" {
		delete(l.entries, oldestKey)
	}
}
