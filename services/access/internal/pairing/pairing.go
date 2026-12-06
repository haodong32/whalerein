// Package pairing owns one-time invitations and first registration.
//
// HELLO and FINISH exchange opaque Noise messages with the Host. PostgreSQL
// owns their operation receipts; only transport correlation is transient. FINISH
// binds a client-generated credential hash to the verified device key. Grant,
// receipt and activation work commit together without storing plaintext tokens.
package pairing

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/url"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// Stable pairing failures.
var (
	ErrUnauthorized                = errors.New("invalid pairing token")
	ErrTokenUsed                   = errors.New("pairing token already used")
	ErrTokenExpired                = errors.New("pairing token expired")
	ErrFailureBudget               = errors.New("pairing token failure budget exhausted")
	ErrHostOffline                 = errors.New("host offline")
	ErrHostRejected                = errors.New("host rejected pairing")
	ErrHostUnavailable             = errors.New("host unavailable")
	ErrClaimRequired               = errors.New("pairing HELLO is required before FINISH")
	ErrInvalidClaim                = errors.New("invalid pairing claim")
	ErrPairingFenced               = errors.New("pairing intent invalidated")
	ErrPairingCommittedUnavailable = errors.New("committed pairing is no longer available")
	ErrPairingCommittedUnconfirmed = errors.New("pairing committed but Host confirmation is unknown")
	ErrProtocolVersion             = errors.New("protocol version incompatible")
	ErrHostNotFound                = errors.New("host not found")
	ErrConflict                    = errors.New("pairing conflict")
	// ErrClaimBusy reports that another claim on the same invitation still holds
	// its in-process serialization past this caller's deadline. The caller may
	// retry; no Host transport failed and no durable state changed.
	ErrClaimBusy = errors.New("pairing claim is busy")
	ErrInternal  = errors.New("pairing internal error")
)

// Store is the pairing persistence boundary.
type Store interface {
	PairingGenerations(ctx context.Context, tokenHash []byte, deviceID string) (int64, int64, error)
	SavePairingOperation(ctx context.Context, op store.PairingOperation) error
	PairingOperation(ctx context.Context, claimID string) (store.PairingOperation, error)
	PairingFenced(ctx context.Context, claimID, hostID, deviceID string) (bool, error)
	PairingOutcome(ctx context.Context, claimID, deviceID string) (store.PairingOutcome, error)
	ConfirmPairingHost(ctx context.Context, claimID, hostID, deviceID, requestID, grantID string, at time.Time) (bool, error)
	GetRequest(ctx context.Context, requestID string) (store.Request, error)
	GetHost(ctx context.Context, hostID string) (store.Host, error)
	HostDirectory(ctx context.Context, hostID string, tokenHash []byte, now time.Time) (store.HostDirectory, error)
	CreatePairingToken(ctx context.Context, tokenHash []byte, hostID string, expiresAt time.Time, at time.Time) error
	PairingTokenByHash(ctx context.Context, tokenHash []byte) (store.PairingToken, error)
	IncrementPairingFailure(ctx context.Context, tokenHash []byte, at time.Time) (int, error)
	CommitPairing(ctx context.Context, tokenHash []byte, hostID, deviceID, fingerprint string, authHash []byte, at time.Time, notice *whalereinv1.HostRequest, operation *store.PairingOperation) (bool, error)
	UpdateHostMetadata(ctx context.Context, hostID, fingerprint string, protocolVersion uint32, at time.Time) error
}

// Transport relays transient HostRequests and waits for the matching result.
type Transport interface {
	SupportsPairing(hostID string) bool
	PublishAndAwait(ctx context.Context, hostID string, req *whalereinv1.HostRequest, timeout time.Duration) (*whalereinv1.HostResult, error)
}

// Presence is broker-derived host connectivity.
type Presence interface {
	IsHostOnline(ctx context.Context, hostID string) bool
}

// Config holds invitation and claim tunables.
type Config struct {
	PublicURL       string
	MQTTURL         string
	InvitationTTL   time.Duration
	ClaimTimeout    time.Duration
	ClaimTTL        time.Duration
	MaxFailures     int
	ProtocolVersion uint32
}

