package pairing

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

type completedClaim struct {
	managed  bool
	response *whalereinv1.PairingClaimResponse
	cloud    bool
	commit   *whalereinv1.HostRequest
	ready    bool
}

// Service implements invitation and claim flows.
// hostGrantIDPattern bounds the opaque Host-owned grant identity accepted from
// a Host COMMIT acknowledgement. Access never derives it; it only refuses an
// obviously malformed value instead of persisting it as an authority.
// committedOutcome recovers only an exact authenticated FINISH and separately
// requires a durable Host COMMIT acknowledgement for an active grant.
func (s *Service) committedOutcome(ctx context.Context, request *whalereinv1.PairingClaimRequest, tokenHash []byte) (*whalereinv1.PairingClaimResponse, error) {
	outcome, err := s.store.PairingOutcome(ctx, request.ClaimId, request.DeviceId)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, store.ErrNotFound
		}
		return nil, ErrInternal
	}
	if !bytes.Equal(outcome.TokenHash, tokenHash) || !bytes.Equal(outcome.FinishHash, claimDigest(request)) {
		return nil, ErrInvalidClaim
	}
	if !outcome.Active {
		return nil, ErrPairingCommittedUnavailable
	}
	if outcome.CommitBindingUnproven {
		return nil, ErrPairingCommittedUnconfirmed
	}
	// An old Host that predates Host-owned grant identities commits with an
	// empty GrantID; that is a supported durable outcome, not missing
	// confirmation. The Host acknowledgement and commit binding are the gates.
	if !outcome.HostConfirmed || len(outcome.DevicePublicKey) != identity.PublicKeySize || outcome.ProtocolVersion != request.ProtocolVersion {
		return nil, ErrPairingCommittedUnconfirmed
	}
	if err := s.policy.ApplyPairing(ctx, outcome.HostID, outcome.DeviceID); err != nil {
		return nil, ErrHostUnavailable
	}
	ed, pq := identity.Split(outcome.DevicePublicKey)
	return &whalereinv1.PairingClaimResponse{ClaimId: outcome.ClaimID, HostId: outcome.HostID, DeviceId: outcome.DeviceID,
		Phase: whalereinv1.PairingPhase_PAIRING_PHASE_FINISH, DevicePublicKey: ed, DevicePqPublicKey: pq,
		DeviceToken: request.DeviceToken, ProtocolVersion: outcome.ProtocolVersion,
		GrantId: outcome.GrantID, Status: statusCommitted}, nil
}

