// Package requests accepts HostRequest envelopes, keeps the single Access
// status copy and forwards encrypted bytes to the host over WebSocket.
//
// The package does not execute DSH business logic. It never parses an
// encrypted body and never creates a second in-memory copy of authorization or
// request state.
package requests

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"regexp"
	"strings"
	"sync/atomic"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Stable request failures.
var (
	ErrInvalidRequest  = errors.New("invalid request")
	ErrForbidden       = errors.New("forbidden")
	ErrNotFound        = errors.New("not found")
	ErrExpired         = errors.New("expired")
	ErrProtocolVersion = errors.New("protocol version incompatible")
	ErrDigestMismatch  = errors.New("payload digest mismatch")
	ErrConflict        = errors.New("conflict")
	ErrResultMismatch  = errors.New("host result mismatch")
	ErrInvalidResult   = errors.New("invalid host result")
	ErrUnavailable     = errors.New("unavailable")
	// ErrReleaseFenced denies ciphertext whose grant revision or retention no
	// longer authorizes release. Metadata-only kinds keep their recovery path.
	ErrReleaseFenced = errors.New("ciphertext release fenced")
	// ErrResultTooLarge rejects a host result before it is buffered or stored.
	ErrResultTooLarge = errors.New("host result exceeds request bound")
	// ErrRequestTooLarge rejects an admitted request whose forwarded envelope
	// (including Access-bound metadata) cannot fit the configured budget.
	ErrRequestTooLarge = errors.New("request exceeds forwarded transport budget")
)

// Store is the request persistence boundary.
type Store interface {
	CreateRequest(ctx context.Context, req store.Request) (store.CreateOutcome, error)
	GetRequest(ctx context.Context, requestID string) (store.Request, error)
	ReleaseRequest(ctx context.Context, scope store.ReleaseScope) (store.ReleaseOutcome, error)
	ClaimDueRequests(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.Request, error)
	ReleaseForwardClaim(ctx context.Context, requestID string, claimedUntil, now time.Time) error
	RequeueDuePublished(ctx context.Context, now time.Time, maxAttempts int) (int64, error)
	MarkPublished(ctx context.Context, requestID string, now time.Time, retryAfter time.Duration) error
	MarkPublishFailure(ctx context.Context, requestID string, now time.Time, retryAfter time.Duration, maxAttempts int) error
	ApplyHostResult(ctx context.Context, update store.HostResultUpdate) (bool, error)
	RenewClientLease(ctx context.Context, deviceID, requestID string, lease time.Duration) (bool, error)
	HeartbeatRequest(ctx context.Context, deviceID, sessionID, requestID string, lease time.Duration) (store.HeartbeatOutcome, error)
	ExpireClientLeases(ctx context.Context, limit int) ([]store.Request, error)
	ClaimNoticeIntents(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.Request, error)
	MarkNoticePublished(ctx context.Context, requestID string, status whalereinv1.OnlineStatus, updatedAt time.Time, now time.Time) (bool, error)
	MarkNoticeFailure(ctx context.Context, requestID string, now, nextAttempt time.Time) error
	NoticeStats(ctx context.Context) (store.NoticeBacklog, error)
	ClaimDuePairingEvidence(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.PairingEvidence, error)
	RetryPairingEvidence(ctx context.Context, requestID string, now, next time.Time) error
	PairingEvidence(ctx context.Context, requestID string) (store.PairingEvidence, error)
	ApplyPairingEvidenceResult(ctx context.Context, update store.PairingEvidenceResult) (bool, error)
	PublishDuringPairingEvidence(ctx context.Context, requestID string, publish func() error) error
}

// Transport publishes one HostRequest after the transaction commits and one
// packet-sized RequestStateNotice.
type Transport interface {
	PublishRequest(ctx context.Context, hostID string, request *whalereinv1.HostRequest) error
	PublishDeviceNotice(ctx context.Context, hostID, deviceID string, notice *whalereinv1.RequestStateNotice) error
}

// PayloadChecker answers whether an opaque reference is readable under the
// exact stored scope. It never returns ciphertext and never logs an object id.
type PayloadChecker interface {
	CheckPayload(ctx context.Context, reference *whalereinv1.PayloadReference, scope store.PayloadCheckScope) error
}

