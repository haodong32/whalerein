package external

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

const PurposeDeviceSession = "device_session"

// MaxDeviceSessionLifetime bounds regional use when Cloud is unreachable.
const MaxDeviceSessionLifetime = 5 * time.Minute

// MaxSessionPermitBytes bounds one presented permit before decoding.
const MaxSessionPermitBytes = 8 << 10

// sessionField covers the remaining bounded authorization metadata fields
// (authorization, workspace, region, revision and environment identifiers).
// Routing identifiers (host_id, device_id) and session ids use the shared
// contract in internal/identifier.
var sessionField = regexp.MustCompile(`^[A-Za-z0-9_.:-]{1,128}$`)

type DeviceSessionStore interface {
	AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error
	RevokeDeviceSession(context.Context, string, int64) error
	DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error)
	DeviceSessionPairingStatus(context.Context, store.DeviceSession, string, string) (string, error)
	DeviceSessionHosts(context.Context, store.DeviceSession) (map[string]bool, error)
}

// DeviceSessionPairingOutcomeReader is the extended reader that returns the
// committed Host-owned grant identity with a ready pairing outcome. Older
// stores implement only DeviceSessionStore; the service falls back to the
// state-only read for them.
type DeviceSessionPairingOutcomeReader interface {
	DeviceSessionPairingOutcome(context.Context, store.DeviceSession, string, string) (store.DeviceSessionPairing, error)
}

// PairingStatus is the authenticated pairing outcome surfaced to the Device.
// GrantID is empty unless State is "ready".
type PairingStatus struct {
	State   string
	GrantID string
}

// RevocationFreshness reports whether the local revocation cursor is current
// enough to admit a signed App-session permit without calling Cloud.
type RevocationFreshness interface {
	Fresh(now time.Time) bool
}

// ConfigureRevocationFreshness binds the revocation freshness checker used
// before admitting a signed App-session permit on external endpoints.
func (s *Service) ConfigureRevocationFreshness(freshness RevocationFreshness) {
	s.revocationFreshness = freshness
}

type DeviceSessionEnforcer interface {
	EndDeviceSession(context.Context, string) error
}

