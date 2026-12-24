package auth

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

const (
	// HostAuthInvitation and HostAuthRevoke are the purpose strings covered by
	// both Host identity signatures. The message is
	// whalerein/v1/host-auth|{purpose}|{host_id}|{device_id}|{signed_at_unix_ms}.
	// Invitation leaves device_id empty.
	HostAuthInvitation = "invitation"
	HostAuthRevoke     = "revoke"

	hostAuthPrefix = "whalerein/v1/host-auth"
	// Host authorization accepts a signature two minutes in the past through
	// one minute in the future.
	hostAuthPast   = 2 * time.Minute
	hostAuthFuture = time.Minute
)

// HostSignatureReleaseStore is the optional inverse of the durable replay
// guard. It exists only so a relay operation that failed before any durable
// effect can release its signature for a bounded retry; a successful operation
// never releases.
type HostSignatureReleaseStore interface {
	ReleaseHostSignature(ctx context.Context, signatureHash []byte) error
}

// HostSignatureReplayStore is the optional durable replay guard. A store that
// implements it allows each verified Host signature exactly once across every
// Access replica sharing the database. A store without it falls back to the
// process-local guard, which is correct for one replica and covered by tests.
type HostSignatureReplayStore interface {
	ConsumeHostSignature(ctx context.Context, signatureHash []byte, hostID, purpose, deviceID string, signedAtUnixMs int64, at time.Time) (bool, error)
}

// HostProof is a host-signed request. HostID is the only host the signature
// can authorize.
type HostProof struct {
	Purpose         string
	HostID          string
	DeviceID        string
	GrantID         string
	GrantGeneration uint64
	SignedAtUnixMs  int64
	Signature       []byte
}

func hostAuthMessage(purpose, hostID, deviceID string, signedAt int64) []byte {
	return []byte(fmt.Sprintf("%s|%s|%s|%s|%d", hostAuthPrefix, purpose, hostID, deviceID, signedAt))
}

// RememberHostAuthorizationKey stores the hybrid public key from an
// authenticated HostReady. The first key for a host is kept.
func (s *Service) RememberHostAuthorizationKey(ctx context.Context, hostID string, publicKey []byte) error {
	if hostID == "" || len(publicKey) != identity.PublicKeySize {
		return ErrBadRequest
	}
	key := append([]byte(nil), publicKey...)
	if err := s.store.SetHostAuthorizationKey(ctx, hostID, key); err != nil {
		return fmt.Errorf("remember host authorization key: %w", mapStoreError(err))
	}
	return nil
}

// AuthenticateHostRequest checks a Host signature against its pinned key.
// Both invitations and revocations consume their proofs once.
func (s *Service) AuthenticateHostRequest(ctx context.Context, proof HostProof) error {
	if proof.HostID == "" || (proof.Purpose != HostAuthInvitation && proof.Purpose != HostAuthRevoke) {
		return ErrUnauthorized
	}
	if proof.Purpose == HostAuthRevoke &&
		(proof.DeviceID == "" || proof.GrantID == "" || proof.GrantGeneration == 0) {
		return ErrUnauthorized
	}
	if proof.Purpose == HostAuthInvitation && proof.DeviceID != "" {
		return ErrUnauthorized
	}
	signedAt := time.UnixMilli(proof.SignedAtUnixMs)
	now := s.now()
	if signedAt.Before(now.Add(-hostAuthPast)) || signedAt.After(now.Add(hostAuthFuture)) {
		return ErrSignatureExpired
	}
	if len(proof.Signature) != identity.SignatureSize {
		return ErrUnauthorized
	}
	publicKey, err := s.store.HostAuthorizationKey(ctx, proof.HostID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrUnauthorized
		}
		return fmt.Errorf("authenticate host request: %w", mapStoreError(err))
	}
	message := hostAuthMessage(proof.Purpose, proof.HostID, proof.DeviceID, proof.SignedAtUnixMs)
	if proof.Purpose == HostAuthRevoke {
		message = hostGrantRevocationMessage(proof)
	}
	if !identity.Verify(publicKey, message, proof.Signature) {
		return ErrUnauthorized
	}
	return mapStoreError(s.rememberSignatureOnce(ctx, proof))
}

func hostGrantRevocationMessage(proof HostProof) []byte {
	return []byte(fmt.Sprintf("%s|%s|%s|%s|%s|%d|%d", hostAuthPrefix, HostAuthRevoke,
		proof.HostID, proof.DeviceID, proof.GrantID, proof.GrantGeneration, proof.SignedAtUnixMs))
}

