// Package route forwards a Host's signed route attachment to Central.
//
// Access is the node that observed the authenticated Host transport. It fills
// its own node identity, verifies that the Host signed the exact tuple with its
// enrolled keys, and forwards the proof. Central remains the route authority.
package route

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
	"google.golang.org/protobuf/encoding/protojson"
)

// ErrRouteAttachRefused means Central definitively refused the proved route.
var ErrRouteAttachRefused = errors.New("route: attach refused")

// ErrRouteAttachPending means a repeated readiness observation was already
// recorded in the Host directory but its exact route is not open. The queued
// attach retry or a fresh HostReady owns establishing the route, so the caller
// must not advance enrollment readiness for this duplicate push.
var ErrRouteAttachPending = errors.New("route: readiness recorded but the route is not open")

// ControlClient is the route authority seam. Register is a no-op on the sync
// channel because the hello registers the incarnation; it remains so the
// early-attach bootstrap retry keeps its existing shape.
type ControlClient interface {
	Attach(context.Context, *whalereinv1.HostRouteAttach) error
	Close(context.Context, *whalereinv1.HostRouteClose) error
	Inventory(context.Context, string, string, []*whalereinv1.HostRoute) (*whalereinv1.NodeInventoryAck, error)
	Register(context.Context) error
}

// EnrollmentReader resolves the enrolled Host keys for a ready Host.
type EnrollmentReader interface {
	Enrollment(context.Context, string) (store.ExternalEnrollment, error)
}

// PendingStore is the durable retry seam.
type PendingStore interface {
	SavePendingRoute(context.Context, store.PendingRoute) error
	DeletePendingRoute(context.Context, string, uint64) error
	ListPendingRoutes(context.Context) ([]store.PendingRoute, error)
}

// Service verifies and forwards route attachments.
type Service struct {
	Enrollments EnrollmentReader
	Control     ControlClient
	NodeID      string
	Incarnation string
	Now         func() time.Time
	// Observe records one route control attempt. It must not block.
	Observe func(operation string, ok bool)
	// Pending persists retries across a process restart. It is optional.
	Pending PendingStore
	// Summary persists verified observations and rejects duplicate or older updates.
	Summary       func(context.Context, string, uint64, routeproof.Summary, time.Time) (bool, error)
	StandaloneKey func(context.Context, string) ([]byte, error)
	// OnAttached runs after a queued attach succeeds during Reconcile. Access
	// uses it to advance a deferred enrollment to ready and trigger the
	// heartbeat; an error keeps the queued attach pending so readiness retries.
	OnAttached func(context.Context, string) error

	mu              sync.Mutex
	pending         map[string]*whalereinv1.HostRoute
	pendingAttaches map[string]*whalereinv1.HostRouteAttach
	routes          map[string]*whalereinv1.HostRoute
	// attachedAt records the Access clock when each open route last became open
	// locally. It fences stale Host eviction lists computed from an earlier
	// heartbeat snapshot: only a route attach observed after that snapshot is a
	// fresh return.
	attachedAt map[string]time.Time
	// attaching counts in-flight attach attempts per Host. A Host with an
	// attach in flight or queued is returning to this node; an eviction computed
	// from an older snapshot must not delete its enrollment while it does.
	attaching map[string]int
}

func readySummary(ready *whalereinv1.HostReady) routeproof.Summary {
	return routeproof.Summary{
		AuthorityID: ready.GetAuthorityId(), DisplayName: ready.GetDisplayName(),
		AgentCount: ready.GetAgentCount(), ConnectedClients: ready.GetConnectedClients(),
		AtUnixMs: ready.GetSummaryAtUnixMs(),
	}
}

func readySignature(ready *whalereinv1.HostReady) []byte {
	return identity.Signature(ready.GetRouteSignature(), ready.GetRoutePqSignature())
}

