package ws

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// eventAdmissionStore is a deterministic authoritative grant source for
// EventRouter admission tests. It records durable loads and can simulate an
// unavailable or stalled authority.
type eventAdmissionStore struct {
	mu      sync.Mutex
	grants  map[string]store.AdmissionGrant
	loadErr error
	loads   int
	block   chan struct{}
}

func newEventAdmissionStore() *eventAdmissionStore {
	return &eventAdmissionStore{grants: map[string]store.AdmissionGrant{}}
}

func eventGrantKey(hostID, deviceID string) string { return hostID + "\x00" + deviceID }

func (s *eventAdmissionStore) put(grant store.AdmissionGrant) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.grants[eventGrantKey(grant.HostID, grant.DeviceID)] = grant
}

func (s *eventAdmissionStore) setInactive(hostID, deviceID string, generation uint64) {
	s.put(store.AdmissionGrant{
		HostID: hostID, DeviceID: deviceID, Active: false,
		GrantGeneration: generation, EnrollmentGeneration: 1,
	})
}

func (s *eventAdmissionStore) loadCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.loads
}

func (s *eventAdmissionStore) AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	s.mu.Lock()
	s.loads++
	err := s.loadErr
	grant, ok := s.grants[eventGrantKey(hostID, deviceID)]
	block := s.block
	s.mu.Unlock()
	if block != nil {
		select {
		case <-block:
		case <-ctx.Done():
			return store.AdmissionGrant{}, ctx.Err()
		}
	}
	if err != nil {
		return store.AdmissionGrant{}, err
	}
	if !ok {
		return store.AdmissionGrant{}, store.ErrNotFound
	}
	return grant, nil
}

func (s *eventAdmissionStore) ListAdmissionGrants(context.Context) ([]store.AdmissionGrant, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	items := make([]store.AdmissionGrant, 0, len(s.grants))
	for _, grant := range s.grants {
		items = append(items, grant)
	}
	return items, nil
}

func (s *eventAdmissionStore) ListHostGrants(_ context.Context, hostID string) ([]store.AdmissionGrant, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	items := make([]store.AdmissionGrant, 0)
	for _, grant := range s.grants {
		if grant.HostID == hostID {
			items = append(items, grant)
		}
	}
	return items, nil
}

// recordingEventPublisher counts Device event publications without a live
// WebSocket transport.
type recordingEventPublisher struct {
	published int
}

func (p *recordingEventPublisher) PublishDeviceEvent(context.Context, string, string, []byte) error {
	p.published++
	return nil
}