// Presence is WebSocket-derived host connectivity.
//
// Available reports whether a WebSocket presence source is wired at all. The
// in-process registry is available once the server is constructed, so in
// production a Host with no live connection is known to be offline (and WIRE
// makes a command lane `host_offline` terminal); Available is false only for a
// presence source that cannot report state, such as an unwired test double.
type proofSessionReader interface {
	DeviceSessionHasProof(context.Context, string) (bool, error)
}

type hostPresenceReader interface {
	HostPresence(hostID string) (online, known bool)
}

type singleRequestClaimer interface {
	ClaimRequest(ctx context.Context, requestID string, now time.Time, lease time.Duration) (store.Request, bool, error)
}

type Presence interface {
	IsHostOnline(ctx context.Context, hostID string) bool
	Available() bool
}

// Config holds forwarding and retention tunables.
type Config struct {
	SessionAuthorityRevision string
	ProtocolVersion          uint32
	MaxTTL                   time.Duration
	ForwardInterval          time.Duration
	Lease                    time.Duration
	RetryInterval            time.Duration
	MaxAttempts              int
	BatchSize                int
	// MaxResultBytes is the raw ciphertext cap Access retains for one result.
	// MaxDeliveryBytes is the current HTTP response body budget used to derive
	// the encoded result allowance on both admission and release.
	MaxResultBytes   int64
	MaxDeliveryBytes int64
	// EnvelopeBytes is the effective logical envelope budget for one forwarded
	// HostRequest, including Access-bound transport metadata.
	EnvelopeBytes int64
	// PayloadOwnerID is this node's configured reference owner. An empty value
	// accepts any non-empty owner carried by a reference.
	PayloadOwnerID string
	// Notice publication bounds. A pending intent is retried with capped
	// backoff until it is published or superseded.
	NoticeInterval time.Duration
	NoticeBatch    int
	NoticeLease    time.Duration
}

// GrantAuthority reads durable grant revisions. It is deliberately a store
// read, never the realtime admission cache, so a stamp cannot be refreshed
// from stale local state.
type GrantAuthority interface {
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
}

// Dependencies wires the request service.
type DeviceSessionStore interface {
	PublishDuringDeviceSession(context.Context, string, func() error) error
	SessionCancellationReason(context.Context, string) (bool, error)
}

type Dependencies struct {
	Sessions    DeviceSessionStore
	Store       Store
	Transport   Transport
	Presence    Presence
	Grants      GrantAuthority
	Payloads    PayloadChecker
	Config      Config
	Metrics     *diagnostics.Metrics
	Masker      *diagnostics.Masker
	Logger      *slog.Logger
	Now         func() time.Time
	Observation *observation.Sink
}

// Service owns request acceptance, forwarding and result application.
type Service struct {
	sessions    DeviceSessionStore
	store       Store
	transport   Transport
	presence    Presence
	grants      GrantAuthority
	payloads    PayloadChecker
	cfg         Config
	metrics     *diagnostics.Metrics
	masker      *diagnostics.Masker
	logger      *slog.Logger
	now         func() time.Time
	observation *observation.Sink
	forwardWake chan struct{}
	runActive   atomic.Int32
}

const (
	// clientPollLease is the exact-request HTTP liveness window. Only that
	// request's own polling or heartbeat renews it.
	clientPollLease = 10 * time.Second
	// clientSweepBatch bounds one expiry/replay pass. The caller's loop
	// repeats, so a backlog drains without one unbounded statement.
	clientSweepBatch = 100
)

// SubmitInput identifies the authenticated device and the request body.
type SubmitInput struct {
	SessionID string
	DeviceID  string
	HostID    string
	Request   *whalereinv1.HostRequest
}