// PolicySink applies a confirmed pairing to Access admission and broker policy.
type PolicySink interface {
	ApplyPairing(ctx context.Context, hostID, deviceID string) error
}

// Dependencies wires the pairing service.
type Dependencies struct {
	Store     Store
	Policy    PolicySink
	Transport Transport
	Presence  Presence
	Config    Config
	Metrics   *diagnostics.Metrics
	Masker    *diagnostics.Masker
	Logger    *slog.Logger
	Now       func() time.Time
	Random    io.Reader
}

const (
	statusPending   = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_PENDING_APPROVAL
	statusApproved  = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_APPROVED_PENDING_COMMIT
	statusCommitted = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_COMMITTED
	statusRejected  = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_REJECTED
	statusExpired   = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_EXPIRED
)

type approvalStore interface {
	PairingApproval(context.Context, string) ([]byte, whalereinv1.PairingClaimStatus, error)
	SavePairingApproval(context.Context, string, []byte, whalereinv1.PairingClaimStatus) error
}

func (s *Service) poll(ctx context.Context, request *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error) {
	finish := proto.Clone(request).(*whalereinv1.PairingClaimRequest)
	finish.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_FINISH
	response, err := s.claim(ctx, finish, nil, true)
	if err != nil {
		return nil, err
	}
	response.Phase = request.Phase
	return response, nil
}

func pairingStatus(request *whalereinv1.PairingClaimRequest, hostID string, expiresAt time.Time, status whalereinv1.PairingClaimStatus) *whalereinv1.PairingClaimResponse {
	return &whalereinv1.PairingClaimResponse{
		ClaimId: request.ClaimId, DeviceId: request.DeviceId, HostId: hostID,
		Phase: request.Phase, ProtocolVersion: request.ProtocolVersion,
		ExpiresAtUnixMs: expiresAt.UnixMilli(), Status: status,
	}
}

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
var hostGrantIDPattern = regexp.MustCompile(`^[A-Za-z0-9_.:-]{1,128}$`)

func validHostGrantID(value string) bool {
	return value == "" || hostGrantIDPattern.MatchString(value)
}

type Service struct {
	store     Store
	policy    PolicySink
	transport Transport
	presence  Presence
	cfg       Config
	metrics   *diagnostics.Metrics
	masker    *diagnostics.Masker
	logger    *slog.Logger
	now       func() time.Time
	random    io.Reader

	locksMu sync.Mutex
	locks   map[string]*tokenLock
}

// New constructs a pairing service.
func New(deps Dependencies) (*Service, error) {
	if deps.Store == nil {
		return nil, errors.New("pairing: store is required")
	}
	if deps.Policy == nil {
		return nil, errors.New("pairing: policy sink is required")
	}
	if deps.Transport == nil {
		return nil, errors.New("pairing: transport is required")
	}
	if deps.Presence == nil {
		return nil, errors.New("pairing: presence is required")
	}
	if deps.Now == nil {
		deps.Now = func() time.Time { return time.Now().UTC() }
	}
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	if deps.Masker == nil {
		deps.Masker = diagnostics.NewMasker()
	}
	if deps.Random == nil {
		deps.Random = rand.Reader
	}
	return &Service{
		store:     deps.Store,
		policy:    deps.Policy,
		transport: deps.Transport,
		presence:  deps.Presence,
		cfg:       deps.Config,
		metrics:   deps.Metrics,
		masker:    deps.Masker,
		logger:    deps.Logger,
		now:       deps.Now,
		random:    deps.Random,
		locks:     make(map[string]*tokenLock),
	}, nil
}

// advertisedURL removes URL userinfo from a client-visible endpoint. Config
// validation rejects credentials in public_url and broker.public_url, but this
// package accepts a caller-built Config, so strip defensively before the value
// is copied into a pairing URI that devices and operators can read.
func advertisedURL(raw string) string {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.User == nil {
		return raw
	}
	parsed.User = nil
	return parsed.String()
}

// HashInvitationToken returns the stored digest of a one-time invitation
// token. The pre-pair directory read and the pairing flow must hash the same
// way; both call this helper.
func HashInvitationToken(token string) []byte {
	digest := sha256.Sum256([]byte(token))
	return digest[:]
}

