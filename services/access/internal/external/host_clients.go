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
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

type HostClientGrants interface {
	HostClientIDs(ctx context.Context, workspaceID, hostID, revision string) ([]string, error)
}

type HostClientProbe interface {
	PublishAndAwait(context.Context, string, *whalereinv1.HostRequest, time.Duration) (*whalereinv1.HostResult, error)
}

type HostPresence interface {
	HostPresence(hostID string) (online, known bool)
}

type HostClient struct {
	DeviceID  string `json:"deviceId"`
	Connected bool   `json:"connected"`
}

type HostClientList struct {
	Presence string       `json:"presence"`
	Devices  []HostClient `json:"devices"`
}

// HostClients combines verified pairing grants with an on-demand observation
// from the exact Host. The response never contains Session or channel IDs.
func (s *Service) HostClients(ctx context.Context, workspaceID, hostID, revision string) (HostClientList, error) {
	if s.hostClientGrants == nil {
		return HostClientList{}, ErrEnforcementUnavailable
	}
	ids, err := s.hostClientGrants.HostClientIDs(ctx, workspaceID, hostID, revision)
	if err != nil {
		return HostClientList{}, mapStoreError(err)
	}
	list := HostClientList{Presence: "unavailable", Devices: make([]HostClient, 0, len(ids))}
	for _, id := range ids {
		list.Devices = append(list.Devices, HostClient{DeviceID: id})
	}
	if len(ids) == 0 {
		list.Presence = "known"
		return list, nil
	}
	if s.hostPresence == nil {
		return list, nil
	}
	online, known := s.hostPresence.HostPresence(hostID)
	if !known {
		return list, nil
	}
	if !online {
		list.Presence = "known"
		return list, nil
	}
	if s.hostClientProbe == nil {
		return list, nil
	}
	observing, ok := s.observeHostClients(ctx, hostID)
	if !ok {
		return list, nil
	}
	list.Presence = "known"
	for i := range list.Devices {
		_, list.Devices[i].Connected = observing[list.Devices[i].DeviceID]
	}
	return list, nil
}

func (s *Service) observeHostClients(ctx context.Context, hostID string) (map[string]struct{}, bool) {
	const timeout = time.Second
	request := &whalereinv1.HostRequest{
		RequestId:       store.NewOperationID(),
		HostId:          hostID,
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_HOST_CLIENTS,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		ExpiresAtUnixMs: s.now().Add(timeout).UnixMilli(),
	}
	probeCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	result, err := s.hostClientProbe.PublishAndAwait(probeCtx, hostID, request, timeout)
	if err != nil || result.GetRequestId() != request.RequestId || result.GetHostId() != hostID ||
		result.GetStatus() != whalereinv1.OnlineStatus_succeeded {
		return nil, false
	}
	var clients whalereinv1.HostClients
	if err := proto.Unmarshal(result.GetResultBody(), &clients); err != nil || len(clients.ObservingDeviceIds) > 512 {
		return nil, false
	}
	observing := make(map[string]struct{}, len(clients.ObservingDeviceIds))
	for _, id := range clients.ObservingDeviceIds {
		observing[id] = struct{}{}
	}
	return observing, true
}

type sessionProofScope struct {
	sessionID string
	hostID    string
	deviceID  string
}

type cachedSessionProof struct {
	proof     *whalereinv1.SessionProof
	publicKey [ed25519.PublicKeySize]byte
	expiresAt time.Time
}

// RegisterSessionProof relays a possession proof for an authorized Host of the
// exact live Device session named by the bearer.
func (s *Service) RegisterSessionProof(ctx context.Context, sessionID, credential string, proof *whalereinv1.SessionProof) error {
	if s.hostClientProbe == nil || s.deviceSessions == nil {
		return ErrEnforcementUnavailable
	}
	now := s.now()
	issued, expires := proof.GetIssuedAtUnixMs(), proof.GetExpiresAtUnixMs()
	if credential == "" || proof.GetSessionId() != sessionID || !sessionIDField.MatchString(sessionID) ||
		!sessionField.MatchString(proof.GetHostId()) || !sessionField.MatchString(proof.GetDeviceId()) ||
		!sessionField.MatchString(proof.GetChannelId()) || len(proof.GetTranscriptHash()) != 32 ||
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
	key := sessionProofScope{sessionID, proof.GetHostId(), proof.GetDeviceId()}
	cached := cachedSessionProof{
		proof:     proto.Clone(proof).(*whalereinv1.SessionProof),
		publicKey: [ed25519.PublicKeySize]byte(permission.ProofPublicKey),
		expiresAt: permission.ExpiresAt,
	}
	if proofExpiry := time.UnixMilli(expires); proofExpiry.Before(cached.expiresAt) {
		cached.expiresAt = proofExpiry
	}
	const maxSessionProofs = 16384
	s.proofMu.Lock()
	if s.sessionProofs == nil {
		s.sessionProofs = make(map[sessionProofScope]cachedSessionProof)
	}
	if _, exists := s.sessionProofs[key]; !exists && len(s.sessionProofs) >= maxSessionProofs {
		now := s.now()
		for scope, entry := range s.sessionProofs {
			if !now.Before(entry.expiresAt) {
				delete(s.sessionProofs, scope)
			}
		}
		if len(s.sessionProofs) >= maxSessionProofs {
			// Evict one arbitrary entry to enforce the hard memory cap.
			for scope := range s.sessionProofs {
				delete(s.sessionProofs, scope)
				break
			}
		}
	}
	s.sessionProofs[key] = cached
	s.proofMu.Unlock()
	return s.relaySessionProof(ctx, proof)
}

func sessionProofInput(proof *whalereinv1.SessionProof) []byte {
	return []byte(fmt.Sprintf("whalerein/v1/session-proof|%s|%s|%s|%s|%s|%d|%d",
		proof.GetSessionId(), proof.GetHostId(), proof.GetDeviceId(), proof.GetChannelId(),
		base64.RawURLEncoding.EncodeToString(proof.GetTranscriptHash()),
		proof.GetIssuedAtUnixMs(), proof.GetExpiresAtUnixMs()))
}

// SweepSessionProofs reclaims expired entries even when no new proofs arrive.
func (s *Service) SweepSessionProofs() {
	now := s.now()
	s.proofMu.Lock()
	defer s.proofMu.Unlock()
	for scope, cached := range s.sessionProofs {
		if !now.Before(cached.expiresAt) {
			delete(s.sessionProofs, scope)
		}
	}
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
		return err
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
