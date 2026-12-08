package sync

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Defaults for the durable sync channel. They are conservative: a 20 second
// hold stays below common CDN origin idle timeouts, and every request has its
// own bounded timeout so a stalled connection can never wedge the loop.
const (
	DefaultHold           = 20 * time.Second
	MaxHold               = 60 * time.Second
	MinHold               = time.Second
	DefaultReportInterval = 60 * time.Second
	DefaultRequestTimeout = 10 * time.Second
	DefaultPushTimeout    = 5 * time.Second

	// holdDecayThreshold is the number of consecutive hold-pressure failures
	// (504, 524 or a reset connection) after which the hold is halved.
	holdDecayThreshold = 2
	// maxBackoff bounds delay for ordinary transport failures.
	maxBackoff = 5 * time.Second
	// initialBackoff is the first retry delay after a transport failure.
	initialBackoff = 250 * time.Millisecond
	// holdPressureBackoff reconnects quickly after a proxy cut.
	holdPressureBackoff = 100 * time.Millisecond
	// retryInterval is how long a delivered event or request waits for its
	// receipt before it is sent again with the same stable id.
	retryInterval = time.Second
	// maxBatch bounds the events and acknowledgements claimed for one request.
	// maxRequestsPerEnvelope separately bounds request items because the account
	// service rejects a whole envelope carrying more than 64 requests, and the
	// same oversized batch would be retried forever.
	maxBatch               = 100
	maxRequestsPerEnvelope = 64
	// maxReportedApplied bounds the applied map entries in one poll. The
	// account service rejects an envelope with more than 1024 entries, while a
	// long-lived node keeps one row per session/device resource. The report
	// therefore rotates a bounded window; Cloud merges every window and the
	// per-kind digest converges once the full map has been reported.
	maxReportedApplied = 1024
	// maxResponseBytes bounds one Cloud response.
	maxResponseBytes = 4 << 20

	// KindHostRouteAttach carries one verified Host route proof.
	KindHostRouteAttach = "host_route_attach"
	// KindHostRouteClose carries one terminal Host route close.
	KindHostRouteClose = "host_route_close"
	// KindRouteInventory reconciles terminal routes observed by this node.
	KindRouteInventory = "route_inventory"
	// KindAuthorityRenewal asks Cloud to sign an App-session permit batch.
	KindAuthorityRenewal = "authority_renewal"

	// EventResultApplied means Cloud committed the event.
	EventResultApplied = "applied"
	// EventResultRefused means Cloud definitively refused the event.
	EventResultRefused = "refused"
	// EventResultStale means the carried generation is already superseded.
	EventResultStale = "stale"
	// EventResultConflict means the carried generation conflicts with current
	// state.
	EventResultConflict = "conflict"
)

// ErrRequestDeadline reports that a synchronous request received no response
// before its deadline.
var ErrRequestDeadline = errors.New("sync: request deadline exceeded")

// ResponseError reports a per-request error returned by Cloud.
type ResponseError struct {
	Message string
}

func (e *ResponseError) Error() string {
	if e == nil || e.Message == "" {
		return "sync: request failed"
	}
	return "sync: request failed: " + e.Message
}

// HTTPError reports a non-2xx sync response.
type HTTPError struct {
	StatusCode int
	Body       string
}

func (e *HTTPError) Error() string {
	if e.Body == "" {
		return fmt.Sprintf("sync: sync endpoint returned %d", e.StatusCode)
	}
	return fmt.Sprintf("sync: sync endpoint returned %d: %s", e.StatusCode, e.Body)
}

// Health is the content-free heartbeat reported on every sync.
type Health struct {
	Ready                  bool
	Capacity               uint32
	HostCount              uint32
	AppliedPolicyRevisions []string
	BootID                 string
	NICInterface           string
	NICScope               string
	NICTxBytes             uint64
	NICRxBytes             uint64
}

// Config identifies one node and its channel tunables.
type Config struct {
	BaseURL     string
	Token       string
	NodeID      string
	Incarnation string
	RegionID    string
	HTTPSURL    string
	MQTTURL     string
	Version     string
	Capacity    uint32
	// NICScope advertises host or container on the hello. It defaults to host
	// so an existing caller keeps the native deployment shape.
	NICScope string

	Hold           time.Duration
	ReportInterval time.Duration
	RequestTimeout time.Duration
	PushTimeout    time.Duration

	// State returns ready or draining. A change is advertised with the next
	// hello.
	State func() string
	// Health supplies the heartbeat fields. It must not block.
	Health func(context.Context) Health
	// NextSequence returns a durable monotonically increasing health sequence.
	// Nil keeps an in-process counter.
	NextSequence func(context.Context) (uint64, error)
	// OnSuccess observes each accepted response. It must not block.
	OnSuccess func(time.Time)
}