// hello keeps the Host reply and the observed generations together so FINISH
// can validate the same handshake and detect a revocation during the claim.
func (s *Service) hello(ctx context.Context, request *whalereinv1.PairingClaimRequest, token store.PairingToken, hashHex string, now time.Time, deviceGeneration, hostGeneration int64, scope *CloudScope) (*whalereinv1.PairingClaimResponse, error) {

	if !s.presence.IsHostOnline(ctx, token.HostID) {
		return nil, ErrHostOffline
	}
	claim := &whalereinv1.PairingClaim{
		ClaimId:          request.GetClaimId(),
		TokenHash:        hashHex,
		Phase:            whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
		HandshakeMessage: request.GetHandshakeMessage(),
		DeviceId:         request.GetDeviceId(),
		ExpiresAtUnixMs:  token.ExpiresAt.UnixMilli(),
	}
	if scope != nil {
		claim.DevicePublicKey, claim.DevicePqPublicKey = identity.Split(scope.DeviceKey)
	}
	result, err := s.forward(ctx, token.HostID, whalereinv1.RequestKind_REQUEST_KIND_PAIRING_CLAIM, claim, now)
	if err != nil {
		s.recordProofFailure(ctx, token.TokenHash, now, err)
		return nil, err
	}
	claimResult, err := decodePairingResult(result)
	if err != nil || len(claimResult.GetHandshakeMessage()) == 0 || !scope.matchesHost(identity.PublicKey(claimResult.GetHostPublicKey(), claimResult.GetHostPqPublicKey())) {
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}
	observedAt := s.now()
	if !observedAt.Before(token.ExpiresAt) {
		return nil, ErrTokenExpired
	}
	if !observedAt.Before(now.Add(s.cfg.ClaimTTL)) {
		return nil, ErrClaimRequired
	}

	// Require verified capability after HELLO and before creating a grant.
	if !s.transport.SupportsPairing(token.HostID) {
		return nil, ErrProtocolVersion
	}

	s.logger.Info("pairing hello relayed",
		"host", s.masker.Host(token.HostID), "device", s.masker.Device(request.GetDeviceId()))
	reply := &whalereinv1.PairingClaimResponse{
		ClaimId:          request.GetClaimId(),
		HostId:           token.HostID,
		Phase:            whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
		HandshakeMessage: claimResult.GetHandshakeMessage(),
		HostPublicKey:    claimResult.GetHostPublicKey(),
		HostPqPublicKey:  claimResult.GetHostPqPublicKey(),
		HostFingerprint:  identity.Fingerprint(identity.PublicKey(claimResult.GetHostPublicKey(), claimResult.GetHostPqPublicKey())),
		DeviceId:         request.GetDeviceId(),
		ExpiresAtUnixMs:  token.ExpiresAt.UnixMilli(),
		ProtocolVersion:  request.GetProtocolVersion(),
	}
	encoded, err := proto.Marshal(reply)
	if err != nil {
		return nil, ErrInternal
	}
	digest := sha256.Sum256(request.HandshakeMessage)
	operation := store.PairingOperation{ClaimID: request.ClaimId, TokenHash: token.TokenHash,
		HostID: token.HostID, DeviceID: request.DeviceId, DeviceGeneration: deviceGeneration,
		HostGeneration: hostGeneration, HelloHash: digest[:], HelloResponse: encoded, ExpiresAt: now.Add(s.cfg.ClaimTTL)}
	if scope != nil {
		operation.CloudSessionID = scope.SessionID
		operation.CloudWorkspaceID = scope.WorkspaceID
	}
	if err := s.store.SavePairingOperation(ctx, operation); err != nil {
		if errors.Is(err, store.ErrPairingFenced) {
			return nil, ErrPairingFenced
		}
		if errors.Is(err, store.ErrPairingInvitationExpired) {
			return nil, ErrTokenExpired
		}
		if errors.Is(err, store.ErrPairingIntentExpired) {
			return nil, ErrClaimRequired
		}
		return nil, ErrInternal
	}
	return proto.Clone(reply).(*whalereinv1.PairingClaimResponse), nil

}

