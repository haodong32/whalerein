package main

import (
	"context"
	"fmt"

	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// hostEvictionStore is the durable side of a Cloud-confirmed Host eviction.
type hostEvictionStore interface {
	EvictEnrollments(ctx context.Context, hostIDs []string) (int64, error)
}

// hostEvictionTransport is the live transport side of a Host eviction.
type hostEvictionTransport interface {
	KickHost(hostID string) int
	DropHostScope(match func(ws.Principal) bool, hostID string) int
}

// hostAdmissionFencer is the local admission state fenced after a durable
// Host eviction.
type hostAdmissionFencer interface {
	Reconcile(ctx context.Context) error
}

// hostEvictor applies Central's confirmed Host evictions: durable enrollment
// eviction, local admission fence, and live transport cleanup.
type hostEvictor struct {
	store     hostEvictionStore
	admission hostAdmissionFencer
	transport hostEvictionTransport
}

// EvictHosts deletes the evicted Hosts' enrollments, fences their cached
// admission, and closes their live Host connections and Device Host scopes.
//
// EvictEnrollments makes the Hosts' grants inactive in grant_authority; the
// admission reconcile replaces warm active entries with scoped denials so an
// evicted Host is not admitted for the admission TTL or across a later
// higher-generation re-enrollment. A same-generation return is reactivated by
// the readiness admission refresh. Transport cleanup still runs if the
// reconcile fails.
func (e hostEvictor) EvictHosts(ctx context.Context, hostIDs []string) error {
	if _, err := e.store.EvictEnrollments(ctx, hostIDs); err != nil {
		return err
	}
	reconcileErr := e.admission.Reconcile(ctx)
	for _, hostID := range hostIDs {
		e.transport.KickHost(hostID)
		e.transport.DropHostScope(func(p ws.Principal) bool { return p.Kind == ws.KindDevice }, hostID)
	}
	if reconcileErr != nil {
		return fmt.Errorf("evict hosts: reconcile admission: %w", reconcileErr)
	}
	return nil
}
