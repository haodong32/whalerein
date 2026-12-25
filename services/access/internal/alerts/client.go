// Package alerts forwards desensitized Host session-alert signals to Central.
//
// One bounded in-memory queue isolates the WebSocket data plane from Cloud
// latency: the relay handler only enqueues, a background worker posts each
// signal to `POST /api/v1/nodes/session-alerts` with the node bearer, and a
// slow or failing Cloud drops or coalesces work instead of blocking Host
// frames. Signals carry no plaintext content, only an opaque route key, an
// event id, the phase enum, a count and a timestamp.
package alerts

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

const (
	// DefaultQueueLimit bounds the number of distinct pending
	// `(host_id, route_key)` pairs. A new pair beyond the limit is dropped.
	DefaultQueueLimit = 256
	// DefaultTimeout bounds one Cloud request. The Cloud route is a short
	// metadata write, so a stalled request must never hold the worker for long.
	DefaultTimeout = 2 * time.Second
	// DefaultRetryDelay is the pause before the single bounded retry.
	DefaultRetryDelay = 250 * time.Millisecond
	// maxResponseBytes bounds a response body; the route returns an empty 2xx.
	maxResponseBytes = 64 << 10

	// RelayVersion is the coordinated relay epoch this Access speaks.
	RelayVersion = 6
)

// Signal is one validated, desensitized session transition.
type Signal struct {
	HostID          string
	RouteKey        string
	EventID         string
	Phase           string
	PendingCount    uint32
	TimestampUnixMs int64
	RelayVersion    uint32
}

// Phase names forwarded to Central. They are the documented snake_case wire
// values and the only accepted set.
const (
	PhaseRunning          = "running"
	PhaseAwaitingApproval = "awaiting_approval"
	PhaseAwaitingQuestion = "awaiting_question"
	PhaseCompleted        = "completed"
	PhaseFailed           = "failed"
)

// ValidPhase reports whether one phase is part of the Cloud contract.
func ValidPhase(phase string) bool {
	switch phase {
	case PhaseRunning, PhaseAwaitingApproval, PhaseAwaitingQuestion, PhaseCompleted, PhaseFailed:
		return true
	default:
		return false
	}
}

// IsAttention reports whether one phase waits for the user.
func IsAttention(phase string) bool {
	return phase == PhaseAwaitingApproval || phase == PhaseAwaitingQuestion
}

// IsTerminal reports whether one phase ended the current turn.
func IsTerminal(phase string) bool {
	return phase == PhaseCompleted || phase == PhaseFailed
}

// retryablePhase reports the phases the Cloud may be retried for once. A
// running heartbeat is always dropped on failure so a stale update never
// arrives after the turn ended.
func retryablePhase(phase string) bool {
	return IsAttention(phase) || IsTerminal(phase)
}

// ErrInvalidSignal reports a signal that cannot be forwarded. Access has
// already validated the frame; this is a defensive boundary check.
var ErrInvalidSignal = errors.New("alerts: invalid session alert signal")

func validTruncatedHex(value string) bool {
	if len(value) != 32 {
		return false
	}
	for _, char := range value {
		if (char < '0' || char > '9') && (char < 'a' || char > 'f') {
			return false
		}
	}
	return true
}

// Validate reports whether one signal is well formed for the Cloud contract.
func (s Signal) Validate() error {
	if strings.TrimSpace(s.HostID) == "" {
		return fmt.Errorf("%w: host id is required", ErrInvalidSignal)
	}
	if !validTruncatedHex(s.RouteKey) {
		return fmt.Errorf("%w: route key must be 32 lowercase hex characters", ErrInvalidSignal)
	}
	if !validTruncatedHex(s.EventID) {
		return fmt.Errorf("%w: event id must be 32 lowercase hex characters", ErrInvalidSignal)
	}
	if !ValidPhase(s.Phase) {
		return fmt.Errorf("%w: unknown phase", ErrInvalidSignal)
	}
	if s.RelayVersion != RelayVersion {
		return fmt.Errorf("%w: relay version must be %d", ErrInvalidSignal, RelayVersion)
	}
	return nil
}

// Config configures the forwarding client.
type Config struct {
	BaseURL    string
	Token      string
	QueueLimit int
	Timeout    time.Duration
	RetryDelay time.Duration
	HTTP       *http.Client
	Logger     *slog.Logger
	// Sleep is a test seam for the bounded retry pause. The default waits on
	// the context so shutdown is not delayed.
	Sleep func(context.Context, time.Duration)
}