// finish binds the authenticated device to the recorded HELLO. Standalone
// pairing can return a pending status while the owner decides, so callers
// must keep the same FINISH payload for polling and retry.
func (s *Service) finish(ctx context.Context, request *whalereinv1.PairingClaimRequest, token store.PairingToken, operationState store.PairingOperation, now time.Time, scope *CloudScope, polling bool) (*whalereinv1.PairingClaimResponse, error) {
	var helloReply whalereinv1.PairingClaimResponse
	if proto.Unmarshal(operationState.HelloResponse, &helloReply) != nil {
		return nil, ErrInternal
	}
	hashHex := pairingPrologueHash(token.TokenHash)
	approvalRequired := scope == nil
	phase := whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	expiresAt := token.ExpiresAt
	var approvals approvalStore
	var seenStatus whalereinv1.PairingClaimStatus
	if approvalRequired {
		var ok bool
		approvals, ok = s.store.(approvalStore)
		if !ok {
			return nil, ErrInternal
		}
		if operationState.ExpiresAt.Before(expiresAt) {
			expiresAt = operationState.ExpiresAt
		}
		pendingHash, status, err := approvals.PairingApproval(ctx, request.ClaimId)
		switch {
		case err == nil:
			if !bytes.Equal(pendingHash, claimDigest(request)) {
				return nil, ErrInvalidClaim
			}
			if status == statusRejected || status == statusExpired {
				return pairingStatus(request, token.HostID, expiresAt, status), nil
			}
			seenStatus = status
			phase = whalereinv1.PairingPhase_PAIRING_PHASE_STATUS
		case !errors.Is(err, store.ErrNotFound):
			return nil, ErrInternal
		case polling:
			return nil, ErrClaimRequired
		}
	}
	if !s.presence.IsHostOnline(ctx, token.HostID) {
		if seenStatus != 0 {
			return pairingStatus(request, token.HostID, expiresAt, seenStatus), nil
		}
		return nil, ErrHostOffline
	}

	claim := &whalereinv1.PairingClaim{
		ClaimId:          request.GetClaimId(),
		TokenHash:        hashHex,
		Phase:            phase,
		HandshakeMessage: request.GetHandshakeMessage(),
		DeviceId:         request.GetDeviceId(),
		ExpiresAtUnixMs:  expiresAt.UnixMilli(),
	}
	authHash := sha256.Sum256([]byte(request.DeviceToken))
	claim.DeviceAuthHash = authHash[:]
	if scope != nil {
		claim.DevicePublicKey, claim.DevicePqPublicKey = identity.Split(scope.DeviceKey)
	}
	result, err := s.forward(ctx, token.HostID, whalereinv1.RequestKind_REQUEST_KIND_PAIRING_CLAIM, claim, now)
	if err != nil {
		if seenStatus != 0 && errors.Is(err, ErrHostUnavailable) {
			return pairingStatus(request, token.HostID, expiresAt, seenStatus), nil
		}
		s.recordProofFailure(ctx, token.TokenHash, now, err)
		return nil, err
	}
	claimResult, err := decodePairingResult(result)
	if err != nil {
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}
	if claimResult.GetDeviceId() != "" && claimResult.GetDeviceId() != request.GetDeviceId() {
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}
	if approvalRequired {
		status := claimResult.GetStatus()
		switch status {
		case statusPending, statusRejected, statusExpired, statusApproved:
			if err := approvals.SavePairingApproval(ctx, request.ClaimId, claimDigest(request), status); err != nil {
				return nil, ErrInternal
			}
		default:
			return nil, ErrHostRejected
		}
		if status != statusApproved {
			return pairingStatus(request, token.HostID, expiresAt, status), nil
		}
		if claimResult.GetGrantId() == "" || !validHostGrantID(claimResult.GetGrantId()) {
			return nil, ErrHostRejected
		}
	}
	deviceKey := identity.PublicKey(claimResult.GetDevicePublicKey(), claimResult.GetDevicePqPublicKey())
	if deviceKey == nil || !scope.matchesDevice(deviceKey) || !scope.matchesHost(identity.PublicKey(claimResult.GetHostPublicKey(), claimResult.GetHostPqPublicKey())) {
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}

	if !bytes.Equal(claimResult.DeviceAuthHash, authHash[:]) {
		// The Host answered with a different credential hash: a proof failure,
		// not an availability problem, so it consumes the failure budget.
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}
	deviceToken := request.DeviceToken
	fingerprintText := identity.Fingerprint(deviceKey)

	authorize := &whalereinv1.PairingClaim{
		ClaimId:           request.GetClaimId(),
		TokenHash:         hashHex,
		Phase:             whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE,
		DeviceId:          request.GetDeviceId(),
		DevicePublicKey:   claimResult.GetDevicePublicKey(),
		DevicePqPublicKey: claimResult.GetDevicePqPublicKey(),
		ExpiresAtUnixMs:   now.Add(s.cfg.ClaimTTL).UnixMilli(),
	}
	if approvalRequired {
		authorize.DeviceAuthHash = authHash[:]
		authorize.ExpiresAtUnixMs = expiresAt.UnixMilli()
	}
	authResult, err := s.forward(ctx, token.HostID, whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE, authorize, now)
	if err != nil {
		if approvalRequired && errors.Is(err, ErrHostUnavailable) {
			return pairingStatus(request, token.HostID, expiresAt, statusApproved), nil
		}
		s.recordProofFailure(ctx, token.TokenHash, now, err)
		return nil, err
	}
	authorized, err := decodePairingResult(authResult)
	if err != nil || !authorized.GetAuthorized() {
		s.recordFailure(ctx, token.TokenHash, now)
		return nil, ErrHostRejected
	}
	// FINISH and AUTHORIZE both cross a Host transport boundary. Their reply
	// cannot extend an invitation, operation, or staged COMMIT deadline.
	commitAt := s.now()
	if !commitAt.Before(token.ExpiresAt) {
		return nil, ErrTokenExpired
	}
	if !commitAt.Before(operationState.ExpiresAt) || commitAt.UnixMilli() >= authorize.ExpiresAtUnixMs {
		return nil, ErrClaimRequired
	}
	commit := proto.Clone(authorize).(*whalereinv1.PairingClaim)
	commit.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT
	commit.TokenHash = ""
	body, _ := proto.Marshal(commit)
	notice := &whalereinv1.HostRequest{RequestId: "pair-commit-" + hex.EncodeToString(sha256SumCommit(token.HostID, request.DeviceId, request.ClaimId)), HostId: token.HostID, DeviceId: request.DeviceId, Kind: whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE, Body: body, ExpiresAtUnixMs: authorize.ExpiresAtUnixMs, ProtocolVersion: s.cfg.ProtocolVersion, TraceId: diagnostics.TraceID(ctx)}
	// This operation receipt is written before the Host COMMIT, so it cannot
	// name the grant yet. The committed Host grant ID is persisted with the
	// durable outcome at confirmation (pairing_outcomes.grant_id) and returned
	// by committedOutcome, which is the retry/lost-response path.
	durableResponse := &whalereinv1.PairingClaimResponse{ClaimId: request.ClaimId, HostId: token.HostID,
		Phase: whalereinv1.PairingPhase_PAIRING_PHASE_FINISH, DeviceId: request.DeviceId,
		DevicePublicKey: claimResult.DevicePublicKey, DevicePqPublicKey: claimResult.DevicePqPublicKey, ExpiresAtUnixMs: token.ExpiresAt.UnixMilli(), ProtocolVersion: request.ProtocolVersion}
	if approvalRequired {
		durableResponse.Status = statusApproved
		durableResponse.GrantId = claimResult.GetGrantId()
		durableResponse.ExpiresAtUnixMs = expiresAt.UnixMilli()
	}
	encodedResponse, _ := proto.Marshal(durableResponse)
	operation := &store.PairingOperation{ClaimID: request.ClaimId, FinishHash: claimDigest(request), FinishResponse: encodedResponse}
	if scope != nil {
		if !commitAt.Before(scope.ExpiresAt) {
			return nil, ErrTokenExpired
		}
		operation.CloudWorkspaceID = scope.WorkspaceID
		operation.CloudEnrollmentRevision = scope.Revision
		operation.CloudDeviceKeyGeneration = scope.KeyGeneration
		operation.CloudAuthorizationExpiry = scope.ExpiresAt
		operation.CloudSessionID = scope.SessionID
	}
	used, err := s.store.CommitPairing(ctx, token.TokenHash, token.HostID, request.GetDeviceId(), fingerprintText, authHash[:], commitAt, notice, operation)
	if err != nil {
		if errors.Is(err, store.ErrPairingFenced) {
			return nil, ErrPairingFenced
		}
		if errors.Is(err, store.ErrPairingInvitationExpired) {
			return nil, ErrTokenExpired
		}
		if errors.Is(err, store.ErrPairingIntentExpired) {
			return nil, ErrClaimRequired
		}
		// A durable commit failure is an Access storage problem. Consuming the
		// invitation budget here would lock a legitimate user out of an
		// invitation that never reached the proof step.
		return nil, fmt.Errorf("%w: commit pairing", ErrInternal)
	}
	if !used {
		if scope != nil {
			reply, err := s.committedOutcome(ctx, request, token.TokenHash)
			if errors.Is(err, store.ErrNotFound) {
				return nil, ErrPairingCommittedUnconfirmed
			}
			return reply, err
		}
		return nil, ErrTokenUsed
	}

	if helloReply.HostFingerprint != "" {
		if err := s.store.UpdateHostMetadata(ctx, token.HostID, helloReply.HostFingerprint, helloReply.ProtocolVersion, commitAt); err != nil {
			s.logger.Warn("host metadata update failed", "host", s.masker.Host(token.HostID), "error", err.Error())
		}
	}
	s.logger.Info("pairing grant committed",
		"host", s.masker.Host(token.HostID), "device", s.masker.Device(request.GetDeviceId()))
	response := &whalereinv1.PairingClaimResponse{
		ClaimId:           request.GetClaimId(),
		HostId:            token.HostID,
		Phase:             whalereinv1.PairingPhase_PAIRING_PHASE_FINISH,
		DeviceId:          request.GetDeviceId(),
		DevicePublicKey:   claimResult.GetDevicePublicKey(),
		DevicePqPublicKey: claimResult.GetDevicePqPublicKey(),
		DeviceToken:       deviceToken,
		ExpiresAtUnixMs:   durableResponse.ExpiresAtUnixMs,
		ProtocolVersion:   request.GetProtocolVersion(),
	}
	response.GrantId = durableResponse.GrantId
	response.Status = durableResponse.Status
	done := &completedClaim{response: response, commit: notice, cloud: scope != nil, managed: operation.CloudSessionID != ""}
	completed, err := s.completeClaim(ctx, done)
	if approvalRequired && errors.Is(err, ErrHostUnavailable) {
		return pairingStatus(request, token.HostID, expiresAt, statusApproved), nil
	}
	return completed, err

}