// VerifySessionPermit validates the signed permit a client presents to Access.
// The signature, audience, environment, region, device binding, lifetime and
// clock skew are all checked locally with the pinned Cloud key; nothing is
// fetched from Cloud and no state is written here.
func (s *Service) VerifySessionPermit(token string, now time.Time) (store.DeviceSession, error) {
	raw, err := base64.RawURLEncoding.Strict().DecodeString(token)
	if err != nil || len(raw) == 0 || len(raw) > MaxSessionPermitBytes {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	a := &whalereinv1.ExternalAuthorization{}
	if err := proto.Unmarshal(raw, a); err != nil {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	if err := s.trust.Verify(a, PurposeDeviceSession, now); err != nil {
		return store.DeviceSession{}, err
	}
	id := a.GetOperationId()
	if !identifier.ValidSessionID(id) {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	for _, field := range []string{a.AuthorizationId, a.WorkspaceId, a.RegionId,
		a.EnrollmentRevision, a.Precondition} {
		if !sessionField.MatchString(field) {
			return store.DeviceSession{}, ErrAuthorizationMismatch
		}
	}
	if !identifier.ValidDeviceID(a.DeviceId) {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	revision, err := strconv.ParseInt(a.ExpectedRevision, 10, 64)
	issuedAt := time.UnixMilli(a.IssuedAtUnixMs)
	expiresAt := time.UnixMilli(a.ExpiresAtUnixMs)
	if err != nil || revision <= 0 || a.AuthVersion != AuthVersion ||
		a.Precondition != s.trust.SessionEnvironment || a.EnrollmentRevision != s.trust.SessionAuthorityRevision ||
		a.IssuedAtUnixMs <= 0 || issuedAt.After(now.Add(s.trust.ClockSkew)) ||
		!expiresAt.After(issuedAt) || expiresAt.Sub(issuedAt) > MaxDeviceSessionLifetime ||
		!expiresAt.After(now) ||
		len(a.DevicePublicKeys) != 1 || len(a.DevicePublicKeys[0]) != identity.PublicKeySize ||
		len(a.SessionProofPublicKey) != ed25519.PublicKeySize ||
		len(a.Nonce) != sha256.Size || a.HostId != "" || len(a.HostPublicKeys) != 0 {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	return store.DeviceSession{
		ID: id, WorkspaceID: a.WorkspaceId, RegionID: a.RegionId, DeviceID: a.DeviceId,
		KeyFingerprint:    identity.Fingerprint(a.DevicePublicKeys[0]),
		AuthorityRevision: a.EnrollmentRevision,
		// The presented permit token is the bearer credential. Access stores the
		// digest of the canonical decoded protobuf, not of one base64 spelling:
		// the token is the only credential form, so two encodings of the same
		// permit must never produce two digests and fence each other.
		CredentialHash: HashBytes(raw),
		ProofPublicKey: a.SessionProofPublicKey,
		Revision:       revision, ExpiresAt: expiresAt,
	}, nil
}

func (s *Service) RevokeDeviceSession(ctx context.Context, id string, revision int64) error {
	if s.deviceSessions == nil || s.sessionEnforcer == nil {
		return ErrEnforcementUnavailable
	}
	if !identifier.ValidSessionID(id) || revision <= 0 {
		return ErrAuthorizationMismatch
	}
	if err := s.deviceSessions.RevokeDeviceSession(ctx, id, revision); err != nil {
		return mapStoreError(err)
	}
	if err := s.sessionEnforcer.EndDeviceSession(ctx, id); err != nil {
		return fmt.Errorf("%w: %v", ErrEnforcementUnavailable, err)
	}
	return nil
}

// EndRevokedSession applies the local fence and closes the live connections of
// one session revoked by the Central log.
func (s *Service) EndRevokedSession(ctx context.Context, sessionID string, revision int64) error {
	if revision <= 0 {
		revision = 1
	}
	return s.RevokeDeviceSession(ctx, sessionID, revision)
}

type deviceSessionCredentialKey struct{}

type deviceSessionCredential struct {
	credential string
	digest     []byte
}

// PermitDigest returns the canonical digest Access stores for one presented
// permit. The strict decoder rejects non-canonical raw-URL spellings (padding,
// trailing bits), so a single accepted permit has exactly one digest.
func PermitDigest(token string) ([]byte, error) {
	raw, err := base64.RawURLEncoding.Strict().DecodeString(token)
	if err != nil || len(raw) == 0 || len(raw) > MaxSessionPermitBytes {
		return nil, ErrAuthorizationMismatch
	}
	return HashBytes(raw), nil
}

// WithDeviceSessionCredential passes the presented bearer permit and its
// canonical digest to portable pairing. A malformed credential stores a nil
// digest so pairing refuses it.
func WithDeviceSessionCredential(ctx context.Context, credential string) context.Context {
	digest, err := PermitDigest(credential)
	if err != nil {
		digest = nil
	}
	return context.WithValue(ctx, deviceSessionCredentialKey{}, deviceSessionCredential{
		credential: credential,
		digest:     digest,
	})
}

// AdmitSessionPermit is the single local admission path for client-presented
// App-session permits across Access (WebSocket auth, device HTTP routes,
// Cloud pairing, pairing status, session proofs and authority relays).
//
// It enforces local revocation cursor freshness, verifies the signed permit
// against the pinned Cloud key currently configured on this node, reuses an
// already-admitted session on a digest cache hit, and persists the verified
// claims through AdmitDeviceSession only on a cache miss.
func (s *Service) AdmitSessionPermit(ctx context.Context, token string) (store.DeviceSession, error) {
	digest, err := PermitDigest(token)
	if err != nil {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	return s.admitSessionPermit(ctx, token, digest, s.now())
}

func (s *Service) admitSessionPermit(ctx context.Context, credential string, digest []byte, now time.Time) (store.DeviceSession, error) {
	if s.deviceSessions == nil {
		return store.DeviceSession{}, ErrEnforcementUnavailable
	}
	if len(digest) != sha256.Size {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	if s.revocationFreshness != nil && !s.revocationFreshness.Fresh(now) {
		return store.DeviceSession{}, ErrEnforcementUnavailable
	}
	if credential == "" {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	// Verify the presented permit against the trust currently configured on
	// this node before consulting the local cache. A cached admission row only
	// saves the write; it can never substitute for the signature, issuer,
	// audience, region, environment, authority-revision and time-window
	// validation when pinned keys or serving scope changed since it was written.
	verified, err := s.VerifySessionPermit(credential, now)
	if err != nil {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	permission, err := s.deviceSessions.DeviceSessionByCredential(ctx, digest, now)
	if err == nil {
		if !sameAdmittedSession(permission, verified) {
			// A digest hit whose stored claims disagree with the permit that
			// just verified is inconsistent state: fail closed rather than
			// serving stale or mixed scope. A renewal changes the credential
			// digest, so it takes the cache-miss path below.
			return store.DeviceSession{}, ErrAuthorizationMismatch
		}
		return permission, nil
	}
	if errors.Is(err, store.ErrPairingFenced) || errors.Is(err, store.ErrDeviceSessionEnded) {
		return store.DeviceSession{}, ErrAuthorizationMismatch
	}
	if !errors.Is(err, store.ErrNotFound) {
		return store.DeviceSession{}, mapStoreError(err)
	}
	if err := s.deviceSessions.AdmitDeviceSession(ctx, verified, now); err != nil {
		if errors.Is(err, store.ErrPairingFenced) || errors.Is(err, store.ErrDeviceSessionEnded) || errors.Is(err, store.ErrNotFound) {
			return store.DeviceSession{}, ErrAuthorizationMismatch
		}
		return store.DeviceSession{}, mapStoreError(err)
	}
	return verified, nil
}

// sameAdmittedSession reports whether a cached admission row describes exactly
// the permit that was just verified against the current trust. The cache is
// keyed by the canonical credential digest, so a legitimate hit persists the
// same claims; any disagreement is stale or inconsistent state and must not be
// admitted.
func sameAdmittedSession(cached, verified store.DeviceSession) bool {
	return cached.ID == verified.ID &&
		cached.WorkspaceID == verified.WorkspaceID &&
		cached.RegionID == verified.RegionID &&
		cached.DeviceID == verified.DeviceID &&
		cached.KeyFingerprint == verified.KeyFingerprint &&
		cached.AuthorityRevision == verified.AuthorityRevision &&
		cached.Revision == verified.Revision &&
		cached.ExpiresAt.UnixMilli() == verified.ExpiresAt.UnixMilli() &&
		bytes.Equal(cached.ProofPublicKey, verified.ProofPublicKey)
}

// DeviceSessionPairingOutcome admits the regional permit and returns the
// pairing state plus the committed Host-owned grant identity once the outcome
// is ready.
func (s *Service) DeviceSessionPairingOutcome(ctx context.Context, credential, hostID, claimID string) (PairingStatus, error) {
	if s.deviceSessions == nil {
		return PairingStatus{}, ErrEnforcementUnavailable
	}
	permission, err := s.AdmitSessionPermit(ctx, credential)
	if err != nil {
		return PairingStatus{}, err
	}
	if permission.AuthorityRevision != s.trust.SessionAuthorityRevision {
		return PairingStatus{}, ErrAuthorizationMismatch
	}
	if detailed, ok := s.deviceSessions.(DeviceSessionPairingOutcomeReader); ok {
		outcome, err := detailed.DeviceSessionPairingOutcome(ctx, permission, hostID, claimID)
		if err != nil {
			return PairingStatus{}, mapStoreError(err)
		}
		grantID := ""
		if outcome.State == "ready" {
			grantID = outcome.GrantID
		}
		return PairingStatus{State: outcome.State, GrantID: grantID}, nil
	}
	status, err := s.deviceSessions.DeviceSessionPairingStatus(ctx, permission, hostID, claimID)
	if err != nil {
		return PairingStatus{}, mapStoreError(err)
	}
	return PairingStatus{State: status}, nil
}

// DeviceSessionPairingStatus returns only the pairing state for callers that
// do not need the committed Host-owned grant identity.
func (s *Service) DeviceSessionPairingStatus(ctx context.Context, credential, hostID, claimID string) (string, error) {
	outcome, err := s.DeviceSessionPairingOutcome(ctx, credential, hostID, claimID)
	return outcome.State, err
}
