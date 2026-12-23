package external

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// DevicePairing runs the common Noise handshake after portable authorization.
type DevicePairing interface {
	ClaimCloud(context.Context, *whalereinv1.PairingClaimRequest, pairing.CloudScope) (*whalereinv1.PairingClaimResponse, error)
}

// DeviceGrantStore revokes one Cloud-scoped regional grant.
type DeviceGrantStore interface {
	BeginCloudDeviceRevocation(context.Context, string, string, string, time.Time) (store.CloudDeviceRevocation, error)
	CompleteCloudDeviceRevocationAt(context.Context, string, string, int64, *store.ConnectionRef, time.Time) error
	ClearCloudDeviceRevocation(context.Context, string, string, string, int64) error
}

// DeviceGrantEnforcer applies one frozen grant revocation scope to live
// clients and reports the connection instances Access confirmed.
type DeviceGrantEnforcer interface {
	EnforceRevocationScope(context.Context, store.RevocationScope) (store.EnforcementReceipt, error)
}

// PairDevice verifies the account authorization before forwarding a Noise claim.
func (s *Service) PairDevice(ctx context.Context, authorization *whalereinv1.ExternalAuthorization, claim *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error) {
	if s.devicePairing == nil || s.deviceGrants == nil {
		return nil, ErrEnforcementUnavailable
	}
	now := s.now()
	var permission store.DeviceSession
	if s.requireDeviceSession || (s.trust.SessionAuthorityRevision != "" && authorization.GetPrecondition() != "") {
		cred, _ := ctx.Value(deviceSessionCredentialKey{}).(deviceSessionCredential)
		if len(cred.digest) != sha256.Size || s.deviceSessions == nil {
			return nil, ErrAuthorizationMismatch
		}
		var err error
		permission, err = s.admitSessionPermit(ctx, cred.credential, cred.digest, now)
		if err != nil {
			return nil, err
		}
	}

	if err := s.trust.Verify(authorization, PurposeDevicePairing, now); err != nil {
		return nil, err
	}
	a := authorization
	if a.AuthVersion != AuthVersion || a.IssuedAtUnixMs <= 0 ||
		time.UnixMilli(a.IssuedAtUnixMs).After(now.Add(s.trust.ClockSkew)) ||
		a.ExpiresAtUnixMs <= a.IssuedAtUnixMs || len(a.Nonce) < 16 || len(a.DevicePublicKeys) != 1 ||
		len(a.DevicePublicKeys[0]) != identity.PublicKeySize || len(a.HostPublicKeys) != 2 ||
		a.DeviceId != claim.GetDeviceId() || a.OperationId != claim.GetClaimId() {
		return nil, ErrAuthorizationMismatch
	}
	for _, value := range []string{a.AuthorizationId, a.Issuer, a.Audience, a.WorkspaceId, a.RegionId,
		a.EnrollmentRevision, a.HostId, a.DeviceId, a.OperationId} {
		if value == "" || strings.ContainsAny(value, "\r\n") {
			return nil, ErrAuthorizationMismatch
		}
	}
	// The Device grant is addressed through WebSocket channels and the Host
	// bearer credential, so a Cloud authorization outside the routing alphabet
	// cannot establish a usable pairing.
	if !identifier.ValidHostID(a.HostId) || !identifier.ValidDeviceID(a.DeviceId) {
		return nil, ErrAuthorizationMismatch
	}
	if permission.ID != "" {
		fingerprint := identity.Fingerprint(a.DevicePublicKeys[0])
		if permission.ID != a.Precondition || permission.DeviceID != a.DeviceId ||
			permission.WorkspaceID != a.WorkspaceId || permission.RegionID != a.RegionId ||
			permission.KeyFingerprint != fingerprint ||
			permission.AuthorityRevision != s.trust.SessionAuthorityRevision {
			return nil, ErrAuthorizationMismatch
		}
	}
	host, err := s.store.Enrollment(ctx, a.HostId)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrAuthorizationMismatch
		}
		return nil, mapStoreError(err)
	}
	if host.DisabledAt != nil || host.State != "enrollment_ready" {
		return nil, ErrEnrollmentDisabled
	}
	if host.WorkspaceID != a.WorkspaceId || !contains(a.HostPublicKeys, host.HostSigningPublicKey) ||
		!contains(a.HostPublicKeys, host.HostPqPublicKey) {
		return nil, ErrAuthorizationMismatch
	}
	if host.EnrollmentRevision != a.EnrollmentRevision {
		return nil, ErrStaleRevision
	}
	var keyGeneration int64
	if a.ExpectedRevision != "" {
		parsed, err := strconv.ParseInt(a.ExpectedRevision, 10, 64)
		if err != nil || parsed <= 0 {
			return nil, ErrAuthorizationMismatch
		}
		keyGeneration = parsed
	}
	if permission.ID != "" {
		ctx = store.WithDeviceSessionAuthority(ctx, s.trust.SessionAuthorityRevision)
	}
	response, err := s.devicePairing.ClaimCloud(ctx, claim, pairing.CloudScope{
		Issuer: a.Issuer, Audience: a.Audience, WorkspaceID: a.WorkspaceId, RegionID: a.RegionId,
		Revision: a.EnrollmentRevision, HostID: a.HostId, DeviceID: a.DeviceId,
		OperationID: a.OperationId, SessionID: permission.ID, KeyGeneration: keyGeneration,
		HostKey: identity.PublicKey(host.HostSigningPublicKey, host.HostPqPublicKey), DeviceKey: a.DevicePublicKeys[0],
		ExpiresAt: time.UnixMilli(a.ExpiresAtUnixMs),
	})
	return response, mapStoreError(err)
}

// ErrDeviceGrantMissing means the exact Host is known in the requested scope
// and has no grant for this Device.
var ErrDeviceGrantMissing = errors.New("cloud device grant is missing")

// RevokeDeviceGrant leaves a pending fence if live enforcement is unavailable.
// The receipt freezes the grant and enrollment generations, so a retry never
// revokes a newer grant and records enforced_at only after Access confirms
// the frozen scope. An absent or already replaced connection counts as
// enforced for the old scope.
func (s *Service) RevokeDeviceGrant(ctx context.Context, workspaceID, hostID, deviceID string) error {
	if s.deviceGrants == nil || s.deviceEnforcer == nil {
		return ErrEnforcementUnavailable
	}
	frozen, err := s.deviceGrants.BeginCloudDeviceRevocation(ctx, workspaceID, hostID, deviceID, s.now())
	if err != nil {
		return mapStoreError(err)
	}
	if frozen.Enforced {
		return nil
	}
	if !frozen.Exists {
		return mapStoreError(s.deviceGrants.CompleteCloudDeviceRevocationAt(ctx, hostID, deviceID, frozen.EnrollmentGeneration, nil, s.now()))
	}
	receipt, err := s.deviceEnforcer.EnforceRevocationScope(ctx, frozen.Scope())
	if err != nil {
		return fmt.Errorf("%w: %v", ErrEnforcementUnavailable, err)
	}
	return mapStoreError(s.deviceGrants.CompleteCloudDeviceRevocationAt(ctx, hostID, deviceID, frozen.EnrollmentGeneration, receipt.Primary(), s.now()))
}