func newEventTestAdmission(t *testing.T, source admission.Store, config admission.Config) *admission.Service {
	t.Helper()
	if config.TTL <= 0 {
		config.TTL = time.Minute
	}
	if config.LoadTimeout <= 0 {
		config.LoadTimeout = 100 * time.Millisecond
	}
	service, err := admission.New(admission.Dependencies{
		Store:  source,
		Config: config,
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatalf("admission.New: %v", err)
	}
	return service
}

func eventEnvelopeBytes(t *testing.T, hostID, deviceID string) []byte {
	t.Helper()
	payload, err := proto.Marshal(&whalereinv1.EventEnvelope{
		HostId: hostID, DeviceId: deviceID, RelayVersion: RelayEpoch,
	})
	if err != nil {
		t.Fatalf("marshal event: %v", err)
	}
	return payload
}

// TestEventRouterPublishesAfterAdmissionTTLExpiry proves that a live grant is
// not misclassified as unknown after the creation-based admission TTL elapses.
// The first control event after an idle gap must be delivered, not ACKed and
// silently dropped.
func TestEventRouterPublishesAfterAdmissionTTLExpiry(t *testing.T) {
	source := newEventAdmissionStore()
	source.put(store.AdmissionGrant{
		HostID: "h1", DeviceID: "d1", Active: true,
		GrantGeneration: 1, EnrollmentGeneration: 1,
	})
	service := newEventTestAdmission(t, source, admission.Config{
		TTL: 20 * time.Millisecond, LoadTimeout: 100 * time.Millisecond,
	})
	ctx := context.Background()
	if allowed, err := service.Authorize(ctx, "h1", "d1"); err != nil || !allowed {
		t.Fatalf("warm grant: allowed=%v err=%v", allowed, err)
	}
	if got := source.loadCount(); got != 1 {
		t.Fatalf("warm loads = %d, want 1", got)
	}
	// Let the cache entry pass its TTL without refreshing it.
	time.Sleep(80 * time.Millisecond)

	publisher := &recordingEventPublisher{}
	router, err := NewEventRouter(EventRouterDependencies{Admission: service, Publisher: publisher})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	payload := eventEnvelopeBytes(t, "h1", "d1")
	if err := router.Handle(ctx, "h1", payload); err != nil {
		t.Fatalf("Handle after TTL: %v", err)
	}
	if publisher.published != 1 {
		t.Fatalf("active-grant control event dropped after admission TTL: published=%d want 1", publisher.published)
	}
	// The cache miss must be resolved by one bounded authoritative load, not
	// by a background refresh or repeated lookups.
	if got := source.loadCount(); got != 2 {
		t.Fatalf("loads after one expired-cache event = %d, want 2", got)
	}
}

// TestEventRouterPublishesOnColdAdmissionCache proves that the first control
// event after an Access restart or eviction is delivered when the hot cache is
// cold but durable authority is live.
func TestEventRouterPublishesOnColdAdmissionCache(t *testing.T) {
	source := newEventAdmissionStore()
	source.put(store.AdmissionGrant{
		HostID: "h1", DeviceID: "d1", Active: true,
		GrantGeneration: 1, EnrollmentGeneration: 1,
	})
	service := newEventTestAdmission(t, source, admission.Config{TTL: time.Minute, LoadTimeout: 100 * time.Millisecond})
	publisher := &recordingEventPublisher{}
	router, err := NewEventRouter(EventRouterDependencies{Admission: service, Publisher: publisher})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	ctx := context.Background()
	if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "d1")); err != nil {
		t.Fatalf("Handle on cold cache: %v", err)
	}
	if publisher.published != 1 {
		t.Fatalf("active-grant control event dropped on cold cache: published=%d want 1", publisher.published)
	}
	if got := source.loadCount(); got != 1 {
		t.Fatalf("cold-cache event loads = %d, want 1", got)
	}
}