// VerifyReady verifies the readiness proof before Access changes presence
// or records the identity. Managed hosts must use the enrolled identity pair.
func (s *Service) VerifyReady(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
	if ready.GetHostId() != hostID {
		return errors.New("route: HostReady host identity changed")
	}
	if ready.GetConnectedAtUnixMs() != ready.GetRouteSignedAtUnixMs() {
		return errors.New("route: readiness publication time differs from signed time")
	}
	signedAt := time.UnixMilli(ready.GetRouteSignedAtUnixMs()).UTC()
	now := s.clock()
	if signedAt.Before(now.Add(-2*time.Minute)) || signedAt.After(now.Add(time.Minute)) {
		return errors.New("route: readiness proof outside the accepted clock window")
	}
	ed, pq := ready.GetIdentityEd25519PublicKey(), ready.GetIdentityPqPublicKey()
	service, environment := ready.GetRouteService(), ready.GetRouteEnvironment()
	nodeID, incarnation := s.NodeID, s.Incarnation
	if s.Control == nil {
		if ready.GetRouteGeneration() != 0 || ready.GetRouteChallenge() != "" || service != "" || environment != "" {
			return errors.New("route: invalid standalone readiness scope")
		}
		nodeID, incarnation = "", ""
	} else {
		if s.Enrollments == nil || ready.GetRouteGeneration() == 0 || service == "" || environment == "" {
			return errors.New("route: incomplete managed readiness")
		}
		enrollment, err := s.Enrollments.Enrollment(ctx, hostID)
		if err != nil {
			return fmt.Errorf("route: enrollment: %w", err)
		}
		if enrollment.DisabledAt != nil ||
			!bytes.Equal(enrollment.HostSigningPublicKey, ed) ||
			!bytes.Equal(enrollment.HostPqPublicKey, pq) {
			return errors.New("route: announced keys do not match an active enrollment")
		}
	}
	verify := routeproof.Verify
	if ready.GetRouteClosing() {
		verify = routeproof.VerifyClosing
	}
	if !verify(ed, service, environment, hostID, nodeID, incarnation, ready.GetRouteChallenge(),
		ready.GetRouteGeneration(), pq, signedAt, readySummary(ready), readySignature(ready)) {
		return errors.New("route: readiness proof is invalid")
	}
	return nil
}

func (s *Service) clock() time.Time {
	if s.Now != nil {
		return s.Now().UTC()
	}
	return time.Now().UTC()
}