// New constructs a request service.
func New(deps Dependencies) (*Service, error) {
	if deps.Store == nil {
		return nil, errors.New("requests: store is required")
	}
	if deps.Transport == nil {
		return nil, errors.New("requests: transport is required")
	}
	if deps.Presence == nil {
		return nil, errors.New("requests: presence is required")
	}
	if deps.Grants == nil {
		return nil, errors.New("requests: grant authority is required")
	}
	if deps.Now == nil {
		deps.Now = func() time.Time { return time.Now().UTC() }
	}
	if deps.Config.MaxResultBytes <= 0 {
		deps.Config.MaxResultBytes = 16 << 20
	}
	if deps.Config.MaxDeliveryBytes <= 0 {
		deps.Config.MaxDeliveryBytes = 24 << 20
	}
	if deps.Config.EnvelopeBytes <= 0 {
		deps.Config.EnvelopeBytes = 16 << 20
	}
	if deps.Config.NoticeInterval <= 0 {
		deps.Config.NoticeInterval = time.Second
	}
	if deps.Config.NoticeBatch <= 0 {
		deps.Config.NoticeBatch = 50
	}
	if deps.Config.NoticeLease <= 0 {
		deps.Config.NoticeLease = 30 * time.Second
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
	return &Service{
		store:       deps.Store,
		sessions:    deps.Sessions,
		transport:   deps.Transport,
		presence:    deps.Presence,
		grants:      deps.Grants,
		payloads:    deps.Payloads,
		cfg:         deps.Config,
		metrics:     deps.Metrics,
		masker:      deps.Masker,
		logger:      deps.Logger,
		now:         deps.Now,
		observation: deps.Observation,
		forwardWake: make(chan struct{}, 1),
	}, nil
}

func (s *Service) hostPresence(ctx context.Context, hostID string) (online, known bool) {
	if !s.presence.Available() {
		return false, false
	}
	if reader, ok := s.presence.(hostPresenceReader); ok {
		return reader.HostPresence(hostID)
	}
	return s.presence.IsHostOnline(ctx, hostID), true
}

func (s *Service) wakeForwarder() {
	if s.forwardWake == nil {
		return
	}
	select {
	case s.forwardWake <- struct{}{}:
	default:
	}
}

// Submit authenticates the request envelope, deduplicates commands, writes one
// row, then publishes after the insert committed.
func (s *Service) Submit(ctx context.Context, input SubmitInput) (result store.Request, created bool, err error) {
	started := time.Now()
	requestID := ""
	bodyBytes := 0
	if input.Request != nil {
		requestID = input.Request.GetRequestId()
		bodyBytes = len(input.Request.GetBody())
	}
	defer func() {
		if requestID == "" {
			return
		}
		outcome := commandAdmissionOutcome(err)
		attempt := forwardAttemptNumber(result.ForwardAttempts)
		s.observeCommand(commandScope(input.HostID, input.DeviceID), requestID, attempt, observation.CommandAdmit, outcome, bodyBytes)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("command_admit", time.Since(started), string(outcome))
		}
	}()
	startedAt := s.now()
	ctx = store.WithRequestDeviceSession(ctx, input.SessionID)
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	req, validationErr := s.validate(input)
	if validationErr != nil {
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
		return store.Request{}, false, validationErr
	}
	// Read the durable revisions exactly once for this admission. The request's
	// own wire metadata is never trusted for the stamp, and a replay only
	// returns the already persisted row without rewriting it.
	stamp, stampErr := s.admissionStamp(ctx, input)
	if stampErr != nil {
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
		return store.Request{}, false, stampErr
	}
	req.Stamp = stamp
	if len(req.BodyReference) > 0 {
		reference, err := decodeReference(req.BodyReference)
		if err != nil {
			s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
			return store.Request{}, false, err
		}
		if err := s.checkReference(ctx, reference, store.PayloadCheckScope{
			HostID:     req.HostID,
			DeviceID:   req.DeviceID,
			AppSession: input.SessionID,
			ChannelID:  req.ChannelID,
			Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST,
		}); err != nil {
			s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
			return store.Request{}, false, err
		}
	}
	if sizeErr := s.checkForwardedSize(req); sizeErr != nil {
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
		return store.Request{}, false, sizeErr
	}
	online, known := s.hostPresence(ctx, input.HostID)
	switch {
	case !known:
		// Presence is unavailable or within startup/reconnect grace. Queue the
		// request as non-terminal; the forward loop will publish it once the
		// Host connects, or close it as host_offline if the Host is still
		// offline after the grace window.
		req.Status = whalereinv1.OnlineStatus_received
		req.ForwardState = store.ForwardPending
		req.ForwardAfter = s.now()
	case !online:
		req.Status = whalereinv1.OnlineStatus_host_offline
		req.ForwardState = store.ForwardNone
	default:
		req.Status = whalereinv1.OnlineStatus_received
		req.ForwardState = store.ForwardPending
		req.ForwardAfter = s.now()
	}

	outcome, err := s.store.CreateRequest(ctx, req)
	if err != nil {
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
		if errors.Is(err, store.ErrConflict) {
			return store.Request{}, false, fmt.Errorf("%w: duplicate request_id", ErrConflict)
		}
		if errors.Is(err, store.ErrDeviceSessionEnded) {
			return store.Request{}, false, ErrForbidden
		}
		return store.Request{}, false, fmt.Errorf("create request: %w", err)
	}
	if outcome.DigestMismatch {
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
		s.logger.Warn("command digest mismatch",
			"host", s.masker.Host(input.HostID), "device", s.masker.Device(input.DeviceID))
		return outcome.Request, false, ErrDigestMismatch
	}
	if !outcome.Created {
		// Same command id and digest: renew only the existing row's own lease
		// and return it without a second publish.
		if _, renewErr := s.store.RenewClientLease(ctx, input.DeviceID, outcome.Request.RequestID, clientPollLease); renewErr != nil {
			s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
			return store.Request{}, false, fmt.Errorf("renew replayed request: %w", renewErr)
		}
		s.metrics.ObserveHostRequest(s.now().Sub(startedAt), false)
		return outcome.Request, false, nil
	}

	if outcome.Request.Status == whalereinv1.OnlineStatus_received && known {
		if s.runActive.Load() > 0 {
			// Production path: wake the background forward loop without
			// blocking the Device's WebSocket readLoop on transport I/O or
			// cross-tenant batch draining.
			s.wakeForwarder()
		} else {
			// Single-shot path (e.g. unit tests without Service.Run): forward
			// only this newly admitted request when supported by the store so
			// unrelated Hosts' backlogs are never drained on Submit.
			forwardErr := s.forwardSubmitted(ctx, outcome.Request.RequestID)
			if forwardErr != nil {
				s.metrics.ObserveHostRequest(s.now().Sub(startedAt), true)
				s.logger.Warn("forward due requests failed", "error", forwardErr.Error())
			}
		}
	}
	s.metrics.ObserveHostRequest(s.now().Sub(startedAt), false)
	s.logger.Info("host request accepted",
		"host", s.masker.Host(input.HostID), "device", s.masker.Device(input.DeviceID),
		"request", s.masker.Request(outcome.Request.RequestID),
		"status", store.StatusName(outcome.Request.Status),
		"trace_id", outcome.Request.TraceID)
	return outcome.Request, true, nil
}