// Client owns the poll loop, the push worker and the durable handler registry.
type Client struct {
	store  *store.Store
	config Config
	logger *slog.Logger
	http   *http.Client
	clock  func() time.Time

	handlersMu sync.RWMutex
	handlers   map[string]Handler
	queries    map[string]QueryHandler

	queryResultsMu sync.Mutex
	queryResults   []*whalereinv1.NodeSyncQueryResult

	waitersMu sync.Mutex
	waiters   map[string]chan requestOutcome

	wake chan struct{}

	holdMu         sync.Mutex
	hold           time.Duration
	hintHold       time.Duration
	failures       int
	backoff        time.Duration
	nextSyncAfter  time.Duration
	reportInterval time.Duration
	placement      bool

	helloMu      sync.Mutex
	helloFacts   string
	registeredAt time.Time

	sequence atomic.Uint64

	appliedOffset atomic.Uint64
}

type requestOutcome struct {
	payload *whalereinv1.NodeSyncPayload
	err     error
}

// New builds a sync client. The store must already be migrated.
func New(config Config, db *store.Store, logger *slog.Logger) (*Client, error) {
	if db == nil {
		return nil, errors.New("sync: store is required")
	}
	if strings.TrimSpace(config.BaseURL) == "" || strings.TrimSpace(config.Token) == "" ||
		strings.TrimSpace(config.NodeID) == "" || strings.TrimSpace(config.Incarnation) == "" {
		return nil, errors.New("sync: base URL, token, node id and incarnation are required")
	}
	parsed, err := url.Parse(config.BaseURL)
	if err != nil || parsed.Scheme == "" || parsed.Host == "" {
		return nil, errors.New("sync: base URL must be absolute")
	}
	if config.Hold <= 0 {
		config.Hold = DefaultHold
	}
	if config.Hold > MaxHold {
		config.Hold = MaxHold
	}
	if config.ReportInterval <= 0 {
		config.ReportInterval = DefaultReportInterval
	}
	if config.RequestTimeout <= 0 {
		config.RequestTimeout = DefaultRequestTimeout
	}
	if config.PushTimeout <= 0 {
		config.PushTimeout = DefaultPushTimeout
	}
	if config.Version == "" {
		config.Version = "1"
	}
	if config.NICScope == "" {
		config.NICScope = "host"
	}
	if logger == nil {
		logger = slog.Default()
	}
	return &Client{
		store:          db,
		config:         config,
		logger:         logger,
		http:           &http.Client{},
		clock:          func() time.Time { return time.Now().UTC() },
		handlers:       map[string]Handler{},
		queries:        map[string]QueryHandler{},
		waiters:        map[string]chan requestOutcome{},
		wake:           make(chan struct{}, 1),
		hold:           config.Hold,
		reportInterval: config.ReportInterval,
		registeredAt:   time.Now().UTC(),
	}, nil
}

// ReportInterval returns the current usage cadence, including Cloud hints.
func (c *Client) ReportInterval() time.Duration {
	if c == nil {
		return DefaultReportInterval
	}
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	return c.reportInterval
}

// Hold returns the current long-poll hold.
func (c *Client) Hold() time.Duration {
	if c == nil {
		return DefaultHold
	}
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	return c.hold
}

// PlacementEligible reports the last Cloud placement hint.
func (c *Client) PlacementEligible() bool {
	if c == nil {
		return false
	}
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	return c.placement
}

// EnqueueEvent persists one node event with a stable id and wakes the push
// worker. A repeated key reuses the same durable row, so a caller can retry an
// enqueue after a crash without creating a second event.

// maxEventID is the protocol bound on a node event id.
const maxEventID = 96

// validEventID matches the stable id alphabet Cloud accepts. The hash fallback
// already satisfies it; this keeps a caller-provided short id honest.
func validEventID(id string) bool {
	if id == "." || id == ".." {
		return false
	}
	for _, r := range id {
		switch {
		case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9',
			r == '_', r == '.', r == ':', r == '-':
		default:
			return false
		}
	}
	return true
}