// Attach validates a Host's signed readiness and forwards managed observations.
// A nil return means the exact route generation is open (or standalone
// readiness was recorded). A repeated or superseded observation whose directory
// summary is already recorded returns ErrRouteAttachPending unless that exact
// route is open, so callers never advance enrollment readiness ahead of the
// attach a queued or refused retry still owns.
func (s *Service) Attach(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
	if s.Control == nil {
		if s.StandaloneKey == nil {
			return nil
		}
		return s.observeStandalone(ctx, hostID, ready)
	}
	if ready.GetRouteGeneration() == 0 {
		return nil
	}
	if ready.GetHostId() != hostID {
		return errors.New("route: HostReady host identity changed")
	}
	// Mark this attach as in progress before reading enrollment or contacting
	// Central. An eviction list computed by a heartbeat from an older snapshot
	// revalidates against FreshSince and skips a Host that is actively
	// returning to this node.
	s.beginAttach(hostID)
	defer s.endAttach(hostID)
	if s.Enrollments == nil {
		return errors.New("route: enrollment store is unavailable")
	}
	enrollment, err := s.Enrollments.Enrollment(ctx, hostID)
	if err != nil {
		return fmt.Errorf("route: enrollment: %w", err)
	}
	if enrollment.DisabledAt != nil {
		return errors.New("route: enrollment is disabled")
	}
	if !bytes.Equal(enrollment.HostSigningPublicKey, ready.GetIdentityEd25519PublicKey()) ||
		!bytes.Equal(enrollment.HostPqPublicKey, ready.GetIdentityPqPublicKey()) {
		return errors.New("route: announced keys do not match the enrollment")
	}
	service, environment := ready.GetRouteService(), ready.GetRouteEnvironment()
	if service == "" || environment == "" {
		return errors.New("route: service and environment are required")
	}
	signedAt := time.UnixMilli(ready.GetRouteSignedAtUnixMs()).UTC()
	now := s.clock()
	summary := readySummary(ready)
	// Bound clock error without extending the signature indefinitely.
	if signedAt.After(now.Add(2*time.Minute)) || signedAt.Before(now.Add(-10*time.Minute)) {
		return errors.New("route: attach signature is outside the accepted clock window")
	}
	if !routeproof.Verify(enrollment.HostSigningPublicKey, service, environment, hostID,
		s.NodeID, s.Incarnation, ready.GetRouteChallenge(), ready.GetRouteGeneration(),
		enrollment.HostPqPublicKey, signedAt, summary, readySignature(ready)) {
		return errors.New("route: attach signature is invalid")
	}
	if s.Summary != nil {
		newObservation, err := s.Summary(ctx, hostID, ready.GetRouteGeneration(), summary, now)
		if err != nil {
			return err
		}
		if !newObservation {
			// The directory already holds this signed summary: a retried push,
			// a duplicate delivery, or an older observation racing a newer one.
			// That only says the directory needs no update. It does not prove a
			// route: report success solely when the exact generation is already
			// open locally. A queued or refused attach must keep its original
			// outcome so HostReady cannot advance enrollment readiness early.
			if current, open := s.Route(hostID); open && current.GetGeneration() == ready.GetRouteGeneration() {
				return nil
			}
			return fmt.Errorf("%w: readiness summary is already recorded", ErrRouteAttachPending)
		}
	}
	attach := &whalereinv1.HostRouteAttach{
		HostId: hostID, WorkspaceId: enrollment.WorkspaceID,
		Service: service, Environment: environment,
		NodeId: s.NodeID, Incarnation: s.Incarnation,
		Generation: ready.GetRouteGeneration(), Challenge: ready.GetRouteChallenge(),
		SignedAtUnixMs: signedAt.UnixMilli(), HostSignature: ready.GetRouteSignature(),
		HostSigningPublicKey: enrollment.HostSigningPublicKey,
		HostPqPublicKey:      enrollment.HostPqPublicKey,
		HostPqSignature:      ready.GetRoutePqSignature(),
		NodeObserved:         true, NodeIncarnation: s.Incarnation,
		AuthorityId: summary.AuthorityID, DisplayName: summary.DisplayName,
		AgentCount: summary.AgentCount, ConnectedClients: summary.ConnectedClients,
		SummaryAtUnixMs: summary.AtUnixMs, SummaryReceivedAtUnixMs: now.UnixMilli(),
	}
	if err := s.Control.Attach(ctx, attach); err != nil {
		if errors.Is(err, ErrRouteAttachRefused) {
			// A refusal can be a first-attach bootstrap race rather than a real
			// route conflict: Central answers 409 route_refused when this node
			// incarnation is not registered yet (or still holds a retired one),
			// because the HostReady arrived before this process's first
			// heartbeat. Register sends that immediate heartbeat and the exact
			// attach is retried once. A genuine conflict/refusal is refused
			// again on the retry and stays terminal: never queued and never
			// allowed to replace a newer local route.
			if current, open := s.Route(hostID); open && current.GetGeneration() > ready.GetRouteGeneration() {
				// Already superseded by a newer open local route; no probe.
				s.observe("attach", false)
				return err
			}
			if registerErr := s.Control.Register(ctx); registerErr == nil {
				retryErr := s.Control.Attach(ctx, attach)
				if retryErr == nil {
					s.clearAttached(attach)
					s.rememberRoute(attach)
					s.observe("attach", true)
					return nil
				}
				if !errors.Is(retryErr, ErrRouteAttachRefused) {
					// The node registered but the retry hit a transient
					// failure: keep the attach on the durable pending queue so
					// Reconcile retries it instead of dropping the signed
					// observation.
					s.queueAttach(attach)
				}
				s.observe("attach", false)
				return retryErr
			}
			s.observe("attach", false)
			return err
		}
		// The sync hello registers the incarnation implicitly, but a push can
		// still race connection setup. Register is a no-op, so retry the exact
		// attach once before falling back to the durable pending queue.
		if registerErr := s.Control.Register(ctx); registerErr == nil {
			if retryErr := s.Control.Attach(ctx, attach); retryErr != nil {
				if !errors.Is(retryErr, ErrRouteAttachRefused) {
					s.queueAttach(attach)
				}
				s.observe("attach", false)
				return retryErr
			}
			s.clearAttached(attach)
			s.rememberRoute(attach)
			s.observe("attach", true)
			return nil
		}
		s.queueAttach(attach)
		s.observe("attach", false)
		return err
	}
	s.clearAttached(attach)
	s.rememberRoute(attach)
	s.observe("attach", true)
	return nil
}