// CreateInvitation creates a one-time token bound to one host. The database
// stores only SHA-256(token).
func (s *Service) CreateInvitation(ctx context.Context, hostID string) (*whalereinv1.PairingInvitation, error) {
	if strings.TrimSpace(hostID) == "" {
		return nil, ErrInvalidClaim
	}
	if _, err := s.store.GetHost(ctx, hostID); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrHostNotFound
		}
		return nil, fmt.Errorf("lookup host: %w", mapStoreError(err))
	}
	raw := make([]byte, 32)
	if _, err := io.ReadFull(s.random, raw); err != nil {
		return nil, fmt.Errorf("generate pairing token: %w", err)
	}
	token := base64.RawURLEncoding.EncodeToString(raw)
	hash := HashInvitationToken(token)
	now := s.now()
	expires := now.Add(s.cfg.InvitationTTL)
	if err := s.store.CreatePairingToken(ctx, hash, hostID, expires, now); err != nil {
		return nil, fmt.Errorf("create pairing token: %w", mapStoreError(err))
	}
	uri := fmt.Sprintf("whalerein://pair?v=1&access=%s",
		url.QueryEscape(strings.TrimRight(advertisedURL(s.cfg.PublicURL), "/")))
	if s.cfg.MQTTURL != "" {
		uri += "&mqtt=" + url.QueryEscape(advertisedURL(s.cfg.MQTTURL))
	}
	uri += "&host=" + url.QueryEscape(hostID) + "&token=" + url.QueryEscape(token)
	// `exp` is the cross-component invitation expiry contract: Unix seconds,
	// not milliseconds. Mobile clients reject a stale link locally before any
	// network request, so this field must match PairingInvitation.expires_at.
	uri += "&exp=" + strconv.FormatInt(expires.Unix(), 10)
	s.logger.Info("pairing invitation created",
		"host", s.masker.Host(hostID), "expires_at", expires.Format(time.RFC3339))
	return &whalereinv1.PairingInvitation{
		Token:           token,
		HostId:          hostID,
		ExpiresAtUnixMs: expires.UnixMilli(),
		PairingUri:      uri,
	}, nil
}

// Claim runs one public pairing step. The token is revalidated before every
// step and any failure consumes one unit of the token's failure budget.
func (s *Service) Claim(ctx context.Context, request *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error) {
	if request.GetPhase() == whalereinv1.PairingPhase_PAIRING_PHASE_STATUS {
		reply, err := s.poll(ctx, request)
		return reply, mapStoreError(err)
	}
	reply, err := s.claim(ctx, request, nil, false)
	return reply, mapStoreError(err)
}

func mapStoreError(err error) error {
	switch {
	case errors.Is(err, store.ErrNotFound):
		return errors.Join(ErrHostNotFound, err)
	case errors.Is(err, store.ErrConflict):
		return errors.Join(ErrConflict, err)
	default:
		return err
	}
}