func sha256SumCommit(host, device, claim string) []byte {
	sum := sha256.Sum256([]byte(fmt.Sprintf("%d:%s%d:%s%d:%s", len(host), host, len(device), device, len(claim), claim)))
	return sum[:]
}

// completeClaim requires a matching Host acknowledgement before any policy
// refresh. The durable commit request and grant ID let a retry converge on
// the same pairing if the Host confirmed but the client lost the response.
func (s *Service) completeClaim(ctx context.Context, done *completedClaim) (*whalereinv1.PairingClaimResponse, error) {
	if !done.ready {
		var result *whalereinv1.HostResult
		publish := func() error {
			var err error
			result, err = s.transport.PublishAndAwait(ctx, done.response.HostId, done.commit, s.cfg.ClaimTimeout)
			return err
		}
		var err error
		if done.managed {
			err = publishManagedPairing(ctx, s.store, done.commit.RequestId, publish)
		} else {
			err = publish()
		}
		if err != nil {
			return nil, ErrHostUnavailable
		}
		if result.GetHostId() != done.response.HostId || result.GetDeviceId() != done.response.DeviceId || result.GetRequestId() != done.commit.RequestId {
			return nil, ErrHostRejected
		}
		if result.GetStatus() == whalereinv1.OnlineStatus_rejected && result.GetErrorCode() == whalereinv1.ErrorCode_unauthorized {
			return nil, ErrUnauthorized
		}
		committed, err := decodePairingResult(result)
		if err != nil || result.GetStatus() != whalereinv1.OnlineStatus_succeeded || !committed.Authorized || committed.DeviceId != done.response.DeviceId {
			return nil, ErrHostRejected
		}
		// The Host's COMMIT acknowledgement names the committed grant. Keep it
		// on the response returned to the Device and persist it with the
		// confirmation so a retry/lost-response path returns the same value.
		grantID := committed.GetGrantId()
		if !validHostGrantID(grantID) || (done.response.GrantId != "" && done.response.GrantId != grantID) {
			return nil, ErrHostRejected
		}
		done.response.GrantId = grantID
		done.ready = true
		s.logger.Info("pairing finished", "host", s.masker.Host(done.response.HostId), "device", s.masker.Device(done.response.DeviceId), "trace_id", diagnostics.TraceID(ctx))
	}
	confirmed, err := s.store.ConfirmPairingHost(ctx, done.response.ClaimId, done.response.HostId, done.response.DeviceId, done.commit.RequestId, done.response.GrantId, s.now())
	if err != nil {
		return nil, ErrHostUnavailable
	}
	if !confirmed {
		return nil, ErrPairingCommittedUnavailable
	}
	if done.cloud || done.response.Status == statusApproved {
		if err := s.policy.ApplyPairing(ctx, done.response.HostId, done.response.DeviceId); err != nil {
			return nil, ErrHostUnavailable
		}
	}
	if done.cloud && s.onCloudPairingCommitted != nil {
		s.onCloudPairingCommitted(ctx)
	}
	done.response.Status = statusCommitted
	return proto.Clone(done.response).(*whalereinv1.PairingClaimResponse), nil
}