func (s *Service) observeStandalone(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
	if ready.GetHostId() != hostID || ready.GetRouteGeneration() != 0 || ready.GetRouteChallenge() != "" ||
		ready.GetRouteService() != "" || ready.GetRouteEnvironment() != "" {
		return errors.New("route: invalid standalone readiness scope")
	}
	key, err := s.StandaloneKey(ctx, hostID)
	if err != nil {
		return err
	}
	signedAt := time.UnixMilli(ready.GetRouteSignedAtUnixMs())
	now := s.clock()
	summary := readySummary(ready)
	if signedAt.After(now.Add(2*time.Minute)) || signedAt.Before(now.Add(-10*time.Minute)) ||
		!bytes.Equal(key, identity.PublicKey(ready.GetIdentityEd25519PublicKey(), ready.GetIdentityPqPublicKey())) ||
		!routeproof.Verify(ready.GetIdentityEd25519PublicKey(), "", "", hostID, "", "", "", 0, ready.GetIdentityPqPublicKey(), signedAt, summary, readySignature(ready)) {
		return errors.New("route: invalid standalone readiness proof")
	}
	_, err = s.Summary(ctx, hostID, 0, summary, now)
	return err
}

func (s *Service) rememberRoute(attach *whalereinv1.HostRouteAttach) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.routes == nil {
		s.routes = map[string]*whalereinv1.HostRoute{}
	}
	hostID := attach.GetHostId()
	if previous := s.routes[hostID]; previous != nil {
		if previous.GetGeneration() > attach.GetGeneration() ||
			(previous.GetGeneration() == attach.GetGeneration() && previous.GetState() == whalereinv1.RouteState_ROUTE_CLOSED) {
			return
		}
	}
	if closing := s.pending[hostID]; closing != nil && closing.GetGeneration() >= attach.GetGeneration() {
		return
	}
	if s.attachedAt == nil {
		s.attachedAt = map[string]time.Time{}
	}
	s.attachedAt[hostID] = s.clock()
	s.routes[hostID] = &whalereinv1.HostRoute{
		HostId: attach.GetHostId(), WorkspaceId: attach.GetWorkspaceId(),
		NodeId: s.NodeID, Incarnation: s.Incarnation, Generation: attach.GetGeneration(),
		State: whalereinv1.RouteState_ROUTE_OPEN, Challenge: attach.GetChallenge(),
	}
}

// beginAttach records one in-flight attach attempt for a Host.
func (s *Service) beginAttach(hostID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.attaching == nil {
		s.attaching = map[string]int{}
	}
	s.attaching[hostID]++
}

// endAttach clears one in-flight attach attempt for a Host.
func (s *Service) endAttach(hostID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.attaching[hostID] <= 1 {
		delete(s.attaching, hostID)
		return
	}
	s.attaching[hostID]--
}

