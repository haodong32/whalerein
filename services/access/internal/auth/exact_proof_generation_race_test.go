package auth

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/enforce"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// supersedingExactGrantStore simulates a fresh pairing committing and becoming
// locally admitted after the exact durable revocation but before enforcement.
type supersedingExactGrantStore struct {
	*fakeStore
	afterRevoke func()
}

func (s *supersedingExactGrantStore) RevokeExactGrant(
	ctx context.Context, hostID, deviceID, grantID string, generation uint64, at time.Time, beforeWrite func(),
) (bool, error) {
	revoked, err := s.fakeStore.RevokeExactGrant(ctx, hostID, deviceID, grantID, generation, at, beforeWrite)
	if revoked && err == nil && s.afterRevoke != nil {
		s.afterRevoke()
	}
	return revoked, err
}

type revocationRegistryRecorder struct {
	dropped []string
}

func (r *revocationRegistryRecorder) LiveRefs(func(ws.Principal) bool) []ws.Ref { return nil }
func (r *revocationRegistryRecorder) KickRefs(func(ws.Principal) bool, int, string) []ws.Ref {
	return nil
}
func (r *revocationRegistryRecorder) KickRef(ws.Ref) bool { return false }
func (r *revocationRegistryRecorder) DropHostScope(_ func(ws.Principal) bool, hostID string) int {
	r.dropped = append(r.dropped, hostID)
	return 0
}
func (r *revocationRegistryRecorder) DropDeviceScope(func(ws.Principal) bool, string) int {
	return 0
}

// The exact-proof revocation path durably revokes generation G and then fences
// the frozen scope without calling RevokeGrantGeneration again. A fresh pairing
// that commits generation G+1 in between must keep its local admission and
// Host scope: the stale exact proof may fence only generation G.
func TestExactProofRevocationSkipsReplacedGrantGeneration(t *testing.T) {
	service, fs, admission, _, _, _ := newServiceWithFakes(t)
	ctx := context.Background()
	registry := &revocationRegistryRecorder{}
	enforcer := enforce.New(admission)
	enforcer.SetRegistry(registry)
	service.enforcer = enforcer
	fs.grants[grantKey("h1", "d1")] = true

	wrapped := &supersedingExactGrantStore{fakeStore: fs}
	wrapped.afterRevoke = func() {
		// A new pairing commits generation 2 and completes local admission
		// before this goroutine reaches enforcement of frozen generation 1.
		fs.grantGens[grantKey("h1", "d1")] = store.AdmissionGrant{
			HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 2,
		}
		fs.grants[grantKey("h1", "d1")] = true
		if err := admission.Allow(ctx, "h1", "d1"); err != nil {
			t.Fatalf("simulated pairing admission: %v", err)
		}
	}
	service.store = wrapped

	if err := service.RevokeHostGrantProof(ctx, testGrantProof("h1", "d1")); err != nil {
		t.Fatal(err)
	}
	if admission.denied[grantKey("h1", "d1")] {
		t.Fatal("stale exact-proof revocation fenced the newer grant generation in admission")
	}
	if len(registry.dropped) != 0 {
		t.Fatalf("stale exact-proof revocation dropped the newer grant's Host scope: %v", registry.dropped)
	}
	allowed, err := admission.Authorize(ctx, "h1", "d1")
	if err != nil || !allowed {
		t.Fatalf("newer grant generation is not admissible: allowed=%v err=%v", allowed, err)
	}
}