func (s *Service) claim(ctx context.Context, request *whalereinv1.PairingClaimRequest, scope *CloudScope, polling bool) (*whalereinv1.PairingClaimResponse, error) {
	if request == nil {
		return nil, ErrInvalidClaim
	}
	if (scope == nil && request.GetToken() == "") || len(request.Token) > 4096 || request.GetClaimId() == "" || len(request.ClaimId) > 128 || request.GetDeviceId() == "" || len(request.DeviceId) > 128 || len(request.NoiseMessage) > 64*1024 {
		return nil, ErrInvalidClaim
	}
	if request.GetProtocolVersion() != s.cfg.ProtocolVersion {
		return nil, ErrProtocolVersion
	}
	if request.Phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH {
		raw, err := base64.RawURLEncoding.DecodeString(request.DeviceToken)
		if err != nil || len(raw) != 32 {
			return nil, ErrInvalidClaim
		}
	}
	phase := request.GetPhase()
	if phase != whalereinv1.PairingPhase_PAIRING_PHASE_HELLO && phase != whalereinv1.PairingPhase_PAIRING_PHASE_FINISH {
		return nil, fmt.Errorf("%w: phase is not accepted over HTTP", ErrInvalidClaim)
	}
	if len(request.GetNoiseMessage()) == 0 {
		return nil, fmt.Errorf("%w: noise_message is required", ErrInvalidClaim)
	}
	if phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH && !request.GetConfirmed() {
		return nil, fmt.Errorf("%w: fingerprint confirmation is required", ErrInvalidClaim)
	}

	hash := HashInvitationToken(request.GetToken())
	if scope != nil {
		hash = scope.tokenHash()
	}
	if scope != nil {
		now := s.now()
		if !now.Before(scope.ExpiresAt) {
			return nil, ErrTokenExpired
		}
		if phase == whalereinv1.PairingPhase_PAIRING_PHASE_HELLO {
			if err := s.prepareCloudClaim(ctx, scope, hash, now); err != nil {
				return nil, err
			}
		}
	}
	var deviceGeneration, hostGeneration int64
	if phase == whalereinv1.PairingPhase_PAIRING_PHASE_HELLO {
		var err error
		deviceGeneration, hostGeneration, err = s.store.PairingGenerations(ctx, hash, request.DeviceId)
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrUnauthorized
		}
		if err != nil {
			return nil, ErrInternal
		}
	}

	// Capture the revocation generations before waiting for another claim.
	waitCtx, cancelWait := context.WithTimeout(ctx, s.cfg.ClaimTimeout)
	unlock, lockErr := s.lockToken(waitCtx, hex.EncodeToString(hash))
	cancelWait()
	if lockErr != nil {
		if ctx.Err() != nil {
			return nil, lockErr
		}
		return nil, ErrClaimBusy
	}
	defer unlock()
	now := s.now()
	if scope != nil && !now.Before(scope.ExpiresAt) {
		return nil, ErrTokenExpired
	}

	op, opErr := s.store.PairingOperation(ctx, request.ClaimId)
	if opErr != nil && !errors.Is(opErr, store.ErrNotFound) {
		return nil, ErrInternal
	}
	if errors.Is(opErr, store.ErrNotFound) && phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH {
		recovered, outcomeErr := s.committedOutcome(ctx, request, hash[:])
		if outcomeErr == nil {
			return recovered, nil
		}
		if !errors.Is(outcomeErr, store.ErrNotFound) {
			return nil, outcomeErr
		}
	}
	if opErr == nil {
		if !bytes.Equal(op.TokenHash, hash) || op.DeviceID != request.DeviceId {
			if scope != nil {
				return nil, store.ErrOperationConflict
			}
			return nil, ErrClaimRequired
		}
		if phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH && len(op.FinishHash) == 0 {
			fenced, err := s.store.PairingFenced(ctx, op.ClaimID, op.HostID, op.DeviceID)
			if err != nil {
				return nil, ErrInternal
			}
			if fenced {
				return nil, ErrPairingFenced
			}
		}
		if !now.Before(op.ExpiresAt) {
			if polling && len(op.FinishHash) == 0 {
				if approvals, ok := s.store.(approvalStore); ok {
					digest, _, err := approvals.PairingApproval(ctx, op.ClaimID)
					if err == nil && bytes.Equal(digest, claimDigest(request)) {
						return pairingStatus(request, op.HostID, op.ExpiresAt, statusExpired), nil
					}
				}
			}
			if phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH && len(op.FinishHash) > 0 {
				recovered, outcomeErr := s.committedOutcome(ctx, request, hash[:])
				if outcomeErr == nil {
					return recovered, nil
				}
				if !errors.Is(outcomeErr, store.ErrNotFound) {
					return nil, outcomeErr
				}
			}
			return nil, ErrClaimRequired
		}
		if phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH && len(op.FinishHash) > 0 {
			digest := claimDigest(request)
			if !bytes.Equal(op.FinishHash, digest) {
				return nil, ErrInvalidClaim
			}
			if !op.Active {
				return nil, ErrPairingCommittedUnavailable
			}
			// Never forward a legacy outbox until its persisted COMMIT binding
			// is proven. A Host may acknowledge AUTHORIZE without activation.
			outcome, outcomeErr := s.store.PairingOutcome(ctx, request.ClaimId, request.DeviceId)
			if errors.Is(outcomeErr, store.ErrNotFound) {
				return nil, ErrPairingCommittedUnconfirmed
			}
			if outcomeErr != nil {
				return nil, ErrInternal
			}
			if !bytes.Equal(outcome.TokenHash, hash[:]) || !bytes.Equal(outcome.FinishHash, digest) {
				return nil, ErrInvalidClaim
			}
			if !outcome.Active {
				return nil, ErrPairingCommittedUnavailable
			}
			if outcome.CommitBindingUnproven {
				return nil, ErrPairingCommittedUnconfirmed
			}
			if outcome.HostConfirmed {
				recovered, recoverErr := s.committedOutcome(ctx, request, hash[:])
				if recoverErr != nil {
					return nil, recoverErr
				}
				// The retained FINISH response carries the original invitation
				// expiry. Reuse it only when its identity matches the proof.
				var retained whalereinv1.PairingClaimResponse
				if proto.Unmarshal(op.FinishResponse, &retained) == nil && retained.DeviceToken == "" &&
					retained.ClaimId == recovered.ClaimId && retained.HostId == recovered.HostId && retained.DeviceId == recovered.DeviceId &&
					retained.Phase == whalereinv1.PairingPhase_PAIRING_PHASE_FINISH && retained.ProtocolVersion == recovered.ProtocolVersion &&
					bytes.Equal(retained.DevicePublicKey, recovered.DevicePublicKey) && bytes.Equal(retained.DevicePqPublicKey, recovered.DevicePqPublicKey) {
					recovered.ExpiresAtUnixMs = retained.ExpiresAtUnixMs
				}
				return recovered, nil
			}
			var response whalereinv1.PairingClaimResponse
			if proto.Unmarshal(op.FinishResponse, &response) != nil {
				return nil, ErrInternal
			}
			notice, err := s.store.GetRequest(ctx, op.CommitRequestID)
			if err != nil {
				if errors.Is(err, store.ErrNotFound) {
					return nil, ErrPairingCommittedUnconfirmed
				}
				return nil, ErrInternal
			}
			if len(notice.RequestBody) == 0 || !now.Before(notice.ExpiresAt) {
				return nil, ErrPairingCommittedUnconfirmed
			}
			var storedCommit whalereinv1.PairingClaimResult
			ready := notice.Status == whalereinv1.OnlineStatus_succeeded && proto.Unmarshal(notice.ResultBody, &storedCommit) == nil && storedCommit.Authorized && storedCommit.DeviceId == request.DeviceId
			if ready {
				grantID := storedCommit.GetGrantId()
				if !validHostGrantID(grantID) {
					return nil, ErrHostRejected
				}
				if response.GrantId != "" && response.GrantId != grantID {
					return nil, ErrHostRejected
				}
				response.GrantId = grantID
			}
			done := &completedClaim{ready: ready, cloud: scope != nil, managed: scope != nil && scope.SessionID != "", response: &response, commit: &whalereinv1.HostRequest{
				RequestId: notice.RequestID, HostId: notice.HostID, DeviceId: notice.DeviceID, Kind: notice.Kind,
				ProtocolVersion: notice.ProtocolVersion, Body: notice.RequestBody, ExpiresAtUnixMs: notice.ExpiresAt.UnixMilli()}}
			response.DeviceToken = request.DeviceToken
			completed, err := s.completeClaim(ctx, done)
			if response.Status == statusApproved && errors.Is(err, ErrHostUnavailable) {
				return pairingStatus(request, op.HostID, op.ExpiresAt, statusApproved), nil
			}
			return completed, err
		}
	}

	token, err := s.store.PairingTokenByHash(ctx, hash[:])
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrUnauthorized
		}
		return nil, fmt.Errorf("lookup pairing token: %w", err)
	}
	if token.UsedAt != nil {
		return nil, ErrTokenUsed
	}
	if !now.Before(token.ExpiresAt) {
		return nil, ErrTokenExpired
	}
	if s.cfg.MaxFailures > 0 && token.FailureCount >= s.cfg.MaxFailures {
		return nil, ErrFailureBudget
	}

	if phase == whalereinv1.PairingPhase_PAIRING_PHASE_HELLO {
		if opErr == nil {
			proof := sha256.Sum256(request.NoiseMessage)
			if !bytes.Equal(proof[:], op.HelloHash) {
				return nil, ErrInvalidClaim
			}
			var reply whalereinv1.PairingClaimResponse
			if proto.Unmarshal(op.HelloResponse, &reply) != nil {
				return nil, ErrInternal
			}
			return &reply, nil
		}
		return s.hello(ctx, request, token, pairingPrologueHash(hash), now, deviceGeneration, hostGeneration, scope)
	}
	if opErr != nil {
		return nil, ErrClaimRequired
	}
	return s.finish(ctx, request, token, op, now, scope, polling)
}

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
	if !outcome.HostConfirmed || len(outcome.DevicePublicKey) != identity.PublicKeySize || outcome.GrantID == "" || outcome.ProtocolVersion != request.ProtocolVersion {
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

func (s *Service) hello(ctx context.Context, request *whalereinv1.PairingClaimRequest, token store.PairingToken, hashHex string, now time.Time, deviceGeneration, hostGeneration int64, scope *CloudScope) (*whalereinv1.PairingClaimResponse, error) {

	if !s.presence.IsHostOnline(ctx, token.HostID) {
		return nil, ErrHostOffline
	}
	claim := &whalereinv1.PairingClaim{
		ClaimId:         request.GetClaimId(),
		TokenHash:       hashHex,
		Phase:           whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
		NoiseMessage:    request.GetNoiseMessage(),
		DeviceId:        request.GetDeviceId(),
		ExpiresAtUnixMs: token.ExpiresAt.UnixMilli(),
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
	if err != nil || len(claimResult.GetNoiseMessage()) == 0 || !scope.matchesHost(identity.PublicKey(claimResult.GetHostPublicKey(), claimResult.GetHostPqPublicKey())) {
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
		ClaimId:         request.GetClaimId(),
		HostId:          token.HostID,
		Phase:           whalereinv1.PairingPhase_PAIRING_PHASE_HELLO,
		NoiseMessage:    claimResult.GetNoiseMessage(),
		HostPublicKey:   claimResult.GetHostPublicKey(),
		HostPqPublicKey: claimResult.GetHostPqPublicKey(),
		HostFingerprint: identity.Fingerprint(identity.PublicKey(claimResult.GetHostPublicKey(), claimResult.GetHostPqPublicKey())),
		DeviceId:        request.GetDeviceId(),
		ExpiresAtUnixMs: token.ExpiresAt.UnixMilli(),
		ProtocolVersion: request.GetProtocolVersion(),
	}
	encoded, err := proto.Marshal(reply)
	if err != nil {
		return nil, ErrInternal
	}
	digest := sha256.Sum256(request.NoiseMessage)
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
		ClaimId:         request.GetClaimId(),
		TokenHash:       hashHex,
		Phase:           phase,
		NoiseMessage:    request.GetNoiseMessage(),
		DeviceId:        request.GetDeviceId(),
		ExpiresAtUnixMs: expiresAt.UnixMilli(),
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
			sessions, ok := s.store.(interface {
				PublishDuringDeviceSession(context.Context, string, func() error) error
			})
			if !ok {
				return nil, ErrInternal
			}
			err = sessions.PublishDuringDeviceSession(ctx, done.commit.RequestId, publish)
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

type tokenLock struct {
	gate chan struct{}
	refs int
}

func (s *Service) lockToken(ctx context.Context, hashHex string) (func(), error) {
	s.locksMu.Lock()
	entry := s.locks[hashHex]
	if entry == nil {
		entry = &tokenLock{gate: make(chan struct{}, 1)}
		entry.gate <- struct{}{}
		s.locks[hashHex] = entry
	}
	entry.refs++
	s.locksMu.Unlock()
	release := func() {
		s.locksMu.Lock()
		entry.refs--
		if entry.refs == 0 {
			delete(s.locks, hashHex)
		}
		s.locksMu.Unlock()
	}
	if err := ctx.Err(); err != nil {
		release()
		return nil, err
	}
	select {
	case <-ctx.Done():
		release()
		return nil, ctx.Err()
	case <-entry.gate:
		return func() { entry.gate <- struct{}{}; release() }, nil
	}
}

func randomID(reader io.Reader) (string, error) {
	raw := make([]byte, 18)
	if _, err := io.ReadFull(reader, raw); err != nil {
		return "", err
	}
	return base64.RawURLEncoding.EncodeToString(raw), nil
}