// FreshSince reports whether a Host has local route evidence newer than an
// eviction snapshot taken at since: either an attach is currently in flight or
// queued for the Host (a return to this node is in progress), or the Host's
// current open route became open after since. It is used by Host eviction
// revalidation so a fresh attach survives a stale Central eviction list while a
// genuinely stale Host (including one whose old local route opened before the
// snapshot) is still evicted.
func (s *Service) FreshSince(hostID string, since time.Time) bool {
	if s == nil || hostID == "" {
		return false
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.attaching[hostID] > 0 || s.pendingAttaches[hostID] != nil {
		return true
	}
	current := s.routes[hostID]
	if current.GetState() != whalereinv1.RouteState_ROUTE_OPEN {
		return false
	}
	openedAt := s.attachedAt[hostID]
	return !openedAt.IsZero() && openedAt.After(since)
}

// Route returns the current open route observed for one Host.
func (s *Service) Route(hostID string) (*whalereinv1.HostRoute, bool) {
	if s == nil {
		return nil, false
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	route := s.routes[hostID]
	if route.GetState() != whalereinv1.RouteState_ROUTE_OPEN {
		return nil, false
	}
	return route, true
}

func (s *Service) clearAttached(attach *whalereinv1.HostRouteAttach) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if current := s.pendingAttaches[attach.GetHostId()]; current != nil {
		if attachIsNewer(current, attach) {
			return
		}
		delete(s.pendingAttaches, attach.GetHostId())
	}
	if close := s.pending[attach.GetHostId()]; close != nil && close.GetGeneration() <= attach.GetGeneration() {
		delete(s.pending, attach.GetHostId())
	}
	if s.Pending != nil {
		_ = s.Pending.DeletePendingRoute(context.Background(), attach.GetHostId(), attach.GetGeneration())
	}
}

func (s *Service) observe(operation string, ok bool) {
	if s.Observe != nil {
		s.Observe(operation, ok)
	}
}

// Close forwards the exact open tuple when a Host shuts down gracefully. The
// same attach proof is still verified so an arbitrary HostReady cannot close
// another Host's route; Central accepts a same-tuple close from the serving
// node without a second signature.
func (s *Service) Close(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
	if s.Control == nil || ready.GetRouteGeneration() == 0 {
		return nil
	}
	if ready.GetHostId() != hostID {
		return errors.New("route: HostReady host identity changed")
	}
	if s.Enrollments == nil {
		return errors.New("route: enrollment store is unavailable")
	}
	enrollment, err := s.Enrollments.Enrollment(ctx, hostID)
	if err != nil {
		return fmt.Errorf("route: enrollment: %w", err)
	}
	if !bytes.Equal(enrollment.HostSigningPublicKey, ready.GetIdentityEd25519PublicKey()) ||
		!bytes.Equal(enrollment.HostPqPublicKey, ready.GetIdentityPqPublicKey()) {
		return errors.New("route: announced keys do not match the enrollment")
	}
	signedAt := time.UnixMilli(ready.GetRouteSignedAtUnixMs()).UTC()
	if !routeproof.VerifyClosing(enrollment.HostSigningPublicKey, ready.GetRouteService(), ready.GetRouteEnvironment(),
		hostID, s.NodeID, s.Incarnation, ready.GetRouteChallenge(), ready.GetRouteGeneration(),
		enrollment.HostPqPublicKey, signedAt, readySummary(ready), readySignature(ready)) {
		return errors.New("route: attach signature is invalid")
	}
	close := &whalereinv1.HostRouteClose{
		HostId: hostID, NodeId: s.NodeID, Incarnation: s.Incarnation,
		Generation: ready.GetRouteGeneration(), Challenge: ready.GetRouteChallenge(),
		Service: ready.GetRouteService(), Environment: ready.GetRouteEnvironment(),
	}
	s.mu.Lock()
	s.rememberClosedLocked(hostID, ready.GetRouteGeneration())
	s.mu.Unlock()
	if err := s.Control.Close(ctx, close); err != nil {
		// Central may be restarting. Keep the exact terminal tuple so the next
		// inventory can close it without reopening or minting a new route.
		s.queueClose(ready, hostID)
		s.observe("close", false)
		return err
	}
	s.clearClosed(hostID, ready.GetRouteGeneration())
	s.observe("close", true)
	return nil
}

// Keep the local generation fence even after Central acknowledges a close.
// An older request may still be returning a successful attach response.
func (s *Service) rememberClosedLocked(hostID string, generation uint64) {
	if s.routes == nil {
		s.routes = map[string]*whalereinv1.HostRoute{}
	}
	if s.routes[hostID].GetGeneration() <= generation {
		s.routes[hostID] = &whalereinv1.HostRoute{
			HostId: hostID, Generation: generation, State: whalereinv1.RouteState_ROUTE_CLOSED,
		}
	}
}

func (s *Service) clearClosed(hostID string, generation uint64) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if current := s.pending[hostID]; current != nil && current.GetGeneration() <= generation {
		delete(s.pending, hostID)
	}
	if attach := s.pendingAttaches[hostID]; attach != nil && attach.GetGeneration() <= generation {
		delete(s.pendingAttaches, hostID)
	}
	if s.Pending != nil {
		_ = s.Pending.DeletePendingRoute(context.Background(), hostID, generation)
	}
}