// RevokeHostGrantProof applies only the signed grant tuple. A superseded
// proof may be retried safely and has no effect on newer authorization.
func (s *Service) RevokeHostGrantProof(ctx context.Context, proof HostProof) error {
	if proof.HostID == "" || proof.DeviceID == "" || proof.GrantID == "" || proof.GrantGeneration == 0 {
		return ErrBadRequest
	}
	grant, err := s.store.AdmissionGrantFor(ctx, proof.HostID, proof.DeviceID)
	if errors.Is(err, store.ErrNotFound) || (err == nil && grant.GrantGeneration != proof.GrantGeneration) {
		return nil
	}
	if err != nil {
		return mapStoreError(err)
	}
	scope := grantScope(grant, proof.HostID, proof.DeviceID)
	at := s.now()
	finish := func() {}
	// Keep the admission fence active through enforcement. A fresh pairing
	// racing the revocation then fails its apply step and retries once the
	// exact grant generation is fully fenced, instead of being admitted and
	// then denied or dropped by the stale scope.
	defer func() { finish() }()
	revoked, err := s.store.RevokeExactGrant(ctx, proof.HostID, proof.DeviceID, proof.GrantID, proof.GrantGeneration, at, func() {
		finish = s.admission.BeginGrantRevoke(proof.HostID, proof.DeviceID)
	})
	if err != nil || !revoked {
		return mapStoreError(err)
	}
	if _, err := s.enforceFrozenGrant(ctx, scope, false); err != nil {
		return fmt.Errorf("revoke grant policy: %w", mapStoreError(err))
	}
	s.logger.Info("revocation committed", "source", "host_settings", "trace_id", diagnostics.TraceID(ctx),
		"host", s.masker.Host(proof.HostID), "device", s.masker.Device(proof.DeviceID), "revoked_at_unix_ms", at.UnixMilli())
	return nil
}

// rememberSignatureOnce consumes a verified signature exactly once. The
// durable guard is authoritative when the store supports it, so a captured
// signature cannot be replayed against another replica.
func (s *Service) rememberSignatureOnce(ctx context.Context, proof HostProof) error {
	if guard, ok := s.store.(HostSignatureReplayStore); ok {
		digest := sha256.Sum256(proof.Signature)
		consumed, err := guard.ConsumeHostSignature(ctx, digest[:], proof.HostID, proof.Purpose, proof.DeviceID, proof.SignedAtUnixMs, s.now())
		if err != nil {
			return fmt.Errorf("record host signature: %w", mapStoreError(err))
		}
		if !consumed {
			return ErrUnauthorized
		}
		return nil
	}
	if !s.rememberSignature(proof) {
		return ErrUnauthorized
	}
	return nil
}

// ReleaseHostSignature forgets one consumed signature so the exact same signed
// request can be retried after a transient failure. Callers must only release
// when the operation provably produced no durable effect; the signature window
// still bounds how long a released request is acceptable.
func (s *Service) ReleaseHostSignature(ctx context.Context, proof HostProof) error {
	if len(proof.Signature) != identity.SignatureSize {
		return ErrUnauthorized
	}
	if guard, ok := s.store.(HostSignatureReleaseStore); ok {
		digest := sha256.Sum256(proof.Signature)
		if err := guard.ReleaseHostSignature(ctx, digest[:]); err != nil {
			return fmt.Errorf("release host signature: %w", mapStoreError(err))
		}
		return nil
	}
	key := hostSignatureReplayKey(proof.Signature)
	s.seenMu.Lock()
	delete(s.seen, key)
	s.seenMu.Unlock()
	return nil
}

// hostSignatureReplayKey namespaces the process-local fallback guard by the
// signature digest, exactly like the durable guard's signature_hash key. Keying
// by the signed fields instead would conflate two distinct valid proofs that
// share a host, device and signed-at millisecond (for example a Host revoking
// two grants in one batch), which the durable guard accepts independently.
func hostSignatureReplayKey(signature []byte) string {
	digest := sha256.Sum256(signature)
	return string(digest[:])
}

func (s *Service) rememberSignature(proof HostProof) bool {
	key := hostSignatureReplayKey(proof.Signature)
	cutoff := s.now().Add(-hostAuthPast).UnixMilli()
	s.seenMu.Lock()
	defer s.seenMu.Unlock()
	for seenKey, signedAt := range s.seen {
		if signedAt < cutoff {
			delete(s.seen, seenKey)
		}
	}
	if _, ok := s.seen[key]; ok {
		return false
	}
	s.seen[key] = proof.SignedAtUnixMs
	return true
}

// RememberVerifiedReadiness records a Host route proof after its enrolled
// identity and canonical route tuple have been verified by the route service.
func (s *Service) RememberVerifiedReadiness(ctx context.Context, hostID string, at int64, signature []byte) error {
	if len(signature) != identity.SignatureSize {
		return ErrUnauthorized
	}
	return s.rememberSignatureOnce(ctx, HostProof{
		Purpose: "readiness", HostID: hostID, SignedAtUnixMs: at, Signature: signature,
	})
}