// resultEnvelopeOverheadBytes reserves the non-body protojson envelope and
// field overhead so both the encoded bound and the raw allowance are derivable
// from one number without inspecting the encrypted body.
const resultEnvelopeOverheadBytes int64 = 2048

// ResultValueLimit converts an encoded HTTPS result-body bound to the raw
// ciphertext bytes it can carry. It never inspects the body.
func ResultValueLimit(encodedBytes int64) int64 {
	if encodedBytes <= 0 {
		return 0
	}
	if encodedBytes <= resultEnvelopeOverheadBytes {
		return 0
	}
	return (encodedBytes - resultEnvelopeOverheadBytes) / 4 * 3
}

// EncodedResultLimit converts a raw ciphertext allowance to the encoded HTTPS
// result-body bound that carries it (base64 plus the bounded envelope).
func EncodedResultLimit(rawBytes int64) int64 {
	if rawBytes <= 0 {
		return resultEnvelopeOverheadBytes
	}
	groups := rawBytes / 3
	if rawBytes%3 != 0 {
		groups++
	}
	if groups > (math.MaxInt64-resultEnvelopeOverheadBytes)/4 {
		return math.MaxInt64
	}
	return groups*4 + resultEnvelopeOverheadBytes
}

func (s *Service) admissionStamp(ctx context.Context, input SubmitInput) (*store.GrantStamp, error) {
	grant, err := s.grants.AdmissionGrantFor(ctx, input.HostID, input.DeviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrForbidden
		}
		return nil, fmt.Errorf("read admission grant: %w", err)
	}
	if !grant.Active {
		return nil, ErrForbidden
	}
	return &store.GrantStamp{
		GrantGeneration:            grant.GrantGeneration,
		RevocationGeneration:       grant.RevocationGeneration,
		DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
		EnrollmentGeneration:       grant.EnrollmentGeneration,
		ResultLimitBytes:           s.resultLimitFor(input.Request),
	}, nil
}

