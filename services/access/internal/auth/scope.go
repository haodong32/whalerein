package auth

import (
	"context"
	"errors"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// grantScope freezes one grant authorization for enforcement. The revocation
// generation is advanced by one because the durable revoke commits before the
// WebSocket fence is installed; the frozen generation still names the exact
// authorization that was revoked.
func grantScope(grant store.AdmissionGrant, hostID, deviceID string) store.RevocationScope {
	return store.RevocationScope{
		HostID:               hostID,
		DeviceID:             deviceID,
		EnrollmentGeneration: grant.EnrollmentGeneration,
		Grants: []store.ScopeGrant{{
			HostID:                     hostID,
			DeviceID:                   deviceID,
			EnrollmentGeneration:       grant.EnrollmentGeneration,
			GrantGeneration:            grant.GrantGeneration,
			RevocationGeneration:       grant.RevocationGeneration + 1,
			DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
		}},
	}
}

// freezeGrantConnections attaches the admitted device connections to every
// frozen grant of the scope. The list is deduplicated and sorted by the line
// manager, which drops references from a previous Access epoch.
func (s *Service) freezeGrantConnections(scope store.RevocationScope, deviceID string) store.RevocationScope {
	connectionPresence, ok := s.presence.(ConnectionPresence)
	if !ok || deviceID == "" {
		return scope
	}
	connections := connectionPresence.DeviceConnections(deviceID)
	for index := range scope.Grants {
		scope.Grants[index].Connections = append([]store.ScopeConnection(nil), connections...)
	}
	return scope
}

// freezeHostConnection attaches every admitted Host connection to a
// Host-disable scope. A reconnect overlap can leave several live sockets for
// the same enrollment; enforcement must close all of them, while a connection
// admitted after this snapshot belongs to a re-added generation and is left
// untouched by a delayed retry.
func (s *Service) freezeHostConnection(scope store.RevocationScope) store.RevocationScope {
	connectionPresence, ok := s.presence.(ConnectionPresence)
	if !ok || scope.HostID == "" {
		return scope
	}
	connections := connectionPresence.HostConnections(scope.HostID)
	frozen := make([]store.ScopeConnection, 0, len(connections))
	for _, connection := range connections {
		if connection.Valid() {
			frozen = append(frozen, connection)
		}
	}
	if len(frozen) == 0 {
		return scope
	}
	scope.HostConnections = frozen
	primary := frozen[len(frozen)-1]
	scope.HostConnection = &primary
	return scope
}

// currentEnrollmentGeneration reads the current managed enrollment generation.
// Standalone Hosts and unknown enrollments report zero.
func (s *Service) currentEnrollmentGeneration(ctx context.Context, hostID string) (uint64, error) {
	enrollment, err := s.store.Enrollment(ctx, hostID)
	if errors.Is(err, store.ErrNotFound) {
		return 0, nil
	}
	if err != nil {
		return 0, err
	}
	if enrollment.Generation <= 0 {
		return 0, nil
	}
	return uint64(enrollment.Generation), nil
}

// enforceFrozenGrant applies one frozen grant scope. When the enrollment was
// already replaced, the old scope owns no current connection and its grant row
// is left alone; Access still receives the generation fence so a queued or
// delayed installation cannot restore the old authorization. The scope is
// marked superseded so enforcement returns an idempotent old-scope success
// without denying or dropping the re-added Host's current grant or scope.
func (s *Service) enforceFrozenGrant(ctx context.Context, scope store.RevocationScope, revoke bool) (store.EnforcementReceipt, error) {
	frozen := scope.Frozen()
	current, err := s.currentEnrollmentGeneration(ctx, frozen.HostID)
	if err != nil {
		return store.EnforcementReceipt{Scope: frozen}, err
	}
	replaced := frozen.EnrollmentReplaced(current)
	if !replaced {
		frozen = s.freezeGrantConnections(frozen, frozen.DeviceID)
	}
	if revoke && !replaced {
		revokedGrants := make([]store.ScopeGrant, 0, len(frozen.Grants))
		for _, grant := range frozen.Grants {
			revoked, err := s.store.RevokeGrantGeneration(ctx, grant.HostID, grant.DeviceID, grant.GrantGeneration, s.now())
			if err != nil {
				return store.EnforcementReceipt{Scope: frozen}, err
			}
			if !revoked {
				// A newer grant generation replaced the frozen one after it
				// was captured. Leave the newer authorization, its local
				// admission entry and its connection untouched, and keep the
				// replaced grant out of enforcement as well.
				s.logger.Info("grant revocation skipped a replaced grant generation",
					"host", s.masker.Host(grant.HostID), "device", s.masker.Device(grant.DeviceID),
					"frozen_generation", grant.GrantGeneration)
				continue
			}
			s.admission.Deny(grant.HostID, grant.DeviceID)
			revokedGrants = append(revokedGrants, grant)
		}
		frozen.Grants = revokedGrants
		if len(revokedGrants) == 0 {
			// Every frozen grant was already replaced before this retry. No
			// current grant needs fencing or Host-scope dropping, so the old
			// scope is an idempotent absent success and no notice is sent.
			return store.EnforcementReceipt{Scope: frozen, Absent: true}, nil
		}
	}
	if !revoke && !replaced {
		// The exact-proof path revokes generation G durably and then fences the
		// frozen scope. A fresh pairing can commit and become locally admitted
		// generation G+1 between those steps; that newer authorization must
		// never be denied or have its Host scope dropped by the stale proof.
		currentGrants := make([]store.ScopeGrant, 0, len(frozen.Grants))
		for _, grant := range frozen.Grants {
			current, err := s.store.AdmissionGrantFor(ctx, grant.HostID, grant.DeviceID)
			switch {
			case errors.Is(err, store.ErrNotFound):
				// No newer grant exists to preserve; keep the fence for any
				// stale cached authorization of the frozen generation.
				currentGrants = append(currentGrants, grant)
			case err != nil:
				return store.EnforcementReceipt{Scope: frozen}, err
			case current.GrantGeneration != grant.GrantGeneration:
				s.logger.Info("grant revocation skipped a replaced grant generation",
					"host", s.masker.Host(grant.HostID), "device", s.masker.Device(grant.DeviceID),
					"frozen_generation", grant.GrantGeneration,
					"current_generation", current.GrantGeneration)
			default:
				currentGrants = append(currentGrants, grant)
			}
		}
		frozen.Grants = currentGrants
		if len(currentGrants) == 0 {
			return store.EnforcementReceipt{Scope: frozen, Absent: true}, nil
		}
	}
	frozen.EnrollmentSuperseded = replaced
	receipt, err := s.enforcer.RevokeGrant(ctx, frozen)
	if err != nil {
		return store.EnforcementReceipt{Scope: frozen}, err
	}
	if !replaced && s.presence.IsHostOnline(ctx, frozen.HostID) {
		if err := s.notifyRevokedGrant(ctx, frozen.HostID, frozen.DeviceID); err != nil {
			return receipt, err
		}
	}
	return receipt, nil
}