func (s *Service) forward(ctx context.Context, hostID string, kind whalereinv1.RequestKind, claim *whalereinv1.PairingClaim, now time.Time) (*whalereinv1.HostResult, error) {
	body, err := proto.Marshal(claim)
	if err != nil {
		return nil, fmt.Errorf("%w: marshal claim", ErrInternal)
	}
	requestID, err := randomID(s.random)
	if err != nil {
		return nil, fmt.Errorf("%w: generate request id", ErrInternal)
	}
	req := &whalereinv1.HostRequest{
		RequestId:       requestID,
		TraceId:         diagnostics.TraceID(ctx),
		HostId:          hostID,
		DeviceId:        claim.GetDeviceId(),
		Kind:            kind,
		ExpiresAtUnixMs: now.Add(s.cfg.ClaimTimeout).UnixMilli(),
		ProtocolVersion: s.cfg.ProtocolVersion,
		Body:            body,
	}
	result, err := s.transport.PublishAndAwait(ctx, hostID, req, s.cfg.ClaimTimeout)
	if err != nil {
		return nil, ErrHostUnavailable
	}
	if result.GetStatus() != whalereinv1.OnlineStatus_succeeded {
		if result.GetStatus() == whalereinv1.OnlineStatus_rejected {
			if result.GetErrorCode() == whalereinv1.ErrorCode_pairing_fenced {
				return nil, ErrPairingFenced
			}
			return nil, ErrHostRejected
		}
		return nil, ErrHostUnavailable
	}
	return result, nil
}