func attachIsNewer(left, right *whalereinv1.HostRouteAttach) bool {
	return left.GetGeneration() > right.GetGeneration() ||
		(left.GetGeneration() == right.GetGeneration() && left.GetSummaryAtUnixMs() > right.GetSummaryAtUnixMs())
}

func (s *Service) queueAttach(attach *whalereinv1.HostRouteAttach) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.pendingAttaches == nil {
		s.pendingAttaches = map[string]*whalereinv1.HostRouteAttach{}
	}
	if closing := s.pending[attach.GetHostId()]; closing != nil && closing.GetGeneration() >= attach.GetGeneration() {
		return
	}
	if current := s.pendingAttaches[attach.GetHostId()]; current != nil && attachIsNewer(current, attach) {
		return
	}
	// A strictly newer attach supersedes an older queued close; leaving the
	// close in the in-memory queue would replay a stale terminal route.
	if closing := s.pending[attach.GetHostId()]; closing != nil && closing.GetGeneration() <= attach.GetGeneration() {
		delete(s.pending, attach.GetHostId())
	}
	s.pendingAttaches[attach.GetHostId()] = attach
	if s.Pending != nil {
		if raw, err := protojson.Marshal(attach); err == nil {
			_ = s.Pending.SavePendingRoute(context.Background(), store.PendingRoute{
				HostID: attach.GetHostId(), Kind: store.PendingAttach,
				Generation: attach.GetGeneration(), Payload: raw,
			})
		}
	}
}

func (s *Service) queueClose(ready *whalereinv1.HostReady, hostID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.pendingAttaches[hostID].GetGeneration() > ready.GetRouteGeneration() ||
		s.pending[hostID].GetGeneration() > ready.GetRouteGeneration() {
		return
	}
	// The close supersedes any queued attach for this generation or older.
	// Keeping both would let Reconcile re-open the route for a Host that has
	// already shut down before inventorying the close.
	if attach := s.pendingAttaches[hostID]; attach != nil && attach.GetGeneration() <= ready.GetRouteGeneration() {
		delete(s.pendingAttaches, hostID)
	}
	if s.pending == nil {
		s.pending = map[string]*whalereinv1.HostRoute{}
	}
	route := &whalereinv1.HostRoute{
		HostId: hostID, NodeId: s.NodeID, Incarnation: s.Incarnation,
		Generation: ready.GetRouteGeneration(), State: whalereinv1.RouteState_ROUTE_CLOSED,
		Challenge: ready.GetRouteChallenge(), UpdatedAtUnixMs: time.Now().UTC().UnixMilli(),
	}
	s.pending[hostID] = route
	if s.Pending != nil {
		if raw, err := protojson.Marshal(route); err == nil {
			_ = s.Pending.SavePendingRoute(context.Background(), store.PendingRoute{
				HostID: hostID, Kind: store.PendingClose,
				Generation: route.GetGeneration(), Payload: raw,
			})
		}
	}
}

// PendingCount reports queued retries for bounded operator metrics.
func (s *Service) PendingCount() int {
	if s == nil {
		return 0
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.pending) + len(s.pendingAttaches)
}