// resultLimitFor validates the device's declared encoded result bound against
// Access's retained ciphertext cap and its current HTTP delivery budget. It
// clamps rather than trusts, and it ignores any device-supplied generation.
// resultLimitBase is the raw ciphertext allowance implied by Access's own
// retention and HTTP delivery bounds, independent of the device declaration.
func (s *Service) resultLimitBase() int64 {
	limit := s.cfg.MaxResultBytes
	if delivery := ResultValueLimit(s.cfg.MaxDeliveryBytes); delivery < limit {
		limit = delivery
	}
	return limit
}

func (s *Service) resultLimitFor(request *whalereinv1.HostRequest) int64 {
	limit := s.resultLimitBase()
	declared := request.GetTransport().GetResultMaxBytes()
	if declared > 0 {
		declaredLimit := int64(math.MaxInt64)
		if declared < uint64(math.MaxInt64) {
			declaredLimit = int64(declared)
		}
		if raw := ResultValueLimit(declaredLimit); raw < limit {
			limit = raw
		}
	}
	if limit < 0 {
		return 0
	}
	return limit
}

// RelayEpoch is the only relay contract this build admits.
const RelayEpoch uint32 = 6

func (s *Service) validate(input SubmitInput) (store.Request, error) {
	req := input.Request
	if req == nil || input.DeviceID == "" || input.HostID == "" || req.GetRequestId() == "" {
		return store.Request{}, ErrInvalidRequest
	}
	if req.GetHostId() != "" && req.GetHostId() != input.HostID {
		return store.Request{}, ErrInvalidRequest
	}
	if req.GetDeviceId() != "" && req.GetDeviceId() != input.DeviceID {
		return store.Request{}, ErrForbidden
	}
	// A foreign or missing relay epoch is rejected before admission. A v2
	// frame is never accepted in place of a HostRequest.
	if req.GetProtocolVersion() != s.cfg.ProtocolVersion || req.GetRelayVersion() != RelayEpoch {
		return store.Request{}, ErrProtocolVersion
	}
	expiresAt := time.UnixMilli(req.GetExpiresAtUnixMs()).UTC()
	now := s.now()
	if !expiresAt.After(now) {
		return store.Request{}, ErrExpired
	}
	if s.cfg.MaxTTL > 0 && expiresAt.After(now.Add(s.cfg.MaxTTL)) {
		return store.Request{}, fmt.Errorf("%w: expires_at exceeds max_ttl", ErrInvalidRequest)
	}

	hasBody := len(req.GetBody()) > 0
	hasReference := req.GetBodyReference() != nil
	reference := store.Request{}
	switch req.GetKind() {
	case whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE,
		whalereinv1.RequestKind_REQUEST_KIND_QUERY:
		// Post-pairing Noise establishment and session queries were retired
		// from the durable HTTP request route since epoch 5. They must arrive on
		// the WebSocket query lane; this route fails before creating a row or
		// forwarding anything.
		return store.Request{}, fmt.Errorf("%w: query and handshake use the WebSocket query lane", ErrProtocolVersion)
	case whalereinv1.RequestKind_REQUEST_KIND_COMMAND:
		if hasBody == hasReference {
			return store.Request{}, fmt.Errorf("%w: exactly one of body and body_reference is required", ErrInvalidRequest)
		}
		if req.GetCommandId() == "" {
			return store.Request{}, fmt.Errorf("%w: command_id is required", ErrInvalidRequest)
		}
		if len(req.GetPayloadDigest()) == 0 {
			return store.Request{}, fmt.Errorf("%w: payload_digest is required", ErrInvalidRequest)
		}
		if hasReference {
			// A referenced body is bound by its ciphertext digest. The request
			// must carry the same digest so admission and forwarding cannot
			// disagree about which object the command names.
			if len(req.GetPayloadDigest()) == 0 {
				return store.Request{}, fmt.Errorf("%w: payload_digest is required with body_reference", ErrInvalidRequest)
			}
			encoded, err := proto.Marshal(req.GetBodyReference())
			if err != nil {
				return store.Request{}, ErrInvalidRequest
			}
			if err := s.validateReference(req.GetBodyReference(), whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST,
				req.GetPayloadDigest(), 0); err != nil {
				return store.Request{}, err
			}
			reference.BodyReference = encoded
		}
	default:
		return store.Request{}, fmt.Errorf("%w: request kind is not accepted on the durable command lane", ErrInvalidRequest)
	}

	return store.Request{
		RequestID:        req.GetRequestId(),
		DeviceSessionID:  input.SessionID,
		HostID:           input.HostID,
		DeviceID:         input.DeviceID,
		CommandID:        req.GetCommandId(),
		PayloadDigest:    append([]byte(nil), req.GetPayloadDigest()...),
		Kind:             req.GetKind(),
		ProtocolVersion:  req.GetProtocolVersion(),
		RelayVersion:     req.GetRelayVersion(),
		RequestBody:      append([]byte(nil), req.GetBody()...),
		BodyReference:    reference.BodyReference,
		ChannelID:        req.GetChannelId(),
		TraceID:          req.GetTraceId(),
		ExpiresAt:        expiresAt,
		CreatedAt:        now,
		UpdatedAt:        now,
		ClientLeaseUntil: leaseDeadline(&expiresAt, now, clientPollLease),
		ClientLeaseState: store.ClientLeaseLive,
	}, nil
}