func (c *Client) EnqueueEvent(ctx context.Context, kind string, payload *whalereinv1.NodeSyncPayload, key string) (string, error) {
	if c == nil || c.store == nil {
		return "", errors.New("sync: client is not configured")
	}
	if kind == "" {
		return "", errors.New("sync: event kind is required")
	}
	raw, err := marshalPayload(payload)
	if err != nil {
		return "", err
	}
	eventID := key
	if eventID == "" {
		eventID, err = newID()
		if err != nil {
			return "", err
		}
	} else if len(eventID) > maxEventID || !validEventID(eventID) {
		// A logical key may be a readable, longer natural key. The wire id is
		// bounded by Cloud's 96-character contract and the same key must always
		// map to the same id, so hash it instead of rejecting the operation.
		sum := sha256.Sum256([]byte(eventID))
		eventID = hex.EncodeToString(sum[:])
	}
	if err := c.store.EnqueueNodeSyncOutboxItem(ctx, store.NodeSyncOutboxItem{
		EventID: eventID, Kind: kind, Payload: raw, CreatedAt: c.clock(),
	}); err != nil {
		return "", err
	}
	c.kickPush()
	return eventID, nil
}

// PushTimeout returns the configured bound for one push round trip.
func (c *Client) PushTimeout() time.Duration {
	if c == nil || c.config.PushTimeout <= 0 {
		return DefaultPushTimeout
	}
	return c.config.PushTimeout
}

// RequestTimeout returns the configured bound for one synchronous request.
func (c *Client) RequestTimeout() time.Duration {
	if c == nil || c.config.RequestTimeout <= 0 {
		return DefaultRequestTimeout
	}
	return c.config.RequestTimeout
}

// PushEvent durably enqueues one event under a stable key, sends one push
// request containing exactly that event and waits for its event_result. A
// transport error or timeout returns an error and leaves the durable event in
// the outbox for the push worker to retry with the same id; the caller must not
// treat that error as a definitive refusal. An event_result is terminal, so a
// refusal or stale answer also settles the durable row.
func (c *Client) PushEvent(ctx context.Context, kind string, payload *whalereinv1.NodeSyncPayload, key string, timeout time.Duration) (*whalereinv1.NodeSyncEventResult, error) {
	if c == nil || c.store == nil {
		return nil, errors.New("sync: client is not configured")
	}
	if kind == "" {
		return nil, errors.New("sync: event kind is required")
	}
	eventID, err := c.EnqueueEvent(ctx, kind, payload, key)
	if err != nil {
		return nil, err
	}
	if timeout <= 0 {
		timeout = c.PushTimeout()
	}
	request := &whalereinv1.NodeSyncRequest{
		NodeId: c.config.NodeID, Incarnation: c.config.Incarnation,
		// A push can be the first request after process start, before the poll
		// loop has sent hello. Including it makes attach/inventory usable
		// immediately; nextHello is idempotent for the process lifetime.
		Hello: c.nextHello(), Health: c.health(ctx), Push: true,
		Events: []*whalereinv1.NodeSyncEvent{{
			EventId: eventID, Kind: kind, Payload: payload,
		}},
	}
	response, err := c.post(ctx, request, timeout)
	if err != nil {
		return nil, err
	}
	for _, result := range response.GetEventResults() {
		if result.GetEventId() != eventID {
			continue
		}
		if err := c.store.AckNodeSyncOutbox(ctx, []string{eventID}); err != nil {
			c.logger.Warn("node sync event ack failed", "error", err.Error())
		}
		return result, nil
	}
	// Cloud accepted the request without a result for this event. Keep the
	// durable row so the push worker retries it with the same id.
	return nil, fmt.Errorf("sync: push event %q received no event result", eventID)
}

// Request persists one node request, wakes the push worker and waits for
// Cloud's response until the deadline. A request that outlives its deadline is
// expired and never delivered again.
func (c *Client) Request(ctx context.Context, kind string, payload *whalereinv1.NodeSyncPayload, deadline time.Time) (*whalereinv1.NodeSyncPayload, error) {
	if c == nil || c.store == nil {
		return nil, errors.New("sync: client is not configured")
	}
	if kind == "" {
		return nil, errors.New("sync: request kind is required")
	}
	if deadline.IsZero() {
		deadline = c.clock().Add(c.config.RequestTimeout)
	}
	if !deadline.After(c.clock()) {
		return nil, ErrRequestDeadline
	}
	raw, err := marshalPayload(payload)
	if err != nil {
		return nil, err
	}
	requestID, err := newID()
	if err != nil {
		return nil, err
	}
	// Register the waiter before the durable row can be claimed. The push
	// worker may be awake and send the request as soon as the insert commits;
	// registering afterwards could drop a first answer and ack the row with no
	// caller left to receive it.
	waiter := make(chan requestOutcome, 1)
	c.waitersMu.Lock()
	c.waiters[requestID] = waiter
	c.waitersMu.Unlock()
	defer func() {
		c.waitersMu.Lock()
		if current, ok := c.waiters[requestID]; ok && current == waiter {
			delete(c.waiters, requestID)
		}
		c.waitersMu.Unlock()
	}()
	if err := c.store.EnqueueNodeSyncOutboxItem(ctx, store.NodeSyncOutboxItem{
		EventID: requestID, Kind: kind, Payload: raw, Request: true,
		Deadline: deadline, CreatedAt: c.clock(),
	}); err != nil {
		return nil, err
	}
	c.kickPush()
	timer := time.NewTimer(time.Until(deadline))
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case <-timer.C:
		_ = c.store.ExpireNodeSyncRequests(context.Background(), c.clock())
		return nil, ErrRequestDeadline
	case outcome := <-waiter:
		return outcome.payload, outcome.err
	}
}

