package authority

import (
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// PublicationState is the observable state of one Host authority delivery.
// A managed Device session may only be projected as usable after the matching
// grant reaches PublicationDelivered.
type PublicationState string

// Authority publication states. They are explicit so a caller never infers
// success from a missing record or an empty permit.
const (
	PublicationPending   PublicationState = "pending"
	PublicationDelivered PublicationState = "delivered"
	PublicationFailed    PublicationState = "failed"
)

// Publication is the last observed delivery attempt for one scoped authority.
// GrantGeneration binds the record to the exact grant that was published, so a
// stale delivery can never authorize a replacement grant.
type Publication struct {
	HostID          string
	DeviceID        string
	SessionID       string
	GrantGeneration uint64
	AuthorityID     string
	State           PublicationState
	Reason          string
	UpdatedAt       time.Time
}

type publicationKey struct {
	hostID    string
	deviceID  string
	sessionID string
}

func publicationKeyFor(scope store.AuthorityScope) publicationKey {
	return publicationKey{hostID: scope.HostID, deviceID: scope.DeviceID, sessionID: scope.SessionID}
}

// Tracker is the observable authority publication pipeline. It is safe for
// concurrent use: renewal writes state while request admission reads it.
type Tracker struct {
	mu      sync.Mutex
	records map[publicationKey]Publication
	renewal chan struct{}
}

// NewTracker returns an empty publication tracker.
func NewTracker() *Tracker {
	return &Tracker{records: map[publicationKey]Publication{}, renewal: make(chan struct{}, 1)}
}

// RequestRenewal wakes the publisher when an admitted session needs its
// first Host delivery. A single pending wake coalesces concurrent retries.
func (t *Tracker) RequestRenewal() {
	if t == nil {
		return
	}
	select {
	case t.renewal <- struct{}{}:
	default:
	}
}

// Publication returns the last recorded state for one scope. A missing record
// reports false and must be treated as not delivered.
func (t *Tracker) Publication(hostID, deviceID, sessionID string) (Publication, bool) {
	if t == nil {
		return Publication{}, false
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	publication, ok := t.records[publicationKey{hostID: hostID, deviceID: deviceID, sessionID: sessionID}]
	return publication, ok
}

// Begin marks a scope pending unless the same grant already has a delivered
// authority. A renewal that is still serving a valid delivery therefore stays
// usable until the new attempt resolves.
func (t *Tracker) Begin(scope store.AuthorityScope, at time.Time) {
	if t == nil {
		return
	}
	key := publicationKeyFor(scope)
	t.mu.Lock()
	defer t.mu.Unlock()
	if current, ok := t.records[key]; ok &&
		current.State == PublicationDelivered && current.GrantGeneration == scope.GrantGeneration {
		return
	}
	t.records[key] = Publication{
		HostID: scope.HostID, DeviceID: scope.DeviceID, SessionID: scope.SessionID,
		GrantGeneration: scope.GrantGeneration, State: PublicationPending, UpdatedAt: at,
	}
}

// Delivered records a Host-accepted authority for the exact grant.
func (t *Tracker) Delivered(scope store.AuthorityScope, authorityID string, at time.Time) {
	if t == nil {
		return
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	t.records[publicationKeyFor(scope)] = Publication{
		HostID: scope.HostID, DeviceID: scope.DeviceID, SessionID: scope.SessionID,
		GrantGeneration: scope.GrantGeneration, AuthorityID: authorityID,
		State: PublicationDelivered, UpdatedAt: at,
	}
}

// Failed records a visible publication failure with its stable reason. A
// failed scope is never advertised as usable until a later attempt succeeds.
func (t *Tracker) Failed(scope store.AuthorityScope, reason string, at time.Time) {
	if t == nil {
		return
	}
	if strings.TrimSpace(reason) == "" {
		reason = "authority publication failed"
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	t.records[publicationKeyFor(scope)] = Publication{
		HostID: scope.HostID, DeviceID: scope.DeviceID, SessionID: scope.SessionID,
		GrantGeneration: scope.GrantGeneration, State: PublicationFailed,
		Reason: reason, UpdatedAt: at,
	}
}

// Retain drops records for scopes that are no longer eligible. It runs at the
// start of every renewal so an expired session or revoked grant cannot leave a
// stale delivered record behind.
func (t *Tracker) Retain(scopes []store.AuthorityScope) {
	if t == nil {
		return
	}
	keep := make(map[publicationKey]struct{}, len(scopes))
	for _, scope := range scopes {
		keep[publicationKeyFor(scope)] = struct{}{}
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	for key := range t.records {
		if _, ok := keep[key]; !ok {
			delete(t.records, key)
		}
	}
}

// Snapshot returns a deterministic copy of every tracked publication.
func (t *Tracker) Snapshot() []Publication {
	if t == nil {
		return nil
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	records := make([]Publication, 0, len(t.records))
	for _, publication := range t.records {
		records = append(records, publication)
	}
	sort.Slice(records, func(i, j int) bool {
		if records[i].HostID != records[j].HostID {
			return records[i].HostID < records[j].HostID
		}
		if records[i].DeviceID != records[j].DeviceID {
			return records[i].DeviceID < records[j].DeviceID
		}
		return records[i].SessionID < records[j].SessionID
	})
	return records
}