func decodePairingResult(result *whalereinv1.HostResult) (*whalereinv1.PairingClaimResult, error) {
	if result == nil {
		return nil, errors.New("empty result")
	}
	var claimResult whalereinv1.PairingClaimResult
	if err := proto.Unmarshal(result.GetResultBody(), &claimResult); err != nil {
		return nil, err
	}
	return &claimResult, nil
}

// recordProofFailure consumes one unit of the invitation failure budget only
// for a Host proof or authentication rejection. A host that is offline, slow,
// or unreachable is an availability problem: it must not lock the invitation
// for a legitimate user who retries when the host returns.
func (s *Service) recordProofFailure(ctx context.Context, tokenHash []byte, now time.Time, err error) {
	if errors.Is(err, ErrHostRejected) {
		s.recordFailure(ctx, tokenHash, now)
	}
}

func (s *Service) recordFailure(ctx context.Context, tokenHash []byte, now time.Time) {
	if _, err := s.store.IncrementPairingFailure(ctx, tokenHash, now); err != nil {
		s.logger.Warn("pairing failure count update failed", "error", err.Error())
	}
}

func claimDigest(request *whalereinv1.PairingClaimRequest) []byte {
	encoded, _ := proto.MarshalOptions{Deterministic: true}.Marshal(request)
	hash := sha256.Sum256(encoded)
	return hash[:]
}

// publishManagedPairing routes a managed pairing claim through the evidence
// fence. Pairing commits are durably recorded in pairing_evidence, not in the
// requests table, so a store that only implements the command fence must fail
// closed instead of silently publishing without a session check.
func publishManagedPairing(ctx context.Context, store any, requestID string, publish func() error) error {
	evidence, ok := store.(interface {
		PublishDuringPairingEvidence(context.Context, string, func() error) error
	})
	if !ok {
		return ErrInternal
	}
	return evidence.PublishDuringPairingEvidence(ctx, requestID, publish)
}
