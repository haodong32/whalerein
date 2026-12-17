package external

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

type HostClientProbe interface {
	PublishAndAwait(context.Context, string, *whalereinv1.HostRequest, time.Duration) (*whalereinv1.HostResult, error)
}

// RegisterSessionProof relays a possession proof for an authorized Host of the
// exact live Device session named by the bearer.
func (s *Service) RegisterSessionProof(ctx context.Context, sessionID, credential string, proof *whalereinv1.SessionProof) error {
	if s.hostClientProbe == nil || s.deviceSessions == nil {
		return ErrEnforcementUnavailable
	}
	now := s.now()
	issued, expires := proof.GetIssuedAtUnixMs(), proof.GetExpiresAtUnixMs()
	if credential == "" || proof.GetSessionId() != sessionID || !identifier.ValidSessionID(sessionID) ||
		!identifier.ValidHostID(proof.GetHostId()) || !identifier.ValidDeviceID(proof.GetDeviceId()) ||
		!identifier.ValidOpaqueID(proof.GetChannelId(), identifier.MaxChannelIDBytes) || len(proof.GetTranscriptHash()) != 32 ||
		issued <= 0 || expires <= issued || expires <= now.UnixMilli() ||
		expires-issued > 60_000 || issued > now.Add(5*time.Second).UnixMilli() {
		return ErrAuthorizationMismatch
	}
	digest, err := PermitDigest(credential)
	if err != nil {
		return ErrAuthorizationMismatch
	}
	permission, err := s.admitSessionPermit(ctx, credential, digest, now)
	if err != nil {
		if errors.Is(err, ErrEnforcementUnavailable) {
			return err
		}
		return ErrAuthorizationMismatch
	}
	if permission.ID != sessionID || permission.DeviceID != proof.GetDeviceId() ||
		permission.AuthorityRevision != s.trust.SessionAuthorityRevision ||
		len(permission.ProofPublicKey) != ed25519.PublicKeySize {
		return ErrAuthorizationMismatch
	}
	hosts, err := s.deviceSessions.DeviceSessionHosts(ctx, permission)
	if err != nil {
		return fmt.Errorf("%w: read session proof scope", ErrEnforcementUnavailable)
	}
	if !hosts[proof.GetHostId()] {
		return ErrAuthorizationMismatch
	}
	if !ed25519.Verify(permission.ProofPublicKey, sessionProofInput(proof), proof.GetSignature()) {
		return ErrProofInvalid
	}
	return s.relaySessionProof(ctx, proof)
}

func sessionProofInput(proof *whalereinv1.SessionProof) []byte {
	return []byte(fmt.Sprintf("whalerein/v1/session-proof|%s|%s|%s|%s|%s|%d|%d",
		proof.GetSessionId(), proof.GetHostId(), proof.GetDeviceId(), proof.GetChannelId(),
		base64.RawURLEncoding.EncodeToString(proof.GetTranscriptHash()),
		proof.GetIssuedAtUnixMs(), proof.GetExpiresAtUnixMs()))
}

func (s *Service) relaySessionProof(ctx context.Context, proof *whalereinv1.SessionProof) error {
	body, err := proto.Marshal(proof)
	if err != nil {
		return err
	}
	return s.publishHostRequest(ctx, proof.GetHostId(),
		whalereinv1.RequestKind_REQUEST_KIND_SESSION_PROOF,
		proof.GetDeviceId(), proof.GetChannelId(), body)
}

// publishHostRequest is the single Access -> Host request/response shape for
// authority and proof delivery. The caller supplies an already-encoded body.
func (s *Service) publishHostRequest(
	ctx context.Context, hostID string, kind whalereinv1.RequestKind,
	deviceID, channelID string, body []byte,
) error {
	// Allow enough headroom for cross-region RTT jitter when delivering
	// authority permits and session proofs to a remote Host.
	const timeout = 5 * time.Second
	request := &whalereinv1.HostRequest{
		RequestId:       store.NewOperationID(),
		HostId:          hostID,
		DeviceId:        deviceID,
		Kind:            kind,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		ChannelId:       channelID,
		ExpiresAtUnixMs: s.now().Add(timeout).UnixMilli(),
		Body:            body,
	}
	probeCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	result, err := s.hostClientProbe.PublishAndAwait(probeCtx, hostID, request, timeout)
	if err != nil {
		return fmt.Errorf("%w: %v", ErrEnforcementUnavailable, err)
	}
	if result.GetRequestId() != request.RequestId || result.GetHostId() != hostID ||
		result.GetStatus() != whalereinv1.OnlineStatus_succeeded {
		return ErrEnforcementUnavailable
	}
	return nil
}

// RelayAuthority forwards a Cloud-signed scoped authority to the exact Host it
// names. Access is stateless here: it authenticates the bearer session, proves
// the authority belongs to that session and an active grant, and forwards the
// envelope. The Host verifies the issuer signature independently.
func (s *Service) RelayAuthority(ctx context.Context, credential string, authority *whalereinv1.ScopedAuthority) error {
	if s.hostClientProbe == nil || s.deviceSessions == nil || authority == nil {
		return ErrEnforcementUnavailable
	}
	now := s.now()
	issued, expires := authority.GetIssuedAtUnixMs(), authority.GetExpiresAtUnixMs()
	if credential == "" || authority.GetHostId() == "" || authority.GetDeviceId() == "" ||
		authority.GetSessionId() == "" || len(authority.GetSessionProofPublicKey()) != ed25519.PublicKeySize ||
		issued <= 0 || expires <= issued || expires <= now.UnixMilli() ||
		issued > now.Add(5*time.Second).UnixMilli() || now.Sub(time.UnixMilli(issued)) > 5*time.Minute {
		return ErrAuthorizationMismatch
	}
	digest, err := PermitDigest(credential)
	if err != nil {
		return ErrAuthorizationMismatch
	}
	permission, err := s.admitSessionPermit(ctx, credential, digest, now)
	if err != nil {
		if errors.Is(err, ErrEnforcementUnavailable) {
			return err
		}
		return ErrAuthorizationMismatch
	}
	if permission.ID != authority.GetSessionId() || permission.DeviceID != authority.GetDeviceId() ||
		permission.AuthorityRevision != s.trust.SessionAuthorityRevision {
		return ErrAuthorizationMismatch
	}
	hosts, err := s.deviceSessions.DeviceSessionHosts(ctx, permission)
	if err != nil {
		return fmt.Errorf("%w: read authority scope", ErrEnforcementUnavailable)
	}
	if !hosts[authority.GetHostId()] {
		return ErrAuthorizationMismatch
	}
	body, err := proto.Marshal(authority)
	if err != nil {
		return err
	}
	return s.publishHostRequest(ctx, authority.GetHostId(),
		whalereinv1.RequestKind_REQUEST_KIND_AUTHORITY,
		authority.GetDeviceId(), "", body)
}