// TestEventRouterDropsRevokedGrantlessAndDeniedEvents keeps fail-closed
// behavior: only a live grant may route a control event. The last pair is a
// live control proving the router is still able to publish.
func TestEventRouterDropsRevokedGrantlessAndDeniedEvents(t *testing.T) {
	source := newEventAdmissionStore()
	source.setInactive("h1", "revoked", 2)
	source.put(store.AdmissionGrant{
		HostID: "h1", DeviceID: "revoked-after-ttl", Active: true,
		GrantGeneration: 1, EnrollmentGeneration: 1,
	})
	source.put(store.AdmissionGrant{
		HostID: "h1", DeviceID: "denied", Active: true,
		GrantGeneration: 1, EnrollmentGeneration: 1,
	})
	source.put(store.AdmissionGrant{
		HostID: "h1", DeviceID: "live", Active: true,
		GrantGeneration: 1, EnrollmentGeneration: 1,
	})
	service := newEventTestAdmission(t, source, admission.Config{
		TTL: 20 * time.Millisecond, LoadTimeout: 100 * time.Millisecond,
	})
	ctx := context.Background()
	router, err := NewEventRouter(EventRouterDependencies{
		Admission: service, Publisher: &recordingEventPublisher{},
	})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}

	// A durable revoked grant row is loaded and denied, not treated as unknown.
	if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "revoked")); err != nil {
		t.Fatalf("Handle revoked: %v", err)
	}
	// A grant that disappears while cached is denied after the TTL.
	if allowed, err := service.Authorize(ctx, "h1", "revoked-after-ttl"); err != nil || !allowed {
		t.Fatalf("warm revocable grant: allowed=%v err=%v", allowed, err)
	}
	source.setInactive("h1", "revoked-after-ttl", 2)
	time.Sleep(80 * time.Millisecond)
	if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "revoked-after-ttl")); err != nil {
		t.Fatalf("Handle revoked-after-ttl: %v", err)
	}
	// A pair with no durable grant at all is denied.
	if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "grantless")); err != nil {
		t.Fatalf("Handle grantless: %v", err)
	}
	// A scoped denial fences an otherwise active grant immediately.
	if allowed, err := service.Authorize(ctx, "h1", "denied"); err != nil || !allowed {
		t.Fatalf("warm denied grant: allowed=%v err=%v", allowed, err)
	}
	service.Deny("h1", "denied")
	if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "denied")); err != nil {
		t.Fatalf("Handle denied: %v", err)
	}

	publisher := &recordingEventPublisher{}
	live, err := NewEventRouter(EventRouterDependencies{Admission: service, Publisher: publisher})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	if err := live.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", "live")); err != nil {
		t.Fatalf("Handle live: %v", err)
	}
	if publisher.published != 1 {
		t.Fatalf("published = %d, want only the live grant published", publisher.published)
	}

	// None of the dropped pairs may have reached the publisher.
	all := &recordingEventPublisher{}
	router, err = NewEventRouter(EventRouterDependencies{Admission: service, Publisher: all})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	for _, device := range []string{"revoked", "revoked-after-ttl", "grantless", "denied"} {
		if err := router.Handle(ctx, "h1", eventEnvelopeBytes(t, "h1", device)); err != nil {
			t.Fatalf("Handle %s: %v", device, err)
		}
	}
	if all.published != 0 {
		t.Fatalf("denied events published = %d, want 0", all.published)
	}
}

// TestEventRouterFailsClosedOnGrantLoadError proves a transient authority
// failure drops the event and reports the route failure rather than inventing
// an authorization decision.
func TestEventRouterFailsClosedOnGrantLoadError(t *testing.T) {
	source := newEventAdmissionStore()
	source.loadErr = errors.New("grant store unavailable")
	service := newEventTestAdmission(t, source, admission.Config{TTL: time.Minute, LoadTimeout: 50 * time.Millisecond})
	publisher := &recordingEventPublisher{}
	router, err := NewEventRouter(EventRouterDependencies{Admission: service, Publisher: publisher})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	err = router.Handle(context.Background(), "h1", eventEnvelopeBytes(t, "h1", "d1"))
	if err == nil {
		t.Fatal("grant load failure was reported as a successful route")
	}
	if publisher.published != 0 {
		t.Fatalf("event published while grant load failed: published=%d", publisher.published)
	}
}

// TestEventRouterBoundsStalledGrantLoad proves a stalled authority cannot hold
// the reliable control lane open indefinitely: the lookup is bounded by the
// configured admission load timeout and the event is dropped.
func TestEventRouterBoundsStalledGrantLoad(t *testing.T) {
	source := newEventAdmissionStore()
	block := make(chan struct{})
	source.block = block
	t.Cleanup(func() { close(block) })
	service := newEventTestAdmission(t, source, admission.Config{TTL: time.Minute, LoadTimeout: 25 * time.Millisecond})
	publisher := &recordingEventPublisher{}
	router, err := NewEventRouter(EventRouterDependencies{Admission: service, Publisher: publisher})
	if err != nil {
		t.Fatalf("NewEventRouter: %v", err)
	}
	started := time.Now()
	err = router.Handle(context.Background(), "h1", eventEnvelopeBytes(t, "h1", "d1"))
	elapsed := time.Since(started)
	if err == nil {
		t.Fatal("stalled grant load was reported as a successful route")
	}
	if publisher.published != 0 {
		t.Fatalf("event published while grant load stalled: published=%d", publisher.published)
	}
	if elapsed > time.Second {
		t.Fatalf("stalled grant load was not bounded by LoadTimeout: elapsed=%s", elapsed)
	}
}