// Client owns one bounded coalescing queue and one delivery worker.
type Client struct {
	cfg    Config
	http   *http.Client
	logger *slog.Logger
	sleep  func(context.Context, time.Duration)

	mu      sync.Mutex
	pending map[string]Signal
	order   []string
	notify  chan struct{}

	dropped atomic.Uint64
	sent    atomic.Uint64
	failed  atomic.Uint64
}

// New validates the configuration and builds the client.
func New(cfg Config) (*Client, error) {
	if strings.TrimSpace(cfg.BaseURL) == "" || cfg.Token == "" {
		return nil, errors.New("alerts: base URL and node token are required")
	}
	parsed, err := url.Parse(cfg.BaseURL)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Host == "" {
		return nil, errors.New("alerts: base URL must be an absolute http or https URL")
	}
	if cfg.QueueLimit <= 0 {
		cfg.QueueLimit = DefaultQueueLimit
	}
	if cfg.Timeout <= 0 {
		cfg.Timeout = DefaultTimeout
	}
	if cfg.RetryDelay <= 0 {
		cfg.RetryDelay = DefaultRetryDelay
	}
	if cfg.HTTP == nil {
		cfg.HTTP = &http.Client{Timeout: cfg.Timeout}
	}
	if cfg.Logger == nil {
		cfg.Logger = slog.Default()
	}
	if cfg.Sleep == nil {
		cfg.Sleep = sleepContext
	}
	return &Client{
		cfg:     cfg,
		http:    cfg.HTTP,
		logger:  cfg.Logger,
		sleep:   cfg.Sleep,
		pending: make(map[string]Signal),
		notify:  make(chan struct{}, 1),
	}, nil
}

func sleepContext(ctx context.Context, delay time.Duration) {
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-ctx.Done():
	case <-timer.C:
	}
}

// Enqueue offers one signal to the bounded queue without blocking.
//
// A signal for an already-pending `(host_id, route_key)` replaces the pending
// value in place, so the newest phase always wins and an old alert is never
// delivered after its withdrawal. A brand-new pair beyond the queue limit is
// dropped. It returns whether the signal was accepted.
func (c *Client) Enqueue(signal Signal) bool {
	if c == nil {
		return false
	}
	if err := signal.Validate(); err != nil {
		c.dropped.Add(1)
		return false
	}
	key := signal.HostID + "\n" + signal.RouteKey
	c.mu.Lock()
	if _, exists := c.pending[key]; exists {
		c.pending[key] = signal
		c.mu.Unlock()
		c.wake()
		return true
	}
	if len(c.pending) >= c.cfg.QueueLimit {
		c.mu.Unlock()
		c.dropped.Add(1)
		return false
	}
	c.order = append(c.order, key)
	c.pending[key] = signal
	c.mu.Unlock()
	c.wake()
	return true
}

func (c *Client) wake() {
	select {
	case c.notify <- struct{}{}:
	default:
	}
}

// next removes and returns the oldest pending signal, skipping queue-order
// entries that were already delivered or coalesced away.
func (c *Client) next() (Signal, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for len(c.order) > 0 {
		key := c.order[0]
		c.order[0] = ""
		c.order = c.order[1:]
		if len(c.order) == 0 {
			c.order = nil
		}
		signal, ok := c.pending[key]
		if !ok {
			continue
		}
		delete(c.pending, key)
		return signal, true
	}
	return Signal{}, false
}

// Pending reports the number of queued distinct signals, for diagnostics and
// tests.
func (c *Client) Pending() int {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.pending)
}

// Dropped reports how many signals were rejected by overflow or validation.
func (c *Client) Dropped() uint64 { return c.dropped.Load() }

// Sent reports how many signals Central accepted with a 2xx.
func (c *Client) Sent() uint64 { return c.sent.Load() }

// Failed reports how many signals exhausted their delivery attempts.
func (c *Client) Failed() uint64 { return c.failed.Load() }

// Handle converts and enqueues one validated wire signal from the relay. It is
// safe on a nil client (no Cloud control configuration) and never blocks; the
// relay calls it from the WebSocket read path.
func (c *Client) Handle(_ context.Context, hostID string, signal *whalereinv1.SessionAlertSignal) {
	if c == nil {
		return
	}
	converted, ok := SignalFromProto(hostID, signal)
	if !ok {
		c.dropped.Add(1)
		return
	}
	c.Enqueue(converted)
}

// Run drains the queue until ctx is cancelled. Every request is bounded by the
// configured timeout, so shutdown is bounded by one in-flight request.
func (c *Client) Run(ctx context.Context) {
	if c == nil {
		return
	}
	for {
		signal, ok := c.next()
		if ok {
			c.deliver(ctx, signal)
			continue
		}
		select {
		case <-ctx.Done():
			return
		case <-c.notify:
		}
	}
}