func (c *Client) kickPush() {
	select {
	case c.wake <- struct{}{}:
	default:
	}
}

func (c *Client) completeRequest(requestID string, payload *whalereinv1.NodeSyncPayload, message string) {
	c.waitersMu.Lock()
	waiter := c.waiters[requestID]
	delete(c.waiters, requestID)
	c.waitersMu.Unlock()
	_ = c.store.AckNodeSyncOutbox(context.Background(), []string{requestID})
	if waiter == nil {
		return
	}
	if message != "" {
		waiter <- requestOutcome{err: &ResponseError{Message: message}}
		return
	}
	waiter <- requestOutcome{payload: payload}
}

func marshalPayload(payload *whalereinv1.NodeSyncPayload) ([]byte, error) {
	if payload == nil {
		return nil, errors.New("sync: payload is required")
	}
	raw, err := protojsonMarshal(payload)
	if err != nil {
		return nil, fmt.Errorf("sync: encode payload: %w", err)
	}
	return raw, nil
}

func newID() (string, error) {
	var raw [16]byte
	if _, err := rand.Read(raw[:]); err != nil {
		return "", fmt.Errorf("sync: generate id: %w", err)
	}
	return hex.EncodeToString(raw[:]), nil
}

func (c *Client) health(ctx context.Context) *whalereinv1.NodeSyncHealth {
	health := Health{Ready: c.state() != "draining"}
	if c.config.Health != nil {
		health = c.config.Health(ctx)
	}
	sequence := c.sequence.Add(1)
	if c.config.NextSequence != nil {
		if durable, err := c.config.NextSequence(ctx); err == nil {
			sequence = durable
		}
	}
	capacity := c.config.Capacity
	if health.Capacity != 0 {
		capacity = health.Capacity
	}
	return &whalereinv1.NodeSyncHealth{
		Sequence: sequence, Ready: health.Ready, Capacity: capacity,
		HostCount:              health.HostCount,
		AppliedPolicyRevisions: health.AppliedPolicyRevisions,
		BootId:                 health.BootID,
		NicInterface:           health.NICInterface,
		NicScope:               health.NICScope,
		NicTxBytes:             health.NICTxBytes,
		NicRxBytes:             health.NICRxBytes,
		ObservedAtUnixMs:       c.clock().UnixMilli(),
	}
}

func (c *Client) state() string {
	if c.config.State != nil {
		if state := c.config.State(); state != "" {
			return state
		}
	}
	return "ready"
}

// resetHello forgets that the hello facts were advertised. It runs when a
// request carrying the hello was not accepted, so the next attempt registers
// the incarnation again instead of polling as an unknown node forever.
func (c *Client) resetHello() {
	c.helloMu.Lock()
	c.helloFacts = ""
	c.helloMu.Unlock()
}

// nextHello returns a hello only for the first poll of this process or after an
// advertised fact changed.
func (c *Client) nextHello() *whalereinv1.NodeSyncHello {
	c.helloMu.Lock()
	defer c.helloMu.Unlock()
	facts := strings.Join([]string{
		c.config.Version, c.config.RegionID, c.config.HTTPSURL, c.config.MQTTURL,
		fmt.Sprint(c.config.Capacity), c.state(), c.config.NICScope,
	}, "\x00")
	if facts == c.helloFacts {
		return nil
	}
	c.helloFacts = facts
	return &whalereinv1.NodeSyncHello{
		Version: c.config.Version, RegionId: c.config.RegionID,
		HttpsUrl: c.config.HTTPSURL, MqttUrl: c.config.MQTTURL,
		Capacity: c.config.Capacity, State: c.state(), NicScope: c.config.NICScope,
		RegisteredAtUnixMs: c.registeredAt.UnixMilli(),
	}
}
