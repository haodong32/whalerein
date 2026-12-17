package store

import (
	"strconv"
	"strings"
)

// ConnectionRef is the Access-issued identity of one accepted connection: a
// Access-process epoch plus the connection instance within that process.
//
// The ws package aliases this type so the transport registry, Access
// presence and the durable revocation scope share one representation.
type ConnectionRef struct {
	Epoch string
	ID    uint64
}

// String renders the wire form <access-epoch>:<connection-instance>.
func (r ConnectionRef) String() string {
	if r.Epoch == "" {
		return ""
	}
	return r.Epoch + ":" + strconv.FormatUint(r.ID, 10)
}

// Valid reports whether the reference names a transport epoch and connection.
func (r ConnectionRef) Valid() bool {
	return r.Epoch != "" && r.ID != 0 && !strings.ContainsAny(r.Epoch, ":/ \t\r\n")
}

// ScopeConnection is one admitted transport connection frozen into a revocation
// scope. ClientID is the actual relay client id, which may carry a bounded
// suffix for a second device connection.
type ScopeConnection struct {
	Ref      ConnectionRef
	ClientID string
}

// Valid reports whether the frozen connection can be targeted by a scoped
// control operation.
func (c ScopeConnection) Valid() bool {
	return c.Ref.Valid() && c.ClientID != ""
}

// ScopeGrant is one frozen Host/device grant authorization. It records the
// grant generation and the post-commit revocation generation so a delayed
// retry fences exactly the authorization it was created for.
type ScopeGrant struct {
	HostID                     string
	DeviceID                   string
	EnrollmentGeneration       uint64
	GrantGeneration            uint64
	RevocationGeneration       uint64
	DeviceRevocationGeneration uint64
	// Connections are the admitted device connections frozen for this grant.
	Connections []ScopeConnection
}

// Revision is the WebSocket policy generation for this frozen grant.
func (g ScopeGrant) Revision() uint64 {
	return g.DeviceRevocationGeneration<<40 | g.RevocationGeneration<<20 | g.GrantGeneration
}

// RevocationScope is one frozen revocation operation. It captures the exact
// authorization generations and, when live, the admitted WebSocket connection
// instances observed for that scope. Enforcement never re-reads a newer
// generation from the durable grant row.
type RevocationScope struct {
	HostID     string
	DeviceID   string
	DeviceWide bool
	// EnrollmentGeneration is the managed Host enrollment the frozen scope
	// belongs to; zero is the Standalone generation.
	EnrollmentGeneration uint64
	// Grants holds every frozen grant authorization of the scope. A single
	// grant scope has one entry; a device-wide or Host-disable scope has one
	// per revoked Host/device pair. Each grant carries the admitted device
	// connections observed while the frozen scope was still current.
	Grants []ScopeGrant
	// HostConnection is the newest admitted Host connection for a Host-disable
	// scope. It is kept for receipts and compatibility; HostConnections is the
	// complete frozen set that enforcement targets.
	HostConnection *ScopeConnection
	// HostConnections holds every live Host connection observed when a
	// Host-disable scope was frozen, ordered oldest to newest. A reconnect
	// overlap can leave several sockets admitted for one enrollment, and every
	// one of them must close with the removed Host. A connection admitted after
	// the freeze (for example a re-added enrollment generation) is not part of
	// this list and must not be closed by a delayed retry.
	HostConnections []ScopeConnection
	// EnrollmentSuperseded reports that a newer enrollment generation superseded
	// this scope (a Host-disable or grant-revocation scope) before it was
	// enforced. The old scope then owns no current Host connection, Device
	// subscription or grant, so a delayed retry must be an idempotent success
	// that touches none of the re-added Host's live state.
	EnrollmentSuperseded bool
}

// Frozen returns a deep copy so a retry cannot mutate the stored scope.
func (s RevocationScope) Frozen() RevocationScope {
	out := s
	if len(s.Grants) > 0 {
		out.Grants = make([]ScopeGrant, len(s.Grants))
		for i, grant := range s.Grants {
			out.Grants[i] = grant
			if len(grant.Connections) > 0 {
				out.Grants[i].Connections = append([]ScopeConnection(nil), grant.Connections...)
			}
		}
	}
	if s.HostConnection != nil {
		host := *s.HostConnection
		out.HostConnection = &host
	}
	if len(s.HostConnections) > 0 {
		out.HostConnections = append([]ScopeConnection(nil), s.HostConnections...)
	}
	return out
}

// EnrollmentReplaced reports whether the current enrollment generation is
// newer than the frozen one. In that case the old scope was already replaced
// and no current connection belongs to it.
func (s RevocationScope) EnrollmentReplaced(current uint64) bool {
	return current > s.EnrollmentGeneration
}

// EnforcementReceipt reports which frozen connection instances a scoped
// operation confirmed. An absent or already replaced connection counts as
// enforced for the old scope, so an empty Applied set is still success.
type EnforcementReceipt struct {
	Scope   RevocationScope
	Applied []ScopeConnection
	Absent  bool
}

// Primary returns the first applied connection, the evidence persisted in a
// durable receipt row. A scope with several frozen connections keeps the
// remaining evidence in the receipt map and Access audit trail.
func (r EnforcementReceipt) Primary() *ConnectionRef {
	for _, connection := range r.Applied {
		if !connection.Ref.Valid() {
			continue
		}
		ref := connection.Ref
		return &ref
	}
	return nil
}
