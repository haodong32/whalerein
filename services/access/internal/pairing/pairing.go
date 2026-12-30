// Package pairing owns one-time invitations and first registration.
//
// HELLO and FINISH exchange opaque Noise messages with the Host. SQLite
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
	"strconv"
	"strings"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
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

// Store persists the claim and activation receipts across retries and restarts.
// Implementations must bind a commit to the same host and device, and check the
// revocation generations recorded at HELLO so revocation can fence an in-flight claim.
type Store interface {
	PairingGenerations(ctx context.Context, tokenHash []byte, deviceID string) (int64, int64, error)
	SavePairingOperation(ctx context.Context, op store.PairingOperation) error
	PairingOperation(ctx context.Context, claimID string) (store.PairingOperation, error)
	PairingFenced(ctx context.Context, claimID, hostID, deviceID string) (bool, error)
	PairingOutcome(ctx context.Context, claimID, deviceID string) (store.PairingOutcome, error)
	ConfirmPairingHost(ctx context.Context, claimID, hostID, deviceID, requestID, grantID string, at time.Time) (bool, error)
	PairingEvidence(ctx context.Context, requestID string) (store.PairingEvidence, error)
	GetHost(ctx context.Context, hostID string) (store.Host, error)
	HostDirectory(ctx context.Context, hostID string, tokenHash []byte, now time.Time) (store.HostDirectory, error)
	CreatePairingToken(ctx context.Context, tokenHash []byte, hostID string, expiresAt time.Time, at time.Time) error
	UpsertPairingToken(ctx context.Context, tokenHash []byte, hostID string, expiresAt time.Time, at time.Time) error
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

// Presence is WebSocket-derived host connectivity.
type Presence interface {
	IsHostOnline(ctx context.Context, hostID string) bool
}

// Config holds invitation and claim tunables.
type Config struct {
	PublicURL       string
	WSURL           string
	InvitationTTL   time.Duration
	ClaimTimeout    time.Duration
	ClaimTTL        time.Duration
	MaxFailures     int
	ProtocolVersion uint32
}

// PolicySink applies a confirmed pairing to Access admission and WebSocket policy.
type PolicySink interface {
	ApplyPairing(ctx context.Context, hostID, deviceID string) error
}

// Dependencies wires the pairing service.
type Dependencies struct {
	Store                   Store
	Policy                  PolicySink
	Transport               Transport
	Presence                Presence
	Config                  Config
	Metrics                 *diagnostics.Metrics
	Masker                  *diagnostics.Masker
	Logger                  *slog.Logger
	Now                     func() time.Time
	Random                  io.Reader
	OnCloudPairingCommitted func(context.Context)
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

func validHostGrantID(value string) bool {
	return value == "" || identifier.ValidGrantID(value)
}

type Service struct {
	store                   Store
	policy                  PolicySink
	transport               Transport
	presence                Presence
	cfg                     Config
	metrics                 *diagnostics.Metrics
	masker                  *diagnostics.Masker
	logger                  *slog.Logger
	now                     func() time.Time
	random                  io.Reader
	onCloudPairingCommitted func(context.Context)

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
		store:                   deps.Store,
		policy:                  deps.Policy,
		transport:               deps.Transport,
		presence:                deps.Presence,
		cfg:                     deps.Config,
		metrics:                 deps.Metrics,
		masker:                  deps.Masker,
		logger:                  deps.Logger,
		now:                     deps.Now,
		random:                  deps.Random,
		onCloudPairingCommitted: deps.OnCloudPairingCommitted,
		locks:                   make(map[string]*tokenLock),
	}, nil
}

// advertisedURL removes URL userinfo from a client-visible endpoint. Config
// validation rejects credentials in public_url and relay.public_url, but this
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
	// A Host id embedded in channels and the Host bearer credential must be
	// routable; refuse anything outside the shared routing alphabet here too,
	// so direct callers cannot create an invitation the Host can never claim.
	if !identifier.ValidHostID(hostID) {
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
	if s.cfg.WSURL != "" {
		uri += "&ws=" + url.QueryEscape(advertisedURL(s.cfg.WSURL))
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
	if (scope == nil && request.GetToken() == "") || len(request.Token) > 4096 ||
		request.GetClaimId() == "" || len(request.ClaimId) > 128 ||
		!identifier.ValidDeviceID(request.GetDeviceId()) || len(request.HandshakeMessage) > 64*1024 {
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
	if len(request.GetHandshakeMessage()) == 0 {
		return nil, fmt.Errorf("%w: handshake_message is required", ErrInvalidClaim)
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
		// Every Cloud attempt verifies its own current authorization, so the
		// synthetic pairing-token window follows the latest verified one. The
		// standalone invitation path never refreshes its expiry on retry.
		if err := s.prepareCloudClaim(ctx, scope, hash, now); err != nil {
			return nil, err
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
			evidence, err := s.store.PairingEvidence(ctx, op.CommitRequestID)
			if err != nil {
				if errors.Is(err, store.ErrNotFound) {
					return nil, ErrPairingCommittedUnconfirmed
				}
				return nil, ErrInternal
			}
			if len(evidence.Notice) == 0 || !now.Before(evidence.ExpiresAt) {
				return nil, ErrPairingCommittedUnconfirmed
			}
			var storedCommit whalereinv1.PairingClaimResult
			ready := evidence.Status == whalereinv1.OnlineStatus_succeeded && proto.Unmarshal(evidence.Result, &storedCommit) == nil && storedCommit.Authorized && storedCommit.DeviceId == request.DeviceId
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
				RequestId: evidence.RequestID, HostId: evidence.HostID, DeviceId: evidence.DeviceID, Kind: whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE,
				ProtocolVersion: evidence.Protocol, Body: evidence.Notice, ExpiresAtUnixMs: evidence.ExpiresAt.UnixMilli()}}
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
			proof := sha256.Sum256(request.HandshakeMessage)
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

type tokenLock struct {
	gate chan struct{}
	refs int
}

// lockToken serializes attempts for one invitation while the caller waits for
// the Host. The returned release must be deferred after a successful acquire.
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
