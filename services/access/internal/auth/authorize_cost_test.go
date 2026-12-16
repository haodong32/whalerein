package auth

import (
	"context"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// This file pins the authority cost of one request-lane frame. The request lane
// calls Auth.AuthorizeHost exactly once per submission, read and heartbeat
// (services/access/internal/requestlane/requestlane.go:131, :173, :235), so one
// AuthorizeHost call here is one read or heartbeat frame in production.
//
// The contract is deliberately split in two:
//
//   - The grant half is served from the bounded admission cache: the first
//     frame for a Host/Device pair performs one durable AdmissionGrantFor read
//     and every later frame inside the cache window performs none. A cache miss
//     (TTL expiry, eviction, a cold node) reloads at most once per key.
//   - The managed-session half performs two durable store reads on every frame
//     (ActiveDeviceSession plus the single-row DeviceSessionAllowsHost check).
//     That half is not cached and is the measured per-frame cost of the
//     #36/#37 rechecks in external/managed mode.
//
// The counts are asserted without sleeping or measuring time, so the test is
// deterministic; the cache window is exercised by repeated frames, not by a
// clock.

const (
	costHost   = "host-cost"
	costDevice = "device-cost"
)

// countingGrantSource counts the durable grant reads behind the admission
// cache and also serves a reconcile listing, so the real admission.Service can
// be used instead of a hand-written stand-in.
type countingGrantSource struct {
	*fakeStore
	mu    sync.Mutex
	loads int
}

func (c *countingGrantSource) AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	c.mu.Lock()
	c.loads++
	c.mu.Unlock()
	return c.fakeStore.AdmissionGrantFor(ctx, hostID, deviceID)
}

func (c *countingGrantSource) ListAdmissionGrants(context.Context) ([]store.AdmissionGrant, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	grants := make([]store.AdmissionGrant, 0, len(c.fakeStore.grants))
	for key, active := range c.fakeStore.grants {
		hostID, deviceID := splitGrantKey(key)
		grants = append(grants, store.AdmissionGrant{
			HostID: hostID, DeviceID: deviceID, Active: active, GrantGeneration: 1,
		})
	}
	return grants, nil
}

func (c *countingGrantSource) grantLoads() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.loads
}

func splitGrantKey(key string) (hostID, deviceID string) {
	for i := 0; i < len(key); i++ {
		if key[i] == '|' {
			return key[:i], key[i+1:]
		}
	}
	return key, ""
}

// countingSessions counts the durable managed-session reads performed by
// AuthorizeHost. DeviceSessionAllowsHost models the production store's
// single-row check (services/access/internal/store/device_sessions.go:119),
// which is the fast path sessionAllowsHost selects when the store implements
// it.
type countingSessions struct {
	*managedAuthFixture
	mu     sync.Mutex
	active int
	allows int
}

func (c *countingSessions) ActiveDeviceSession(ctx context.Context, id string, now time.Time) (store.DeviceSession, error) {
	c.mu.Lock()
	c.active++
	c.mu.Unlock()
	return c.managedAuthFixture.ActiveDeviceSession(ctx, id, now)
}

func (c *countingSessions) DeviceSessionAllowsHost(_ context.Context, _ store.DeviceSession, hostID string) (bool, error) {
	c.mu.Lock()
	c.allows++
	c.mu.Unlock()
	return c.managedAuthFixture.hosts[hostID], c.managedAuthFixture.err
}

func (c *countingSessions) reads() (active, allows int) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.active, c.allows
}

type authorityCostFixture struct {
	service  *Service
	grants   *countingGrantSource
	sessions *countingSessions
	identity Identity
}