// Restore loads the durable retry queue after a process restart.
func (s *Service) Restore(ctx context.Context) error {
	if s.Pending == nil {
		return nil
	}
	routes, err := s.Pending.ListPendingRoutes(ctx)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, route := range routes {
		switch route.Kind {
		case store.PendingAttach:
			value := &whalereinv1.HostRouteAttach{}
			if err := protojson.Unmarshal(route.Payload, value); err == nil {
				if s.pendingAttaches == nil {
					s.pendingAttaches = map[string]*whalereinv1.HostRouteAttach{}
				}
				s.pendingAttaches[route.HostID] = value
			}
		case store.PendingClose:
			value := &whalereinv1.HostRoute{}
			if err := protojson.Unmarshal(route.Payload, value); err == nil {
				if s.pending == nil {
					s.pending = map[string]*whalereinv1.HostRoute{}
				}
				s.pending[route.HostID] = value
				s.rememberClosedLocked(route.HostID, value.GetGeneration())
			}
		}
	}
	return nil
}

// Reconcile retries queued attaches and terminal routes. It is safe to call
// periodically; successful entries are removed by host/generation.
func (s *Service) Reconcile(ctx context.Context) error {
	if s.Control == nil {
		return nil
	}
	s.mu.Lock()
	attaches := make([]*whalereinv1.HostRouteAttach, 0, len(s.pendingAttaches))
	for _, attach := range s.pendingAttaches {
		attaches = append(attaches, attach)
	}
	s.mu.Unlock()
	var errs []error
	for _, attach := range attaches {
		receivedAt := time.UnixMilli(attach.GetSummaryReceivedAtUnixMs())
		attached := false
		if !routeproof.Stale(receivedAt, s.clock(), routeproof.DefaultHeartbeat) {
			err := s.Control.Attach(ctx, attach)
			switch {
			case err == nil:
				s.rememberRoute(attach)
				attached = true
			case !errors.Is(err, ErrRouteAttachRefused):
				errs = append(errs, err)
				continue
			}
		}
		if attached && s.OnAttached != nil {
			if callbackErr := s.OnAttached(ctx, attach.GetHostId()); callbackErr != nil {
				errs = append(errs, callbackErr)
				// The route is attached, but readiness was not recorded. Keep
				// the queued entry so the next Reconcile retries the idempotent
				// attach and advances enrollment.
				continue
			}
		}
		s.mu.Lock()
		if current := s.pendingAttaches[attach.GetHostId()]; current == attach {
			delete(s.pendingAttaches, attach.GetHostId())
			if s.Pending != nil {
				_ = s.Pending.DeletePendingRoute(context.Background(), attach.GetHostId(), attach.GetGeneration())
			}
		}
		// A newer attach supersedes an older queued close.
		if close := s.pending[attach.GetHostId()]; close != nil && close.GetGeneration() <= attach.GetGeneration() {
			delete(s.pending, attach.GetHostId())
		}
		s.mu.Unlock()
	}
	s.mu.Lock()
	routes := make([]*whalereinv1.HostRoute, 0, len(s.pending))
	for _, route := range s.pending {
		routes = append(routes, route)
	}
	s.mu.Unlock()
	if len(routes) > 0 {
		if _, err := s.Control.Inventory(ctx, s.NodeID, s.Incarnation, routes); err != nil {
			errs = append(errs, err)
		} else {
			s.mu.Lock()
			for _, route := range routes {
				if current := s.pending[route.GetHostId()]; current != nil && current.GetGeneration() == route.GetGeneration() {
					delete(s.pending, route.GetHostId())
				}
				if s.Pending != nil {
					_ = s.Pending.DeletePendingRoute(context.Background(), route.GetHostId(), route.GetGeneration())
				}
			}
			s.mu.Unlock()
		}
	}
	return errors.Join(errs...)
}

// ReconcileLoop retries terminal route reconciliation until the context ends.
func (s *Service) ReconcileLoop(ctx context.Context, interval time.Duration) {
	if interval <= 0 {
		interval = 10 * time.Second
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		_ = s.Reconcile(ctx)
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}
