package auth

import (
	"context"
	"errors"
	"regexp"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/authority"
	"github.com/whalerein/whalerein/services/access/internal/policy"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

var managedSessionID = regexp.MustCompile(`^[A-Za-z0-9_.:-]{1,96}$`)

type DeviceSessionStore interface {
	AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error
	DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error)
	ActiveDeviceSession(context.Context, string, time.Time) (store.DeviceSession, error)
	DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error)
	ListDeviceSessionHostsPage(context.Context, store.DeviceSession, int, int) ([]store.Host, error)
}

func (s *Service) activeSession(ctx context.Context, identity Identity) (store.DeviceSession, error) {
	if s.sessions == nil {
		return store.DeviceSession{}, ErrUnauthorized
	}
	permission, err := s.sessions.ActiveDeviceSession(ctx, identity.SessionID, s.now())
	if errors.Is(err, store.ErrNotFound) || (err == nil && (permission.DeviceID != identity.DeviceID ||
		permission.AuthorityRevision != s.cfg.SessionAuthorityRevision)) {
		return store.DeviceSession{}, ErrUnauthorized
	}
	return permission, err
}

func (s *Service) sessionHosts(ctx context.Context, identity Identity) (store.DeviceSession, map[string]bool, error) {
	permission, err := s.activeSession(ctx, identity)
	if err != nil {
		return store.DeviceSession{}, nil, err
	}
	hosts, err := s.sessions.DeviceSessionHosts(ctx, permission)
	return permission, hosts, err
}

// ManagedBrokerPolicy projects the current broker policy for one managed
// Device session. The result is explicit: Authorized carries the current Host
// grants, Denied reports a session that is no longer current, and Unavailable
// reports authority that cannot be proven. An empty Connection never stands in
// for a decision.
func (s *Service) ManagedBrokerPolicy(ctx context.Context, sessionID, deviceID string) policy.ManagedResult {
	permission, hosts, err := s.sessionHosts(ctx, Identity{DeviceID: deviceID, SessionID: sessionID})
	if errors.Is(err, ErrUnauthorized) {
		return policy.ManagedDeniedResult("managed session is not current")
	}
	if err != nil {
		return policy.ManagedUnavailableResult("managed session authority is unavailable: " + err.Error())
	}
	grants, err := s.store.ListDeviceGrants(ctx, deviceID)
	if err != nil {
		return policy.ManagedUnavailableResult("managed session grants are unavailable: " + err.Error())
	}
	scoped := make([]store.AdmissionGrant, 0, len(hosts))
	for _, grant := range grants {
		if grant.Active && hosts[grant.HostID] {
			scoped = append(scoped, grant)
		}
	}
	if len(scoped) != len(hosts) {
		// The session scope and the durable grant list disagreed. Refuse to
		// advertise a partial policy as the current authority.
		return policy.ManagedUnavailableResult("managed session grants are inconsistent")
	}
	if len(permission.ProofPublicKey) != 32 {
		// A managed session without a proof key is not eligible for authority
		// (AuthorityScopes excludes it). It therefore cannot have a delivered
		// authority, and must never be advertised as usable.
		return policy.ManagedUnavailableResult("managed session has no valid authority proof key")
	}
	if result, delivered := s.authorityDelivered(permission, scoped); !delivered {
		return result
	}
	connection := policy.Build(policy.KindDevice, "", deviceID, scoped)
	connection.SessionID = sessionID
	connection.SessionRevision = permission.Revision
	connection.SessionExpiresAt = permission.ExpiresAt.UnixMilli()
	// A managed session never sends a Device-wide offline event.
	connection.Will = ""
	entries := connection.Entries[:0]
	for _, entry := range connection.Entries {
		if entry.HostID != "" {
			entries = append(entries, entry)
		}
	}
	connection.Entries = entries
	return policy.ManagedAuthorizedResult(connection)
}

// authorityDelivered verifies that every current grant has a delivered
// authority for this exact session and grant generation. A missing, pending,
// failed, or stale record makes the whole projection unavailable.
func (s *Service) authorityDelivered(permission store.DeviceSession, grants []store.AdmissionGrant) (policy.ManagedResult, bool) {
	if len(grants) == 0 {
		return policy.ManagedResult{}, true
	}
	if s.authority == nil {
		return policy.ManagedUnavailableResult("managed session authority delivery is not configured"), false
	}
	for _, grant := range grants {
		publication, ok := s.authority.Publication(grant.HostID, permission.DeviceID, permission.ID)
		if !ok || publication.GrantGeneration != grant.GrantGeneration {
			s.requestAuthorityRenewal()
			return policy.ManagedUnavailableResult("managed session authority is pending for Host " + grant.HostID), false
		}
		switch publication.State {
		case authority.PublicationDelivered:
			continue
		case authority.PublicationFailed:
			s.requestAuthorityRenewal()
			return policy.ManagedUnavailableResult(
				"managed session authority delivery failed for Host " + grant.HostID + ": " + publication.Reason), false
		default:
			return policy.ManagedUnavailableResult("managed session authority is pending for Host " + grant.HostID), false
		}
	}
	return policy.ManagedResult{}, true
}

func (s *Service) requestAuthorityRenewal() {
	if renewal, ok := s.authority.(interface{ RequestRenewal() }); ok {
		renewal.RequestRenewal()
	}
}