// RunOnce delivers at most one queued signal. It exists so tests and embedded
// callers can drive delivery without the long-running loop.
func (c *Client) RunOnce(ctx context.Context) bool {
	if c == nil {
		return false
	}
	signal, ok := c.next()
	if !ok {
		return false
	}
	c.deliver(ctx, signal)
	return true
}

func (c *Client) deliver(ctx context.Context, signal Signal) {
	attempts := 1
	if retryablePhase(signal.Phase) {
		attempts = 2
	}
	for attempt := 0; attempt < attempts; attempt++ {
		if attempt > 0 {
			c.sleep(ctx, c.cfg.RetryDelay)
			if ctx.Err() != nil {
				c.failed.Add(1)
				return
			}
		}
		err := c.post(ctx, signal)
		if err == nil {
			c.sent.Add(1)
			return
		}
		if ctx.Err() != nil {
			c.failed.Add(1)
			return
		}
		if !retryablePhase(signal.Phase) || attempt+1 >= attempts {
			break
		}
		var statusErr *statusError
		if errors.As(err, &statusErr) && statusErr.code >= 400 && statusErr.code < 500 {
			// A 4xx is a definitive refusal: never retry it.
			break
		}
	}
	c.failed.Add(1)
}

type payload struct {
	HostID          string `json:"host_id"`
	RouteKey        string `json:"route_key"`
	EventID         string `json:"event_id"`
	Phase           string `json:"phase"`
	PendingCount    uint32 `json:"pending_count"`
	TimestampUnixMs int64  `json:"timestamp_unix_ms"`
	RelayVersion    uint32 `json:"relay_version"`
}

func (c *Client) post(ctx context.Context, signal Signal) error {
	body, err := json.Marshal(payload{
		HostID:          signal.HostID,
		RouteKey:        signal.RouteKey,
		EventID:         signal.EventID,
		Phase:           signal.Phase,
		PendingCount:    signal.PendingCount,
		TimestampUnixMs: signal.TimestampUnixMs,
		RelayVersion:    signal.RelayVersion,
	})
	if err != nil {
		return fmt.Errorf("alerts: marshal payload: %w", err)
	}
	requestCtx, cancel := context.WithTimeout(ctx, c.cfg.Timeout)
	defer cancel()
	request, err := http.NewRequestWithContext(requestCtx, http.MethodPost, strings.TrimRight(c.cfg.BaseURL, "/")+"/api/v1/nodes/session-alerts", bytes.NewReader(body))
	if err != nil {
		return fmt.Errorf("alerts: build request: %w", err)
	}
	request.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Accept", "application/json")
	response, err := c.http.Do(request)
	if err != nil {
		return fmt.Errorf("alerts: post: %w", err)
	}
	defer func() { _ = response.Body.Close() }()
	_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, maxResponseBytes))
	if response.StatusCode < 200 || response.StatusCode >= 300 {
		return &statusError{code: response.StatusCode}
	}
	return nil
}

type statusError struct {
	code int
}

func (e *statusError) Error() string {
	return fmt.Sprintf("alerts: Cloud returned %d", e.code)
}

// SignalFromProto converts one validated wire signal into the forwarding
// value. The phase name is derived from the enum, never from a peer string.
func SignalFromProto(hostID string, signal *whalereinv1.SessionAlertSignal) (Signal, bool) {
	if signal == nil {
		return Signal{}, false
	}
	phase, ok := phaseName(signal.GetPhase())
	if !ok {
		return Signal{}, false
	}
	converted := Signal{
		HostID:          hostID,
		RouteKey:        signal.GetRouteKey(),
		EventID:         signal.GetEventId(),
		Phase:           phase,
		PendingCount:    signal.GetPendingCount(),
		TimestampUnixMs: signal.GetTimestampUnixMs(),
		RelayVersion:    signal.GetRelayVersion(),
	}
	if err := converted.Validate(); err != nil {
		return Signal{}, false
	}
	return converted, true
}

func phaseName(value whalereinv1.SessionAlertPhase) (string, bool) {
	switch value {
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING:
		return PhaseRunning, true
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_APPROVAL:
		return PhaseAwaitingApproval, true
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_QUESTION:
		return PhaseAwaitingQuestion, true
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_COMPLETED:
		return PhaseCompleted, true
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_FAILED:
		return PhaseFailed, true
	default:
		return "", false
	}
}
