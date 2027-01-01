package main

import (
	"context"
	"fmt"
	"time"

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
	// fresh reports whether a Host has local route evidence newer than the
	// heartbeat snapshot that produced an eviction list (an attach in flight or
	// queued, or an open route attached after the snapshot). A fresh returning
	// Host is skipped; a genuinely stale Host is still evicted. Optional so
	// direct unit tests can omit route state.
	fresh func(hostID string, since time.Time) bool
}

// EvictHosts deletes the evicted Hosts' enrollments, fences their cached
// admission, and closes their live Host connections and Device Host scopes.
//
// snapshotAt is the local clock when the heartbeat state snapshot was taken.
// Central computed hostIDs from that snapshot; a Host that attached to this
// node after it (or is attaching now) is a fresh return and is skipped, so a
// stale eviction list cannot delete a newly re-established enrollment while
// Central already holds this node's open route. Hosts without newer local route
// evidence, including one whose old route opened before the snapshot, are
// evicted as before.
//
// EvictEnrollments makes the Hosts' grants inactive in grant_authority; the
// admission reconcile replaces warm active entries with scoped denials so an
// evicted Host is not admitted for the admission TTL or across a later
// higher-generation re-enrollment. A same-generation return is reactivated by
// the readiness admission refresh. Transport cleanup still runs if the
// reconcile fails.
func (e hostEvictor) EvictHosts(ctx context.Context, hostIDs []string, snapshotAt time.Time) error {
	evict := make([]string, 0, len(hostIDs))
	for _, hostID := range hostIDs {
		if hostID == "" {
			continue
		}
		if e.fresh != nil && e.fresh(hostID, snapshotAt) {
			continue
		}
		evict = append(evict, hostID)
	}
	if len(evict) == 0 {
		return nil
	}
	if _, err := e.store.EvictEnrollments(ctx, evict); err != nil {
		return err
	}
	reconcileErr := e.admission.Reconcile(ctx)
	for _, hostID := range evict {
		e.transport.KickHost(hostID)
		e.transport.DropHostScope(func(p ws.Principal) bool { return p.Kind == ws.KindDevice }, hostID)
	}
	if reconcileErr != nil {
		return fmt.Errorf("evict hosts: reconcile admission: %w", reconcileErr)
	}
	return nil
}