// validateReference checks the opaque reference structure, purpose, owner,
// exact length/digest binding and expiry. It never inspects ciphertext.
func (s *Service) validateReference(reference *whalereinv1.PayloadReference, purpose whalereinv1.PayloadPurpose, digest []byte, length int64) error {
	if reference == nil {
		return fmt.Errorf("%w: missing payload reference", ErrInvalidRequest)
	}
	if !objectIDPattern.MatchString(reference.GetObjectId()) {
		return fmt.Errorf("%w: invalid object id", ErrInvalidRequest)
	}
	owner := reference.GetOwnerNodeId()
	if owner == "" || len(owner) > 128 || strings.ContainsAny(owner, "|\x00\r\n") {
		return fmt.Errorf("%w: invalid owner node", ErrInvalidRequest)
	}
	if s.cfg.PayloadOwnerID != "" && owner != s.cfg.PayloadOwnerID {
		return fmt.Errorf("%w: reference belongs to another owner", ErrInvalidRequest)
	}
	if reference.GetCiphertextBytes() == 0 {
		return fmt.Errorf("%w: reference length is required", ErrInvalidRequest)
	}
	if length > 0 && reference.GetCiphertextBytes() != uint64(length) {
		return fmt.Errorf("%w: reference length mismatch", ErrInvalidRequest)
	}
	if len(reference.GetSha256()) != sha256.Size {
		return fmt.Errorf("%w: reference digest is not SHA-256", ErrInvalidRequest)
	}
	if len(digest) > 0 && !bytes.Equal(reference.GetSha256(), digest) {
		return ErrDigestMismatch
	}
	if reference.GetPurpose() != purpose {
		return fmt.Errorf("%w: reference purpose mismatch", ErrInvalidRequest)
	}
	if reference.GetExpiresAtUnixMs() <= 0 {
		return fmt.Errorf("%w: reference expiry is required", ErrInvalidRequest)
	}
	return nil
}

var objectIDPattern = regexp.MustCompile(`^[0-9a-f]{32}$`)