func newAuthorityCostFixture(t *testing.T, withSession bool) *authorityCostFixture {
	t.Helper()
	source := newFakeStore()
	source.grants[grantKey(costHost, costDevice)] = true
	counting := &countingGrantSource{fakeStore: source}
	cache, err := admission.New(admission.Dependencies{
		Store:   counting,
		Config:  admission.Config{},
		Metrics: diagnostics.NewMetrics(),
	})
	if err != nil {
		t.Fatalf("new admission: %v", err)
	}
	sessions := &countingSessions{managedAuthFixture: &managedAuthFixture{
		permit: store.DeviceSession{
			ID: "session-cost", DeviceID: costDevice, Revision: 1,
			ExpiresAt: time.Now().Add(time.Hour),
		},
		hosts: map[string]bool{costHost: true},
	}}
	service, err := New(Dependencies{
		Store:     counting,
		Sessions:  sessions,
		Admission: cache,
		Enforcer:  &fakeEnforcer{},
		Presence:  &fakePresence{online: map[string]bool{}},
		Transport: &fakeTransport{},
		Metrics:   diagnostics.NewMetrics(),
		Masker:    diagnostics.NewMaskerWithKey([]byte("test")),
		Logger:    slog.New(slog.NewTextHandler(io.Discard, nil)),
		Config:    Config{SessionAuthorityRevision: ""},
	})
	if err != nil {
		t.Fatalf("new auth: %v", err)
	}
	identity := Identity{DeviceID: costDevice}
	if withSession {
		identity.SessionID = "session-cost"
	}
	return &authorityCostFixture{
		service: service, grants: counting, sessions: sessions, identity: identity,
	}
}

// TestReadAndHeartbeatFramesReuseTheWarmGrantDecision is the contract for the
// admission half: one durable grant read admits the first frame, and repeated
// frames inside the cache window add none.
func TestReadAndHeartbeatFramesReuseTheWarmGrantDecision(t *testing.T) {
	fixture := newAuthorityCostFixture(t, false)
	ctx := context.Background()

	if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
		t.Fatalf("first frame: %v", err)
	}
	if loads := fixture.grants.grantLoads(); loads != 1 {
		t.Fatalf("first frame performed %d durable grant reads, want 1", loads)
	}
	if active, allows := fixture.sessions.reads(); active != 0 || allows != 0 {
		t.Fatalf("sessionless frame read a managed session: active=%d allows=%d", active, allows)
	}

	const frames = 100
	for frame := 0; frame < frames; frame++ {
		if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
			t.Fatalf("warm frame %d: %v", frame, err)
		}
	}
	if loads := fixture.grants.grantLoads(); loads != 1 {
		t.Fatalf("%d warm frames performed %d durable grant reads, want 0 extra", frames, loads-1)
	}
}

// TestManagedSessionFramesReadTheStoreEveryTime pins the other half of the
// contract: a managed App session is revalidated durably on every frame even
// when the grant decision is warm. This is the measured per-read/heartbeat cost
// of the #36/#37 rechecks, and it is intentionally not absorbed by the grant
// cache.
func TestManagedSessionFramesReadTheStoreEveryTime(t *testing.T) {
	fixture := newAuthorityCostFixture(t, true)
	ctx := context.Background()

	if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
		t.Fatalf("first frame: %v", err)
	}
	if loads := fixture.grants.grantLoads(); loads != 1 {
		t.Fatalf("first frame performed %d durable grant reads, want 1", loads)
	}
	if active, allows := fixture.sessions.reads(); active != 1 || allows != 1 {
		t.Fatalf("first frame session reads = active %d allows %d, want 1/1", active, allows)
	}

	const frames = 100
	for frame := 0; frame < frames; frame++ {
		if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
			t.Fatalf("frame %d: %v", frame, err)
		}
	}
	if loads := fixture.grants.grantLoads(); loads != 1 {
		t.Fatalf("%d warm frames added %d durable grant reads, want 0", frames, loads-1)
	}
	// Two durable reads per frame: the session row and the Host scope check.
	if active, allows := fixture.sessions.reads(); active != frames+1 || allows != frames+1 {
		t.Fatalf("session reads = active %d allows %d, want %d/%d (2 per frame)",
			active, allows, frames+1, frames+1)
	}
}

// TestFailedSessionFrameDoesNotEvictTheWarmGrant documents that a frame the
// managed-session check rejects does not evict the warm grant decision: the
// next frame for the same pair still performs no durable grant read.
func TestFailedSessionFrameDoesNotEvictTheWarmGrant(t *testing.T) {
	fixture := newAuthorityCostFixture(t, true)
	ctx := context.Background()

	if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
		t.Fatalf("warm frame: %v", err)
	}
	fixture.sessions.managedAuthFixture.err = store.ErrNotFound
	if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err == nil {
		t.Fatal("a frame whose session row vanished was authorized")
	}
	fixture.sessions.managedAuthFixture.err = nil
	if err := fixture.service.AuthorizeHost(ctx, fixture.identity, costHost); err != nil {
		t.Fatalf("recovered frame: %v", err)
	}
	if loads := fixture.grants.grantLoads(); loads != 1 {
		t.Fatalf("grant cache reloaded after a session failure: %d loads", loads)
	}
}