// checkReference proves an opaque reference is readable under the authorized
// scope and preserves the payload lifecycle outcome so callers can classify
// it. An expired, missing or malformed reference is a stable outcome; only a
// not-ready upload, disabled storage or unclassified backend failure stays
// retryable unavailable. An opaque reference is never replaced by an inline
// body Access cannot produce.
func (s *Service) checkReference(ctx context.Context, reference *whalereinv1.PayloadReference, scope store.PayloadCheckScope) error {
	if reference == nil {
		return nil
	}
	if s.payloads == nil {
		return ErrUnavailable
	}
	if err := s.payloads.CheckPayload(ctx, reference, scope); err != nil {
		switch {
		case errors.Is(err, payload.ErrForbidden):
			return fmt.Errorf("%w: referenced ciphertext scope is not authorized", ErrForbidden)
		case errors.Is(err, payload.ErrExpired):
			return fmt.Errorf("%w: referenced ciphertext has expired", ErrExpired)
		case errors.Is(err, payload.ErrNotFound):
			return fmt.Errorf("%w: referenced ciphertext does not exist", ErrNotFound)
		case errors.Is(err, payload.ErrInvalid):
			return fmt.Errorf("%w: referenced ciphertext is invalid", ErrInvalidRequest)
		default:
			return fmt.Errorf("%w: referenced ciphertext is not readable", ErrUnavailable)
		}
	}
	return nil
}

func decodeReference(encoded []byte) (*whalereinv1.PayloadReference, error) {
	if len(encoded) == 0 {
		return nil, nil
	}
	var reference whalereinv1.PayloadReference
	if err := proto.Unmarshal(encoded, &reference); err != nil {
		return nil, fmt.Errorf("%w: invalid stored reference", ErrInvalidResult)
	}
	return &reference, nil
}

// leaseDeadline bounds the exact-request liveness deadline by the original
// request deadline, so renewal can never extend past expires_at.
func leaseDeadline(expiresAt *time.Time, now time.Time, lease time.Duration) *time.Time {
	deadline := now.Add(lease)
	if deadline.After(*expiresAt) {
		deadline = *expiresAt
	}
	return &deadline
}

// ForwardDue leases due rows with FOR UPDATE SKIP LOCKED, publishes outside the
// lease transaction and records the publish outcome on the same row.
// envelopeFor builds the exact HostRequest Access forwards. Admission uses the
// same function so the size it accepts is the size Access later publishes.
func (s *Service) envelopeFor(row store.Request) *whalereinv1.HostRequest {
	envelope := &whalereinv1.HostRequest{
		RequestId:       row.RequestID,
		HostId:          row.HostID,
		DeviceId:        row.DeviceID,
		Kind:            row.Kind,
		CommandId:       row.CommandID,
		PayloadDigest:   row.PayloadDigest,
		ExpiresAtUnixMs: row.ExpiresAt.UnixMilli(),
		TraceId:         row.TraceID,
		ProtocolVersion: row.ProtocolVersion,
		RelayVersion:    RelayEpoch,
		ChannelId:       row.ChannelID,
		DeviceSessionId: row.DeviceSessionID,
	}
	// Preserve the representation admitted for this exact row. Access never
	// converts a reference back into ciphertext it cannot read.
	if reference, err := decodeReference(row.BodyReference); err == nil && reference != nil {
		envelope.BodyReference = reference
	} else {
		envelope.Body = row.RequestBody
	}
	if row.Stamp != nil {
		// Forward only durable metadata captured at admission. The device's
		// own grant_generation and enrollment_generation are overwritten,
		// never relayed. Legacy rows without a persisted enrollment generation
		// keep the zero value, which is also the Standalone generation.
		envelope.GrantGeneration = row.Stamp.GrantGeneration
		envelope.EnrollmentGeneration = row.Stamp.EnrollmentGeneration
		envelope.Transport = &whalereinv1.RequestTransportMetadata{
			ResultMaxBytes:       uint64(EncodedResultLimit(row.Stamp.ResultLimitBytes)),
			GrantGeneration:      row.Stamp.GrantGeneration,
			RevocationGeneration: row.Stamp.RevocationGeneration,
			EnrollmentGeneration: row.Stamp.EnrollmentGeneration,
		}
	}
	return envelope
}

// checkForwardedSize rejects an admission that cannot fit the forwarded
// envelope budget. It runs before the request is journaled so the caller gets a
// definitive payload_too_large instead of an uncertain forward outcome.
func (s *Service) checkForwardedSize(row store.Request) error {
	if s.cfg.EnvelopeBytes <= 0 {
		return nil
	}
	if int64(proto.Size(s.envelopeFor(row))) > s.cfg.EnvelopeBytes {
		return ErrRequestTooLarge
	}
	return nil
}
