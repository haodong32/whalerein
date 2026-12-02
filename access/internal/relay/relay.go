// Package relay owns the authorization and lifecycle policy for the
// node-scoped temporary ciphertext directory.
//
// It sits between the public HTTP surface and exactly one physical backend:
// the node-local access/internal/payload service for `access-http`, or
// access/internal/s3payload for `s3`. The HTTP layer extracts headers and
// bodies; this package authenticates the Host signature or Device bearer,
// validates the exact scope, length, digest, part manifest and expiry, and
// rechecks the active grant revisions before releasing bytes or a download
// plan. A Device bearer is verified before any object read. A Host proof is
// verified against the key of the Host stored on the object, so the owner is
// read first, but a missing object never answers differently from a rejected
// proof for an unauthenticated caller. It never inspects ciphertext and never
// logs an object id, path, URL or content.
package relay

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"regexp"
	"strings"
	"time"

	"github.com/whalerein/whalerein/access/internal/auth"
	"github.com/whalerein/whalerein/access/internal/diagnostics"
	"github.com/whalerein/whalerein/access/internal/observation"
	"github.com/whalerein/whalerein/access/internal/payload"
	"github.com/whalerein/whalerein/access/internal/store"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// Epoch is the only relay contract this build serves. Every request must carry
// it or fails with ErrEpoch (protocol_version_incompatible).
const Epoch uint32 = 6

// Terminal relay errors. The HTTP layer maps each to the stable wire status and
// error code from proto/v1/WIRE.md.
var (
	ErrDisabled       = errors.New("relay directory is disabled")
	ErrInvalid        = errors.New("invalid relay request")
	ErrEpoch          = errors.New("unsupported relay epoch")
	ErrUnauthorized   = errors.New("relay request is unauthorized")
	ErrForbidden      = errors.New("relay scope is not authorized")
	ErrNotFound       = errors.New("relay object not found")
	ErrConflict       = errors.New("relay object conflict")
	ErrWrongOwner     = errors.New("relay object belongs to another owner")
	ErrExpired        = errors.New("relay object expired")
	ErrTooLarge       = errors.New("relay object exceeds the bound")
	ErrQuota          = errors.New("relay quota refused the request")
	ErrPressure       = errors.New("relay storage pressure")
	ErrDigestMismatch = errors.New("relay payload digest mismatch")
	ErrUnavailable    = errors.New("relay directory is unavailable")
	// ErrRateLimited reports an authenticated Host that exceeded the bounded
	// verify budget. It is applied only after authentication.
	ErrRateLimited = errors.New("relay verify rate limited")
	// ErrFenceRateLimited reports an authenticated Host that exceeded the
	// bounded attachment-fence budget. It is applied only after authentication.
	ErrFenceRateLimited = errors.New("relay fence rate limited")
	// ErrBackendMismatch reports a request shape or object row that belongs to
	// the other deployment-fixed backend. There is no fallback.
	ErrBackendMismatch = errors.New("relay object backend mismatch")
	// ErrContractMismatch reports a part manifest or completion that does not
	// match the reservation's frozen partition.
	ErrContractMismatch = errors.New("relay object contract mismatch")
	// ErrProviderUnavailable reports that the object provider could not be
	// reached or refused the operation. Access never retries through another
	// backend.
	ErrProviderUnavailable = errors.New("relay object provider unavailable")
	// ErrPendingVerification reports an effect that may have succeeded at the
	// provider but was not confirmed. The object stays reserved and charged;
	// no reference and no success receipt may be emitted.
	ErrPendingVerification = errors.New("relay object verification pending")
)

// WrongOwnerError carries the requested owner node so the HTTP layer can name
// it in the WhaleRein-Owner-Node response header without parsing the message.
type WrongOwnerError struct {
	Requested string
}

func (e *WrongOwnerError) Error() string { return ErrWrongOwner.Error() }

// Is keeps errors.Is(err, ErrWrongOwner) working through the concrete type.
func (e *WrongOwnerError) Is(target error) bool { return target == ErrWrongOwner }

var (
	objectIDPattern = regexp.MustCompile(`^[0-9a-f]{32}$`)
	// hostIDPattern and deviceIDPattern follow the shared identifier contract:
	// printable ASCII without the canonical-text separator.
	hostIDPattern   = regexp.MustCompile(`^[\x20-\x7b\x7d-\x7e]{1,200}$`)
	deviceIDPattern = regexp.MustCompile(`^[\x20-\x7b\x7d-\x7e]{1,200}$`)
)

// Config is the relay's view of the owning node and its transfer bounds. The
// payload store keeps the authoritative quota; these values only shape the
// reservation reply and the request expiry bound.
type Config struct {
	Enabled bool
	// Backend is the deployment-fixed object transport: "access-http" or
	// "s3". Empty keeps access-http for tests and older wiring. It is never
	// client-selectable.
	Backend          string
	NodeID           string
	OwnerID          string
	UploadPathPrefix string
	Retention        time.Duration
	UploadTimeout    time.Duration
	ReadTimeout      time.Duration
	// PresignTTL is the s3 direct-URL lifetime, used only to prove that a URL
	// cannot outlive the retained object in the configured deployment.
	PresignTTL time.Duration
	// VerifyRatePerSecond and VerifyBurst bound authenticated verify calls per
	// Host. Zero selects the 20/s, burst 40 defaults; a negative rate disables
	// the bound. Values above zero must describe a finite token bucket.
	VerifyRatePerSecond float64
	VerifyBurst         int
	// FenceRatePerSecond and FenceBurst bound authenticated attachment-fence
	// calls per Host with the same token-bucket shape as verify. Zero selects
	// the 20/s, burst 40 defaults; a negative rate disables the bound.
	FenceRatePerSecond float64
	FenceBurst         int
	// FenceMaxPerHost bounds how many fence scopes one Host may retain. The
	// store evicts the oldest scope first; zero selects its documented
	// default (4096).
	FenceMaxPerHost int
}

func (c Config) owner() string {
	if c.OwnerID != "" {
		return c.OwnerID
	}
	return c.NodeID
}

func (c Config) uploadPrefix() string {
	prefix := strings.TrimSpace(c.UploadPathPrefix)
	if prefix == "" {
		return "/v1/relay/objects"
	}
	return "/" + strings.Trim(prefix, "/")
}

// AuthService is the authority boundary this package consumes. It is the same
// auth service that serves pairing and revocation; relay proofs use a separate
// canonical-text path in that service.
type AuthService interface {
	AuthenticateDeviceToken(ctx context.Context, token string) (auth.Identity, error)
	AuthorizeHost(ctx context.Context, identity auth.Identity, hostID string) error
	AuthenticateRelayRequest(ctx context.Context, purpose string, fields auth.RelayFields, signature []byte) error
	// ReleaseRelaySignature forgets one consumed signature after a transient
	// failure that produced no durable object, so the same signed request may
	// be retried once more inside its clock window.
	ReleaseRelaySignature(ctx context.Context, purpose string, fields auth.RelayFields, signature []byte) error
}

// Store supplies the durable authority and metadata used by the relay.
type Store interface {
	GetRequest(context.Context, string) (store.Request, error)
	GetPayload(ctx context.Context, objectID string) (store.PayloadObject, error)
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
	// AttachmentFenceGeneration reads the current fence for one Host
	// conversation scope; zero means the scope has never been fenced.
	AttachmentFenceGeneration(ctx context.Context, hostID, scope string) (int64, error)
	// BumpAttachmentFence advances one Host conversation scope atomically,
	// returns the new generation, and evicts that Host's oldest scopes beyond
	// maxPerHost.
	BumpAttachmentFence(ctx context.Context, hostID, scope string, at time.Time, maxPerHost int) (int64, error)
}

// Payloads is the node-local ciphertext service. access/internal/payload owns
// the actual staging, verification and file publication.
type Payloads interface {
	Reserve(ctx context.Context, input payload.ReserveInput) (payload.Object, error)
	Write(ctx context.Context, ref payload.Ref, body io.Reader) error
	Finish(ctx context.Context, ref payload.Ref) (payload.Object, error)
	Open(ctx context.Context, ref payload.Ref) (io.ReadCloser, payload.Object, error)
	Stat(ctx context.Context, ref payload.Ref) (payload.StatResult, error)
	Cancel(ctx context.Context, ref payload.Ref) error
}

// QueryScopes authorizes a ciphertext reservation against one live transient
// query waiter. It is optional: a disabled or command-only directory never
// consults it.
type QueryScopes interface {
	AuthorizeObjectReserve(ctx context.Context, hostID, deviceID, channelID, requestID, connectionRef string, enrollment uint64, expiresAtUnixMs int64) (string, error)
}

// Dependencies wires the relay service.
type Dependencies struct {
	Auth        AuthService
	Store       Store
	Payloads    Payloads
	Backend     Backend
	QueryScopes QueryScopes
	Config      Config
	Now         func() time.Time
	Metrics     *diagnostics.Metrics
	Observation *observation.Sink
}

// Service implements the scoped ciphertext directory policy.
type Service struct {
	auth          AuthService
	store         Store
	backend       Backend
	mode          BackendMode
	queryScopes   QueryScopes
	config        Config
	now           func() time.Time
	metrics       *diagnostics.Metrics
	observation   *observation.Sink
	verifyLimiter *hostLimiter
	fenceLimiter  *hostLimiter
}

// New validates the seams. A disabled directory still returns a service so the
// HTTP routes exist and answer unsupported_capability instead of 404.
func New(deps Dependencies) (*Service, error) {
	if deps.Now == nil {
		deps.Now = func() time.Time { return time.Now().UTC() }
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	var verifyLimiter, fenceLimiter *hostLimiter
	mode, err := parseBackendMode(deps.Config.Backend)
	if err != nil {
		return nil, err
	}
	if deps.Backend != nil {
		// One deployment serves one backend. A configured mode that disagrees
		// with the injected adapter is a wiring error, never a fallback.
		if deps.Config.Backend != "" && deps.Backend.Mode() != mode {
			return nil, fmt.Errorf("relay: configured backend %q does not match adapter %q", mode, deps.Backend.Mode())
		}
		mode = deps.Backend.Mode()
	}
	if deps.Config.Enabled {
		if deps.Auth == nil || deps.Store == nil {
			return nil, errors.New("relay: auth and store are required when enabled")
		}
		if deps.Backend == nil {
			if mode != BackendAccessHTTP {
				return nil, errors.New("relay: an s3 backend is required when storage.backend is s3")
			}
			if deps.Payloads == nil {
				return nil, errors.New("relay: a payload service is required for the access-http backend")
			}
			deps.Backend = NewAccessHTTPBackend(deps.Payloads)
		}
		if strings.TrimSpace(deps.Config.owner()) == "" {
			return nil, errors.New("relay: an owner node id is required when enabled")
		}
		if deps.Config.Retention <= 0 {
			return nil, errors.New("relay: a positive retention is required when enabled")
		}
		if err := validateWindows(deps.Config, mode); err != nil {
			return nil, err
		}
		rate, burst, err := verifyLimitConfig(deps.Config.VerifyRatePerSecond, deps.Config.VerifyBurst)
		if err != nil {
			return nil, err
		}
		verifyLimiter = newHostLimiter(rate, burst)
		fenceRate, fenceBurst, err := fenceLimitConfig(deps.Config.FenceRatePerSecond, deps.Config.FenceBurst)
		if err != nil {
			return nil, err
		}
		if deps.Config.FenceMaxPerHost < 0 {
			return nil, errors.New("relay: fence_max_per_host must not be negative")
		}
		fenceLimiter = newHostLimiter(fenceRate, fenceBurst)
	}
	if deps.Backend == nil && deps.Payloads != nil {
		// A disabled directory still exposes routes; keep the historical
		// access-http adapter so capability errors remain stable.
		deps.Backend = NewAccessHTTPBackend(deps.Payloads)
	}
	return &Service{
		auth:          deps.Auth,
		store:         deps.Store,
		backend:       deps.Backend,
		mode:          mode,
		queryScopes:   deps.QueryScopes,
		config:        deps.Config,
		now:           deps.Now,
		metrics:       deps.Metrics,
		observation:   deps.Observation,
		verifyLimiter: verifyLimiter,
		fenceLimiter:  fenceLimiter,
	}, nil
}

// relayClockSkewMargin and relaySignatureWindow mirror the configuration
// budgets. They are duplicated here so a directly constructed relay.Config
// cannot skip the check that protects a deployment without going through the
// YAML loader.
const (
	relayClockSkewMargin = time.Minute
	relaySignatureWindow = 3 * time.Minute
)

// validateWindows rejects TTL/retention/presign/signature combinations that
// leave no positive skew budget. A zero optional window is treated as unset.
func validateWindows(config Config, mode BackendMode) error {
	retention := config.Retention
	if retention <= relaySignatureWindow+relayClockSkewMargin {
		return fmt.Errorf("relay: retention %s must exceed the Host signature window plus %s of clock skew",
			retention, relayClockSkewMargin)
	}
	if config.UploadTimeout > 0 && retention <= config.UploadTimeout+relayClockSkewMargin {
		return fmt.Errorf("relay: retention %s must exceed upload timeout %s plus %s of clock skew",
			retention, config.UploadTimeout, relayClockSkewMargin)
	}
	if config.ReadTimeout > 0 && retention <= config.ReadTimeout+relayClockSkewMargin {
		return fmt.Errorf("relay: retention %s must exceed read timeout %s plus %s of clock skew",
			retention, config.ReadTimeout, relayClockSkewMargin)
	}
	if mode == BackendS3 && config.PresignTTL > 0 && config.PresignTTL+relayClockSkewMargin > retention {
		return fmt.Errorf("relay: presign ttl %s must leave %s of clock skew below retention %s",
			config.PresignTTL, relayClockSkewMargin, retention)
	}
	return nil
}

// limitConfig resolves one optional Host budget into a concrete token bucket.
// A negative rate disables the bound; a non-negative rate uses the documented
// defaults for zero values. label names the configuration key in errors.
func limitConfig(rate float64, burst int, defaultRate float64, defaultBurst int, label string) (float64, int, error) {
	if burst < 0 {
		return 0, 0, fmt.Errorf("relay: %s_burst must not be negative", label)
	}
	if math.IsNaN(rate) || math.IsInf(rate, 0) {
		return 0, 0, fmt.Errorf("relay: %s rate must be finite", label)
	}
	if rate < 0 {
		return 0, 0, nil
	}
	if rate == 0 {
		rate = defaultRate
	}
	if burst == 0 {
		burst = defaultBurst
	}
	return rate, burst, nil
}

// verifyLimitConfig resolves the verify budget.
func verifyLimitConfig(rate float64, burst int) (float64, int, error) {
	return limitConfig(rate, burst, defaultVerifyRatePerSecond, defaultVerifyBurst, "verify")
}

// fenceLimitConfig resolves the attachment-fence budget.
func fenceLimitConfig(rate float64, burst int) (float64, int, error) {
	return limitConfig(rate, burst, defaultFenceRatePerSecond, defaultFenceBurst, "fence")
}

// allowVerify consumes one verify allowance for an authenticated Host. A nil
// limiter (disabled, or a service built without enabled dependencies) allows.
func (s *Service) allowVerify(hostID string) bool {
	return s.verifyLimiter.allow(hostID)
}

// allowFence consumes one fence allowance for an authenticated Host. A nil
// limiter allows, which is how a deployment disables the bound.
func (s *Service) allowFence(hostID string) bool {
	return s.fenceLimiter.allow(hostID)
}

// Enabled reports whether the directory may reserve or release objects.
func (s *Service) Enabled() bool { return s != nil && s.config.Enabled }

// SetQueryScopes installs the transient query waiter authority. It is called
// once during wiring, after the query service exists.
func (s *Service) SetQueryScopes(scopes QueryScopes) {
	if s != nil {
		s.queryScopes = scopes
	}
}

// ReserveRequest is one decoded reservation body plus the transport
// credentials. Host callers sign the body; Device callers send a bearer token.
type ReserveRequest struct {
	RelayVersion    uint32
	HostID          string
	DeviceID        string
	SessionID       string
	ChannelID       string
	Purpose         whalereinv1.PayloadPurpose
	PartID          string
	CiphertextBytes uint64
	SHA256          []byte
	ExpiresAtUnixMs int64
	SignedAtUnixMs  int64
	Signature       []byte
	BearerToken     string
	OwnerNode       string
	// Query-lane binding. RequestID, ConnectionRef and EnrollmentGeneration
	// are set only for a result reserved under a live transient query waiter.
	// Durable command objects and attachment parts keep them empty/zero.
	RequestID            string
	ConnectionRef        string
	EnrollmentGeneration uint64
	// PartIntents is the ordered direct-upload manifest. It must be empty in
	// access-http mode and complete in s3 mode.
	PartIntents []PartIntent
	// AttachmentScope is the optional Host conversation scope that owns an
	// attachment object. It is stored verbatim and fence-checked on every
	// fetch, verify and delete; at most 256 bytes.
	AttachmentScope string
}

// FenceRequest is one Host attachment-fence call. The Host signs
// `whalerein/v1/relay|fence|{host_id}|{scope}|{signed_at_unix_ms}`; the
// endpoint body carries no epoch, but the route still requires the standard
// relay epoch header.
type FenceRequest struct {
	RelayVersion   uint32
	HostID         string
	Scope          string
	SignedAtUnixMs int64
	Signature      []byte
}

// Reservation is the accepted reservation returned to the caller.
type Reservation struct {
	ObjectID        string
	OwnerNodeID     string
	UploadPath      string
	MaxBytes        uint64
	ExpiresAtUnixMs int64
	UploadTimeoutMS uint32
	// The direct-upload plan is populated only in s3 mode.
	UploadID            string
	Parts               []PartGrant
	PartExpiresAtUnixMs int64
}

// ObjectRequest is the shared path-header envelope for upload, finish, fetch
// and delete. RelayVersion comes from WhaleRein-Relay-Epoch.
type ObjectRequest struct {
	ObjectID     string
	RelayVersion uint32
	BearerToken  string
	OwnerNode    string
	// HostID is the self-declared Host identity of a signed request. Object
	// signatures don't bind a host id, so a row that is entirely gone cannot
	// otherwise be attributed to a Host key. It is used only for that missing
	// row case: an existing row always verifies against its owner.
	HostID         string
	SignedAtUnixMs int64
	Signature      []byte
}

// UploadRequest adds the declared transport body length.
type UploadRequest struct {
	ObjectRequest
	ContentLength    int64
	HasContentLength bool
}

// FinishRequest is one decoded finish body.
type FinishRequest struct {
	ObjectRequest
	CiphertextBytes uint64
	SHA256          []byte
	// CompletedParts is the ascending direct-upload completion. It must be
	// empty in access-http mode and match the frozen manifest in s3 mode.
	CompletedParts []PartResult
}

// UploadTarget is the authorized destination for one exact-length upload. The
// HTTP layer caps the body at Length+1 before streaming it.
type UploadTarget struct {
	Ref    payload.Ref
	Length int64
	// ObjectID and RequestID carry the observation join identity authorized by
	// PrepareUpload. They confer no additional authority.
	ObjectID  string
	RequestID string
	HostID    string
	DeviceID  string
}

// FetchResult is one authorized read plus the metadata required for the
// response headers. Exactly one of Body (access-http stream) or Plan (s3
// direct read) is set. The caller closes Body when present.
type FetchResult struct {
	Body            io.ReadCloser
	Length          int64
	Digest          []byte
	ExpiresAtUnixMs int64
	Plan            *DownloadPlan
	Mode            BackendMode
	OwnerNodeID     string
}

// Object is the published ciphertext metadata.
type Object struct {
	ObjectID        string
	OwnerNodeID     string
	Purpose         whalereinv1.PayloadPurpose
	CiphertextBytes uint64
	SHA256          []byte
	ExpiresAtUnixMs int64
}

// DeleteResult reports whether this call released a live object.
type DeleteResult struct {
	Cancelled bool
}

// Reserve validates, authorizes and admits one exact ciphertext object.
func (s *Service) Reserve(ctx context.Context, req ReserveRequest) (reservation Reservation, err error) {
	started := time.Now()
	defer func() {
		if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
			// One reservation attempt yields exactly one outcome; failures
			// include validation, authorization and backend errors.
			s.metrics.AttachmentReserved(string(s.mode), err == nil)
		}
		if err != nil {
			// A failure before reservation has no object identity; the empty
			// identity token is a stable sentinel, never a real object id.
			if s.observation != nil {
				s.observeRelay(relayScope(req.HostID, req.DeviceID), relayRequestID(req.RequestID, ""), "", observation.RelayReserve, observation.OutcomeError, 0)
			}
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_stage", time.Since(started), string(observation.OutcomeError))
			}
			return
		}
		requestID := relayRequestID(req.RequestID, reservation.ObjectID)
		if s.observation != nil {
			s.observeRelay(relayScope(req.HostID, req.DeviceID), requestID, reservation.ObjectID, observation.RelayReserve, observation.OutcomeOK, int(reservation.MaxBytes))
		}
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_stage", time.Since(started), string(observation.OutcomeOK))
			s.metrics.ObserveAccessStageBytes("relay_stage", int64(reservation.MaxBytes))
		}
	}()
	if !s.Enabled() {
		return Reservation{}, ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return Reservation{}, ErrEpoch
	}
	if err := s.checkOwner(req.OwnerNode); err != nil {
		return Reservation{}, err
	}
	if err := s.validateReserve(req); err != nil {
		return Reservation{}, err
	}
	if err := s.validateReserveParts(req); err != nil {
		return Reservation{}, err
	}
	grant, err := s.authorizeReserve(ctx, req)
	if err != nil {
		return Reservation{}, err
	}
	sessionID, err := s.reservationSession(ctx, req, grant)
	if err != nil {
		return Reservation{}, err
	}
	objectID, err := newObjectID()
	if err != nil {
		return Reservation{}, err
	}
	// An attachment object records the fence generation observed at reserve.
	// A later Host fence for the same (host, scope) advances the counter past
	// this value and makes the object unreadable without touching its bytes.
	var fenceGeneration int64
	if req.AttachmentScope != "" {
		fenceGeneration, err = s.store.AttachmentFenceGeneration(ctx, req.HostID, req.AttachmentScope)
		if err != nil {
			return Reservation{}, err
		}
	}
	// Result objects have an admitted parent. A pre-admission command body or
	// attachment part is identified by its own opaque message id.
	messageID := objectID
	var enrollment *int64
	if req.RequestID != "" {
		messageID = ""
		enrollment = int64Ptr(grant.EnrollmentGeneration)
	}
	object, grants, err := s.backend.Reserve(ctx, payload.ReserveInput{
		ObjectID:                   objectID,
		HostID:                     req.HostID,
		DeviceID:                   req.DeviceID,
		AppSession:                 sessionID,
		ChannelID:                  req.ChannelID,
		RequestID:                  req.RequestID,
		MessageID:                  messageID,
		Purpose:                    purposeName(req.Purpose),
		PartID:                     req.PartID,
		Length:                     int64(req.CiphertextBytes),
		Digest:                     append([]byte(nil), req.SHA256...),
		ParentDeadline:             time.UnixMilli(req.ExpiresAtUnixMs).UTC(),
		GrantGeneration:            int64Ptr(grant.GrantGeneration),
		RevocationGeneration:       int64Ptr(grant.RevocationGeneration),
		DeviceRevocationGeneration: int64Ptr(grant.DeviceRevocationGeneration),
		EnrollmentGeneration:       enrollment,
		ConnectionRef:              req.ConnectionRef,
		AttachmentScope:            req.AttachmentScope,
		AttachmentFenceGeneration:  fenceGeneration,
	}, req.PartIntents)
	if err != nil {
		if strings.TrimSpace(req.BearerToken) == "" && retryableReserveFailure(err) {
			// Authentication consumed the signature before the store work. A
			// failure that provably produced no object releases it, so the
			// Host's retry of the same signed request is not rejected as a
			// replay. Definitive refusals keep the guard to prevent repeated
			// unauthorized admissions.
			s.releaseReserveSignature(ctx, req)
		}
		return Reservation{}, translate(err)
	}
	timeout := s.config.UploadTimeout
	if timeout <= 0 {
		timeout = time.Minute
	}
	reservation = Reservation{
		ObjectID:        object.ObjectID,
		OwnerNodeID:     object.OwnerID,
		MaxBytes:        uint64(object.Length),
		ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
		UploadTimeoutMS: uint32(timeout / time.Millisecond),
	}
	if s.mode == BackendS3 {
		// Direct part uploads replace the node-scoped upload path. The caller
		// must never be given both plans.
		reservation.UploadID = object.UploadID
		reservation.Parts = grants
		reservation.PartExpiresAtUnixMs = earliestGrantExpiry(grants)
	} else {
		reservation.UploadPath = s.config.uploadPrefix() + "/" + object.ObjectID
	}
	return reservation, nil
}

// validateReserveParts enforces the deployment-fixed part-manifest rule before
// any grant, session or storage work: access-http never accepts a manifest and
// s3 requires the complete ordered partition.
func (s *Service) validateReserveParts(req ReserveRequest) error {
	if s.mode != BackendS3 {
		if len(req.PartIntents) != 0 {
			return fmt.Errorf("%w: part intents are only valid for the s3 backend", ErrBackendMismatch)
		}
		return nil
	}
	return validatePartIntents(req.PartIntents, int64(req.CiphertextBytes))
}

// earliestGrantExpiry bounds the caller's direct-upload loop by the first
// expiring signed part URL.
func earliestGrantExpiry(grants []PartGrant) int64 {
	var earliest time.Time
	for _, grant := range grants {
		if earliest.IsZero() || grant.ExpiresAt.Before(earliest) {
			earliest = grant.ExpiresAt
		}
	}
	if earliest.IsZero() {
		return 0
	}
	return earliest.UnixMilli()
}

func (s *Service) validateReserve(req ReserveRequest) error {
	switch {
	case !hostIDPattern.MatchString(req.HostID):
		return fmt.Errorf("%w: host id is invalid", ErrInvalid)
	case !deviceIDPattern.MatchString(req.DeviceID):
		return fmt.Errorf("%w: device id is invalid", ErrInvalid)
	case req.ChannelID == "":
		return fmt.Errorf("%w: channel id is required", ErrInvalid)
	case req.CiphertextBytes == 0 || req.CiphertextBytes > math.MaxInt64:
		return fmt.Errorf("%w: ciphertext length is invalid", ErrInvalid)
	case len(req.SHA256) != sha256.Size:
		return fmt.Errorf("%w: digest must be SHA-256", ErrInvalid)
	case req.ExpiresAtUnixMs <= 0:
		return fmt.Errorf("%w: expiry is required", ErrInvalid)
	}
	if err := validUTF8Component("session id", req.SessionID, 512); err != nil {
		return err
	}
	if err := validUTF8Component("channel id", req.ChannelID, 128); err != nil {
		return err
	}
	if err := validUTF8Component("part id", req.PartID, 512); err != nil {
		return err
	}
	if err := validUTF8Component("attachment scope", req.AttachmentScope, 256); err != nil {
		return err
	}
	if req.AttachmentScope != "" &&
		req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
		return fmt.Errorf("%w: an attachment scope requires an attachment part", ErrInvalid)
	}
	if req.Purpose < whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST ||
		req.Purpose > whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE {
		return fmt.Errorf("%w: unsupported payload purpose", ErrInvalid)
	}
	if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART && req.PartID == "" {
		return fmt.Errorf("%w: an attachment part requires a part id", ErrInvalid)
	}
	now := s.now()
	if req.ExpiresAtUnixMs <= now.UnixMilli() {
		return fmt.Errorf("%w: expiry has passed", ErrInvalid)
	}
	if s.config.Retention > 0 && req.ExpiresAtUnixMs > now.Add(s.config.Retention).UnixMilli() {
		return fmt.Errorf("%w: expiry exceeds the node retention", ErrInvalid)
	}
	return nil
}

// authorizeReserve authenticates the caller and returns the active grant whose
// revisions the reservation binds.
func (s *Service) authorizeReserve(ctx context.Context, req ReserveRequest) (store.AdmissionGrant, error) {
	if strings.TrimSpace(req.BearerToken) != "" {
		identity, err := s.auth.AuthenticateDeviceToken(ctx, req.BearerToken)
		if err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
		if identity.DeviceID != req.DeviceID {
			return store.AdmissionGrant{}, ErrForbidden
		}
		if identity.SessionID != req.SessionID {
			return store.AdmissionGrant{}, ErrForbidden
		}
		if err := s.auth.AuthorizeHost(ctx, identity, req.HostID); err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
	} else {
		if len(req.Signature) == 0 {
			return store.AdmissionGrant{}, ErrUnauthorized
		}
		if err := s.auth.AuthenticateRelayRequest(ctx, auth.RelayAuthReserve, reserveFields(req), req.Signature); err != nil {
			return store.AdmissionGrant{}, translateAuth(err)
		}
	}
	return s.activeGrant(ctx, req.HostID, req.DeviceID)
}

// reserveFields is the exact canonical-text input of a reserve signature. It is
// shared by authentication and by the bounded release after a transient
// failure so the two can never disagree.
func reserveFields(req ReserveRequest) auth.RelayFields {
	return auth.RelayFields{
		RelayVersion:    req.RelayVersion,
		HostID:          req.HostID,
		DeviceID:        req.DeviceID,
		SessionID:       req.SessionID,
		ChannelID:       req.ChannelID,
		Purpose:         req.Purpose,
		PartID:          req.PartID,
		CiphertextBytes: req.CiphertextBytes,
		SHA256:          req.SHA256,
		ExpiresAtUnixMs: req.ExpiresAtUnixMs,
		SignedAtUnixMs:  req.SignedAtUnixMs,
	}
}

// retryableReserveFailure reports a failure that left no durable reservation:
// an unavailable store or a cancelled request before the commit. Any other
// error may have produced state and must keep the replay guard.
func retryableReserveFailure(err error) bool {
	return errors.Is(err, store.ErrUnavailable) ||
		errors.Is(err, context.Canceled) ||
		errors.Is(err, context.DeadlineExceeded)
}

// releaseReserveSignature retries the release on an independent context so a
// cancelled request can still free its own signature for the retry.
func (s *Service) releaseReserveSignature(ctx context.Context, req ReserveRequest) {
	releaseCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
	defer cancel()
	if err := s.auth.ReleaseRelaySignature(releaseCtx, auth.RelayAuthReserve, reserveFields(req), req.Signature); err != nil {
		if s.observation != nil {
			s.observeRelay(relayScope(req.HostID, req.DeviceID), relayRequestID(req.RequestID, ""), "",
				observation.RelayReserve, observation.OutcomeError, 0)
		}
	}
}

// reservationSession derives the stored login-session scope from the verified
// Device identity or the original Broker connection of a Host result.
func (s *Service) reservationSession(ctx context.Context, req ReserveRequest, grant store.AdmissionGrant) (string, error) {
	if req.RequestID == "" {
		if req.ConnectionRef != "" || req.EnrollmentGeneration != 0 {
			return "", fmt.Errorf("%w: connection scope requires a request id", ErrInvalid)
		}
		// Attachment parts are device-grant scoped. A Host reserves them while
		// publishing an occurrence that any authorized Device may later read,
		// and the Host's own conversation session is not a managed login
		// session. Recording it as one would let the login-session revocation
		// sweep delete a durable attachment object that no Device session owns.
		if req.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART {
			return "", nil
		}
		return req.SessionID, nil
	}
	if req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT &&
		req.Purpose != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE {
		return "", fmt.Errorf("%w: query scope is only valid for result ciphertext", ErrInvalid)
	}
	if err := validUTF8Component("request id", req.RequestID, 512); err != nil {
		return "", err
	}
	if err := validUTF8Component("connection ref", req.ConnectionRef, 128); err != nil {
		return "", err
	}
	if req.ConnectionRef == "" {
		// Durable result objects belong to the command admitted by Access.
		row, err := s.store.GetRequest(ctx, req.RequestID)
		if err != nil {
			if errors.Is(err, store.ErrNotFound) {
				return "", ErrForbidden
			}
			return "", err
		}
		if row.Kind != whalereinv1.RequestKind_REQUEST_KIND_COMMAND || row.HostID != req.HostID ||
			row.DeviceID != req.DeviceID || row.ChannelID != req.ChannelID || row.Stamp == nil ||
			row.Stamp.GrantGeneration != grant.GrantGeneration || row.Stamp.RevocationGeneration != grant.RevocationGeneration ||
			row.Stamp.DeviceRevocationGeneration != grant.DeviceRevocationGeneration ||
			req.ExpiresAtUnixMs > row.ExpiresAt.UnixMilli() || (req.SessionID != "" && req.SessionID != row.DeviceSessionID) {
			return "", ErrForbidden
		}
		return row.DeviceSessionID, nil
	}
	if !validConnectionRef(req.ConnectionRef) {
		return "", fmt.Errorf("%w: connection ref is invalid", ErrInvalid)
	}
	if req.EnrollmentGeneration != grant.EnrollmentGeneration {
		return "", ErrForbidden
	}
	if s.queryScopes == nil {
		return "", ErrForbidden
	}
	sessionID, err := s.queryScopes.AuthorizeObjectReserve(ctx, req.HostID, req.DeviceID, req.ChannelID,
		req.RequestID, req.ConnectionRef, req.EnrollmentGeneration, req.ExpiresAtUnixMs)
	if err != nil || (req.SessionID != "" && req.SessionID != sessionID) {
		return "", ErrForbidden
	}
	return sessionID, nil
}

// validConnectionRef checks the Broker-issued <epoch>:<connection> shape.
func validConnectionRef(value string) bool {
	epoch, instance, ok := strings.Cut(value, ":")
	if !ok || epoch == "" || instance == "" {
		return false
	}
	for _, r := range epoch {
		if (r < '0' || r > '9') && (r < 'a' || r > 'f') {
			return false
		}
	}
	for _, r := range instance {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// checkResultParent repeats the parent authority check using the binding
// stored at reservation. A missing waiter or command cannot publish bytes.
func (s *Service) checkResultParent(ctx context.Context, object store.PayloadObject) error {
	if object.RequestID == "" && object.ConnectionRef == "" {
		return nil
	}
	if object.RequestID == "" || object.EnrollmentGeneration == nil || *object.EnrollmentGeneration < 0 ||
		object.GrantGeneration == nil || object.RevocationGeneration == nil || object.DeviceRevocationGeneration == nil {
		return ErrForbidden
	}
	binding := ReserveRequest{
		HostID: object.HostID, DeviceID: object.DeviceID, SessionID: object.AppSession,
		ChannelID: object.ChannelID, RequestID: object.RequestID, ConnectionRef: object.ConnectionRef,
		Purpose:              whalereinv1.PayloadPurpose(whalereinv1.PayloadPurpose_value[object.Purpose]),
		EnrollmentGeneration: uint64(*object.EnrollmentGeneration), ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
	}
	grant := store.AdmissionGrant{
		GrantGeneration: uint64(*object.GrantGeneration), RevocationGeneration: uint64(*object.RevocationGeneration),
		DeviceRevocationGeneration: uint64(*object.DeviceRevocationGeneration), EnrollmentGeneration: binding.EnrollmentGeneration,
	}
	session, err := s.reservationSession(ctx, binding, grant)
	if err != nil {
		return err
	}
	if session != object.AppSession {
		return ErrForbidden
	}
	return nil
}

// PrepareUpload authorizes one exact-length upload before the HTTP layer reads
// a single body byte. The returned target carries the reserved scope.
func (s *Service) PrepareUpload(ctx context.Context, req UploadRequest) (UploadTarget, error) {
	object, err := s.loadObject(ctx, req.ObjectRequest, func(object store.PayloadObject) error {
		return s.verifyHost(ctx, auth.RelayAuthUpload, req.ObjectRequest, auth.RelayFields{
			RelayVersion:    req.RelayVersion,
			HostID:          object.HostID,
			ObjectID:        object.ObjectID,
			CiphertextBytes: uint64(object.Length),
			SHA256:          object.Digest,
			SignedAtUnixMs:  req.SignedAtUnixMs,
		})
	}, true, false)
	if err != nil {
		return UploadTarget{}, err
	}
	if s.mode != BackendAccessHTTP {
		return UploadTarget{}, fmt.Errorf("%w: direct uploads are not available for the s3 backend", ErrBackendMismatch)
	}
	if !req.HasContentLength {
		return UploadTarget{}, fmt.Errorf("%w: Content-Length is required", ErrInvalid)
	}
	if req.ContentLength != object.Length {
		return UploadTarget{}, fmt.Errorf("%w: Content-Length does not match the reservation", ErrConflict)
	}
	return UploadTarget{Ref: refFor(object), Length: object.Length, ObjectID: object.ObjectID, RequestID: object.RequestID, HostID: object.HostID, DeviceID: object.DeviceID}, nil
}

// Upload streams the caller's body through the payload service. The caller
// must already have capped it at the reserved length plus one.
func (s *Service) Upload(ctx context.Context, target UploadTarget, body io.Reader) (err error) {
	started := time.Now()
	read := &countingReader{reader: body}
	requestID := relayRequestID(target.RequestID, target.ObjectID)
	defer func() {
		outcome := relayOutcome(err)
		s.observeRelay(relayScope(target.HostID, target.DeviceID), requestID, target.ObjectID, observation.RelayUpload, outcome, read.count)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_upload", time.Since(started), string(outcome))
			s.metrics.ObserveAccessStageBytes("relay_upload", int64(read.count))
		}
	}()
	if !s.Enabled() {
		return ErrDisabled
	}
	if s.mode != BackendAccessHTTP {
		return fmt.Errorf("%w: direct uploads are not available for the s3 backend", ErrBackendMismatch)
	}
	if body == nil || target.Length <= 0 {
		return fmt.Errorf("%w: upload target is incomplete", ErrInvalid)
	}
	return translate(s.backend.Write(ctx, target.Ref, read))
}

// Finish verifies the declared length and digest and publishes the staged
// object.
func (s *Service) Finish(ctx context.Context, req FinishRequest) (Object, error) {
	started := time.Now()
	object, err := s.loadObject(ctx, req.ObjectRequest, func(object store.PayloadObject) error {
		return s.verifyHost(ctx, auth.RelayAuthFinish, req.ObjectRequest, auth.RelayFields{
			RelayVersion:    req.RelayVersion,
			HostID:          object.HostID,
			ObjectID:        object.ObjectID,
			CiphertextBytes: req.CiphertextBytes,
			SHA256:          req.SHA256,
			SignedAtUnixMs:  req.SignedAtUnixMs,
		})
	}, true, false)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	if err := s.checkResultParent(ctx, object); err != nil {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	if req.CiphertextBytes != uint64(object.Length) {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, fmt.Errorf("%w: finish length does not match the reservation", ErrConflict)
	}
	if !bytes.Equal(req.SHA256, object.Digest) {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, ErrDigestMismatch
	}
	if err := s.validateFinishParts(object, req.CompletedParts); err != nil {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeError))
		}
		return Object{}, err
	}
	// finish records the declared, authorized length before verification; the
	// verify stage records the digest-verified logical bytes exactly once.
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFinish, observation.OutcomeOK, int(object.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_finish", time.Since(started), string(observation.OutcomeOK))
	}
	verifyStarted := time.Now()
	finished, err := s.backend.Finish(ctx, refFor(object), req.CompletedParts)
	if err != nil {
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeError))
		}
		return Object{}, translate(err)
	}
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeOK, int(finished.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_verify", time.Since(verifyStarted), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_verify", int64(finished.Length))
	}
	if attachmentPartPurpose(object) {
		// Publish the exact ciphertext length the backend accepted, never the
		// larger reservation bound.
		s.metrics.AttachmentReady(int64(finished.Length))
	}
	return objectResult(finished), nil
}

// validateFinishParts enforces the deployment-fixed completion shape. In
// access-http mode the local staged file is verified, so a completed-parts list
// is a caller contract error. In s3 mode the reported parts must reproduce the
// frozen manifest exactly, including non-empty provider ETags.
func (s *Service) validateFinishParts(object store.PayloadObject, parts []PartResult) error {
	if s.mode != BackendS3 {
		if len(parts) != 0 {
			return fmt.Errorf("%w: completed parts are only valid for the s3 backend", ErrContractMismatch)
		}
		return nil
	}
	manifest, err := decodePartManifest(object.PartManifest)
	if err != nil {
		return err
	}
	return validateCompletedParts(parts, manifest)
}

// Verify proves a stored object is still readable at the deployment backend
// and still has its reserved length. It uses the same Host object signature and
// object-loading path as Fetch but never opens a stream or issues a download
// plan, so the response carries no provider URL.
func (s *Service) Verify(ctx context.Context, req ObjectRequest) (err error) {
	started := time.Now()
	defer func() {
		if s.metrics != nil {
			// Every verify attempt, including authentication and rate-limit
			// failures, contributes exactly one bounded outcome.
			s.metrics.RelayVerifyOutcome(verifyOutcome(err))
		}
	}()
	object, err := s.loadObject(ctx, req, func(object store.PayloadObject) error {
		return s.verifyHost(ctx, auth.RelayAuthObject, req, auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		})
	}, true, true)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeError))
		}
		return err
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	isAttachment := attachmentPartPurpose(object)
	fail := func(result string, err error) error {
		if isAttachment {
			s.metrics.AttachmentVerified(result)
		}
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeError))
		}
		return err
	}
	// Only a published object can be named by a reference. A reserved, expired
	// or deleted row is indistinguishable from a missing provider object here.
	if object.State != store.PayloadReady {
		return fail("missing", ErrNotFound)
	}
	stat, err := s.backend.Stat(ctx, refFor(object))
	if err != nil {
		return fail("error", translate(err))
	}
	if !stat.Found {
		return fail("missing", ErrNotFound)
	}
	if stat.Length != object.Length {
		return fail("conflict", fmt.Errorf("%w: provider length does not match the object", ErrContractMismatch))
	}
	// Content, not only length, decides whether the stored object is still the
	// object the Host reserved. A provider that cannot prove a digest is
	// unverifiable, which is a conflict, never a success.
	if len(stat.SHA256) == 0 {
		return fail("unverifiable", fmt.Errorf("%w: provider has no content digest", ErrConflict))
	}
	if !bytes.Equal(stat.SHA256, object.Digest) {
		return fail("mismatch", ErrDigestMismatch)
	}
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayVerify, observation.OutcomeOK, int(stat.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_verify", time.Since(started), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_verify", stat.Length)
	}
	if isAttachment {
		s.metrics.AttachmentVerified("found")
	}
	return nil
}

// Fetch rechecks authority and opens the exact ciphertext. The caller streams
// and closes the returned reader.
func (s *Service) Fetch(ctx context.Context, req ObjectRequest) (FetchResult, error) {
	started := time.Now()
	object, err := s.loadObject(ctx, req, func(object store.PayloadObject) error {
		return s.verifyHost(ctx, auth.RelayAuthObject, req, auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		})
	}, true, false)
	if err != nil {
		s.observeRelay("", relayRequestID("", req.ObjectID), req.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, err
	}
	requestID := relayRequestID(object.RequestID, object.ObjectID)
	recordFetch := func(ok bool) {
		if attachmentPartPurpose(object) {
			s.metrics.AttachmentFetched(ok)
		}
	}
	recordPlan := func(ok bool) {
		if attachmentPartPurpose(object) {
			s.metrics.AttachmentPlanned(ok)
		}
	}
	// A query-scoped object is releasable only after its reply was issued.
	if object.RequestID != "" && object.ConnectionRef != "" && object.IssuedAt == nil {
		recordFetch(false)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, ErrForbidden
	}
	if s.mode == BackendS3 {
		plan, err := s.backend.Plan(ctx, refFor(object))
		if err != nil {
			recordPlan(false)
			s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
			}
			return FetchResult{}, translate(err)
		}
		if err := s.normalizePlan(&plan, object); err != nil {
			recordPlan(false)
			s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
			}
			return FetchResult{}, err
		}
		// A direct-read plan is not a completed download: count it separately
		// and let the caller's provider GET be the download signal.
		recordPlan(true)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeOK, int(object.Length))
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeOK))
			s.metrics.ObserveAccessStageBytes("relay_fetch", object.Length)
		}
		return FetchResult{
			Plan:            &plan,
			Mode:            BackendS3,
			OwnerNodeID:     object.OwnerID,
			Length:          object.Length,
			Digest:          append([]byte(nil), object.Digest...),
			ExpiresAtUnixMs: plan.ExpiresAt.UnixMilli(),
		}, nil
	}
	reader, opened, err := s.backend.Open(ctx, refFor(object))
	if err != nil {
		recordFetch(false)
		s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeError, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeError))
		}
		return FetchResult{}, translate(err)
	}
	// Count the download only when the body is fully delivered. A plan or an
	// opened stream is not yet a successful fetch.
	body := s.trackDownload(object, reader)
	s.observeRelay(relayScope(object.HostID, object.DeviceID), requestID, object.ObjectID, observation.RelayFetch, observation.OutcomeOK, int(opened.Length))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("relay_fetch", time.Since(started), string(observation.OutcomeOK))
		s.metrics.ObserveAccessStageBytes("relay_fetch", int64(opened.Length))
	}
	return FetchResult{
		Body:            body,
		Mode:            BackendAccessHTTP,
		OwnerNodeID:     opened.OwnerID,
		Length:          opened.Length,
		Digest:          append([]byte(nil), opened.Digest...),
		ExpiresAtUnixMs: opened.ExpiresAt.UnixMilli(),
	}, nil
}

// verifyOutcome maps one verify error onto a bounded metric label.
func verifyOutcome(err error) string {
	switch {
	case err == nil:
		return "found"
	case errors.Is(err, ErrUnauthorized):
		return "unauthorized"
	case errors.Is(err, ErrForbidden):
		return "forbidden"
	case errors.Is(err, ErrNotFound):
		return "not_found"
	case errors.Is(err, ErrRateLimited):
		return "rate_limited"
	case errors.Is(err, ErrDigestMismatch):
		return "mismatch"
	case errors.Is(err, ErrConflict), errors.Is(err, ErrContractMismatch):
		return "conflict"
	default:
		return "error"
	}
}

// downloadTracker reports one completed attachment download exactly once. A
// reader closed before EOF is a failed download; the reservation metadata is
// what makes the counting attachment-scoped.
type downloadTracker struct {
	io.ReadCloser
	expected int64
	read     int64
	done     bool
	metrics  *diagnostics.Metrics
}

func (d *downloadTracker) Read(buffer []byte) (int, error) {
	n, err := d.ReadCloser.Read(buffer)
	d.read += int64(n)
	if errors.Is(err, io.EOF) {
		d.finish(d.read == d.expected)
	}
	return n, err
}

func (d *downloadTracker) Close() error {
	d.finish(false)
	return d.ReadCloser.Close()
}

func (d *downloadTracker) finish(ok bool) {
	if d.done {
		return
	}
	d.done = true
	d.metrics.AttachmentFetched(ok)
}

// trackDownload wraps a local ciphertext stream so the fetch counter measures
// bytes actually delivered, not a plan or opened descriptor.
func (s *Service) trackDownload(object store.PayloadObject, body io.ReadCloser) io.ReadCloser {
	if !attachmentPartPurpose(object) || s.metrics == nil {
		return body
	}
	return &downloadTracker{ReadCloser: body, expected: object.Length, metrics: s.metrics}
}

// normalizePlan validates the provider plan against the authoritative object
// row and caps its lifetime by the object deadline. A plan that disagrees with
// the verified length or digest is a contract failure, never a fallback.
func (s *Service) normalizePlan(plan *DownloadPlan, object store.PayloadObject) error {
	if plan == nil || strings.TrimSpace(plan.URL) == "" {
		return fmt.Errorf("%w: provider returned no download plan", ErrProviderUnavailable)
	}
	if plan.Length != 0 && plan.Length != object.Length {
		return fmt.Errorf("%w: plan length does not match the object", ErrContractMismatch)
	}
	if len(plan.Digest) != 0 && !bytes.Equal(plan.Digest, object.Digest) {
		return fmt.Errorf("%w: plan digest does not match the object", ErrContractMismatch)
	}
	if plan.ExpiresAt.IsZero() || object.ExpiresAt.Before(plan.ExpiresAt) {
		plan.ExpiresAt = object.ExpiresAt
	}
	if !plan.ExpiresAt.After(s.now()) {
		return ErrExpired
	}
	plan.Length = object.Length
	plan.Digest = append([]byte(nil), object.Digest...)
	return nil
}

// Delete cancels one object. It is idempotent for the same authorized scope and
// deliberately allowed after grant revocation so a caller can always clean up
// its own ciphertext.
func (s *Service) Delete(ctx context.Context, req ObjectRequest) (DeleteResult, error) {
	object, err := s.loadObject(ctx, req, func(object store.PayloadObject) error {
		return s.verifyHost(ctx, auth.RelayAuthObject, req, auth.RelayFields{
			RelayVersion:   req.RelayVersion,
			HostID:         object.HostID,
			ObjectID:       object.ObjectID,
			SignedAtUnixMs: req.SignedAtUnixMs,
		})
	}, false, false)
	if err != nil {
		return DeleteResult{}, err
	}
	live := (object.State == store.PayloadReserved || object.State == store.PayloadReady) &&
		object.ExpiresAt.After(s.now())
	if err := s.backend.Cancel(ctx, refFor(object)); err != nil {
		translated := translate(err)
		// A concurrent cleanup can remove the row between the metadata read
		// and the cancel. The exact scope is already terminal, so the repeated
		// call is an idempotent no-op.
		if errors.Is(translated, ErrNotFound) {
			return DeleteResult{Cancelled: false}, nil
		}
		return DeleteResult{}, translated
	}
	return DeleteResult{Cancelled: live}, nil
}

// Recover reconciles attempts whose provider outcome was not confirmed. It is
// idempotent and bounded; startup wiring calls it before serving traffic.
func (s *Service) Recover(ctx context.Context) error {
	if !s.Enabled() || s.backend == nil {
		return ErrDisabled
	}
	return translate(s.backend.Recover(ctx))
}

// Cleanup runs one bounded cleanup pass through the active backend.
func (s *Service) Cleanup(ctx context.Context) error {
	if !s.Enabled() || s.backend == nil {
		return ErrDisabled
	}
	return translate(s.backend.Cleanup(ctx))
}

// loadObject performs the checks shared by every object route: epoch, owner,
// object id, authentication, expiry and (optionally) the bound grant
// revisions. The verify callback runs only for Host-authority callers and
// builds the operation-specific canonical text.
func (s *Service) loadObject(ctx context.Context, req ObjectRequest, verify func(store.PayloadObject) error, requireGrant, limitVerify bool) (store.PayloadObject, error) {
	if !s.Enabled() {
		return store.PayloadObject{}, ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return store.PayloadObject{}, ErrEpoch
	}
	if err := s.checkOwner(req.OwnerNode); err != nil {
		return store.PayloadObject{}, err
	}
	if !objectIDPattern.MatchString(req.ObjectID) {
		return store.PayloadObject{}, fmt.Errorf("%w: object id must be 32 lowercase hex digits", ErrInvalid)
	}
	useDevice := strings.TrimSpace(req.BearerToken) != ""
	if !useDevice && len(req.Signature) == 0 {
		return store.PayloadObject{}, ErrUnauthorized
	}
	// Authenticate a Device bearer before touching the store: an invalid
	// credential must answer the same way whether or not the object exists.
	var identity auth.Identity
	if useDevice {
		resolved, err := s.auth.AuthenticateDeviceToken(ctx, req.BearerToken)
		if err != nil {
			return store.PayloadObject{}, translateAuth(err)
		}
		identity = resolved
	}
	object, err := s.store.GetPayload(ctx, req.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			if useDevice {
				return store.PayloadObject{}, ErrNotFound
			}
			if strings.TrimSpace(req.HostID) != "" {
				// A Host that names itself can be authenticated before the row
				// is known to exist. Only then does a completely missing row
				// answer 404, which lets the Host repair a lost cache entry.
				// An unauthenticated or anonymous Host keeps the uniform 401,
				// so object existence never leaks to a caller without a key.
				if err := s.verifyHost(ctx, auth.RelayAuthObject, req, auth.RelayFields{
					RelayVersion:   req.RelayVersion,
					HostID:         req.HostID,
					ObjectID:       req.ObjectID,
					SignedAtUnixMs: req.SignedAtUnixMs,
				}); err != nil {
					return store.PayloadObject{}, err
				}
				if limitVerify && !s.allowVerify(req.HostID) {
					return store.PayloadObject{}, ErrRateLimited
				}
				return store.PayloadObject{}, ErrNotFound
			}
			// A Host proof is verified against the key of the Host stored on
			// the object, so a missing object cannot be authenticated without
			// first learning that it exists. Answer every unauthenticated Host
			// request the same way to keep object existence out of the status.
			return store.PayloadObject{}, ErrUnauthorized
		}
		return store.PayloadObject{}, err
	}
	if useDevice {
		if err := s.checkDeviceScope(ctx, identity, object); err != nil {
			return store.PayloadObject{}, err
		}
	} else {
		if err := verify(object); err != nil {
			return store.PayloadObject{}, err
		}
	}
	// The budget applies only after authentication and is shared by found and
	// missing objects, so a drained budget never distinguishes existence.
	if limitVerify && !s.allowVerify(object.HostID) {
		return store.PayloadObject{}, ErrRateLimited
	}
	if !object.ExpiresAt.After(s.now()) {
		return store.PayloadObject{}, ErrExpired
	}
	if err := s.checkAttachmentFence(ctx, object); err != nil {
		return store.PayloadObject{}, err
	}
	if requireGrant {
		if err := s.checkGrant(ctx, object); err != nil {
			return store.PayloadObject{}, err
		}
	}
	// An object row belongs to exactly one backend. Rows from the other
	// deployment mode are refused rather than reinterpreted.
	if objectMode(object.Backend) != s.mode {
		return store.PayloadObject{}, fmt.Errorf("%w: object belongs to the %s backend", ErrBackendMismatch, objectMode(object.Backend))
	}
	return object, nil
}

// checkAttachmentFence rejects an attachment object reserved under a Host
// conversation scope that the Host has since fenced. The comparison is strictly
// less-than: an object reserved after the fence observed the new generation and
// stays readable. Objects with no scope are never fenced.
func (s *Service) checkAttachmentFence(ctx context.Context, object store.PayloadObject) error {
	if object.AttachmentScope == "" {
		return nil
	}
	current, err := s.store.AttachmentFenceGeneration(ctx, object.HostID, object.AttachmentScope)
	if err != nil {
		return err
	}
	if object.AttachmentFenceGeneration < current {
		return fmt.Errorf("%w: attachment scope was fenced", ErrForbidden)
	}
	return nil
}

// Fence advances the Host-scoped attachment fence. It authenticates the Host
// relay signature before writing anything, so a caller without the Host key can
// neither bump nor observe a generation.
func (s *Service) Fence(ctx context.Context, req FenceRequest) error {
	if !s.Enabled() {
		return ErrDisabled
	}
	if req.RelayVersion != Epoch {
		return ErrEpoch
	}
	if !hostIDPattern.MatchString(req.HostID) {
		return fmt.Errorf("%w: host id is invalid", ErrInvalid)
	}
	if err := validUTF8Component("attachment scope", req.Scope, 256); err != nil {
		return err
	}
	if req.Scope == "" {
		return fmt.Errorf("%w: attachment scope is required", ErrInvalid)
	}
	if len(req.Signature) == 0 {
		return ErrUnauthorized
	}
	if err := s.auth.AuthenticateRelayRequest(ctx, auth.RelayAuthFence, auth.RelayFields{
		HostID:          req.HostID,
		AttachmentScope: req.Scope,
		SignedAtUnixMs:  req.SignedAtUnixMs,
	}, req.Signature); err != nil {
		return translateAuth(err)
	}
	// The budget applies only after authentication: a caller without the Host
	// key still sees the uniform 401 and never a 429.
	if !s.allowFence(req.HostID) {
		return ErrFenceRateLimited
	}
	if _, err := s.store.BumpAttachmentFence(ctx, req.HostID, req.Scope, s.now(), s.config.FenceMaxPerHost); err != nil {
		return err
	}
	return nil
}

func (s *Service) verifyHost(ctx context.Context, purpose string, req ObjectRequest, fields auth.RelayFields) error {
	if len(req.Signature) == 0 {
		return ErrUnauthorized
	}
	if err := s.auth.AuthenticateRelayRequest(ctx, purpose, fields, req.Signature); err != nil {
		return translateAuth(err)
	}
	return nil
}

// checkDeviceScope binds a Device caller to the stored reservation. A Device
// can never read another Device's object, and a session-bound object requires
// the same managed session.
//
// An ATTACHMENT_PART is the one exception: the Host reserved the part under its
// login session, but the CLI presents a Device bearer that is not session
// scoped. The part stays bound to the same Host, Device and live grant
// revisions, so the Device may read exactly that attachment part. Every other
// purpose keeps the strict session equality, and no Host signature is needed on
// the bearer path.
func (s *Service) checkDeviceScope(ctx context.Context, identity auth.Identity, object store.PayloadObject) error {
	if object.DeviceID == "" || identity.DeviceID != object.DeviceID {
		return ErrForbidden
	}
	if (object.RequestID != "" || object.AppSession != "") &&
		identity.SessionID != object.AppSession &&
		!attachmentPartObject(object) {
		return ErrForbidden
	}
	if err := s.auth.AuthorizeHost(ctx, identity, object.HostID); err != nil {
		return translateAuth(err)
	}
	return nil
}

// attachmentPartPurpose recognizes an attachment-part occurrence by purpose
// alone. Operational metrics use this broad test so a malformed attachment row
// still contributes to the attachment counters; authorization keeps the
// stricter attachmentPartObject rule below.
func attachmentPartPurpose(object store.PayloadObject) bool {
	return object.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
}

// attachmentPartObject recognizes a stored attachment-part occurrence. It never
// has a query request id; a row that claims one keeps the strict session rule.
func attachmentPartObject(object store.PayloadObject) bool {
	return object.Purpose == whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String() &&
		object.PartID != "" &&
		object.RequestID == ""
}

// activeGrant reads the authoritative grant row, requires it to be active and
// returns it so the reservation can pin every revision.
func (s *Service) activeGrant(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error) {
	grant, err := s.store.AdmissionGrantFor(ctx, hostID, deviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return store.AdmissionGrant{}, ErrForbidden
		}
		return store.AdmissionGrant{}, err
	}
	if !grant.Active || grant.HostID != hostID || grant.DeviceID != deviceID {
		return store.AdmissionGrant{}, ErrForbidden
	}
	return grant, nil
}

// checkGrant rechecks the current revisions on every ciphertext release. A
// mismatch means the original grant was revoked or re-granted; the old
// reference stays fenced and no bytes are released.
func (s *Service) checkGrant(ctx context.Context, object store.PayloadObject) error {
	if object.GrantGeneration == nil || object.RevocationGeneration == nil || object.DeviceRevocationGeneration == nil {
		return ErrForbidden
	}
	if *object.GrantGeneration < 0 || *object.RevocationGeneration < 0 || *object.DeviceRevocationGeneration < 0 {
		return ErrForbidden
	}
	grant, err := s.store.AdmissionGrantFor(ctx, object.HostID, object.DeviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrForbidden
		}
		return err
	}
	if !grant.Active ||
		grant.GrantGeneration != uint64(*object.GrantGeneration) ||
		grant.RevocationGeneration != uint64(*object.RevocationGeneration) ||
		grant.DeviceRevocationGeneration != uint64(*object.DeviceRevocationGeneration) {
		return ErrForbidden
	}
	if object.EnrollmentGeneration != nil &&
		(*object.EnrollmentGeneration < 0 || uint64(*object.EnrollmentGeneration) != grant.EnrollmentGeneration) {
		return ErrForbidden
	}
	return nil
}

func (s *Service) checkOwner(requested string) error {
	requested = strings.TrimSpace(requested)
	if requested == "" {
		return nil
	}
	if requested != s.config.owner() {
		return &WrongOwnerError{Requested: requested}
	}
	return nil
}

func refFor(object store.PayloadObject) payload.Ref {
	return payload.Ref{
		ObjectID:   object.ObjectID,
		HostID:     object.HostID,
		DeviceID:   object.DeviceID,
		AppSession: object.AppSession,
		ChannelID:  object.ChannelID,
		Purpose:    object.Purpose,
	}
}

func objectResult(object payload.Object) Object {
	return Object{
		ObjectID:        object.ObjectID,
		OwnerNodeID:     object.OwnerID,
		Purpose:         purposeValue(object.Purpose),
		CiphertextBytes: uint64(object.Length),
		SHA256:          append([]byte(nil), object.Digest...),
		ExpiresAtUnixMs: object.ExpiresAt.UnixMilli(),
	}
}

// purposeName is the wire enum name stored with the reservation. It is also
// the canonical reserve signature component, so a stored value always matches
// what the Host signed.
func purposeName(purpose whalereinv1.PayloadPurpose) string {
	if name, ok := whalereinv1.PayloadPurpose_name[int32(purpose)]; ok && purpose != 0 {
		return name
	}
	return ""
}

func purposeValue(name string) whalereinv1.PayloadPurpose {
	if value, ok := whalereinv1.PayloadPurpose_value[name]; ok {
		return whalereinv1.PayloadPurpose(value)
	}
	return whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_UNSPECIFIED
}

func int64Ptr(value uint64) *int64 {
	if value > math.MaxInt64 {
		return nil
	}
	converted := int64(value)
	return &converted
}

func newObjectID() (string, error) {
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return "", fmt.Errorf("relay object id: %w", err)
	}
	return hex.EncodeToString(raw), nil
}

func validUTF8Component(name, value string, max int) error {
	if len(value) > max {
		return fmt.Errorf("%w: %s is too long", ErrInvalid, name)
	}
	if strings.ContainsAny(value, "|\x00\r\n") {
		return fmt.Errorf("%w: %s contains an unsafe character", ErrInvalid, name)
	}
	for _, r := range value {
		if r < 0x20 || r == 0x7f {
			return fmt.Errorf("%w: %s contains a control character", ErrInvalid, name)
		}
	}
	return nil
}

// translate maps payload lifecycle errors onto the stable relay outcomes. Raw
// database errors pass through and are reported as internal errors.
func translate(err error) error {
	switch {
	case err == nil:
		return nil
	case errors.Is(err, payload.ErrDisabled):
		return ErrDisabled
	case errors.Is(err, payload.ErrInvalid):
		return fmt.Errorf("%w: payload request is invalid", ErrInvalid)
	case errors.Is(err, payload.ErrTooLarge):
		return ErrTooLarge
	case errors.Is(err, payload.ErrQuota), errors.Is(err, payload.ErrCapacity):
		return ErrQuota
	case errors.Is(err, payload.ErrHeadroom):
		return ErrPressure
	case errors.Is(err, payload.ErrDuplicate), errors.Is(err, payload.ErrNotReady),
		errors.Is(err, payload.ErrNotStaged), errors.Is(err, payload.ErrLengthMismatch),
		errors.Is(err, store.ErrConflict):
		return ErrConflict
	case errors.Is(err, payload.ErrNotFound), errors.Is(err, store.ErrNotFound):
		return ErrNotFound
	case errors.Is(err, payload.ErrExpired):
		return ErrExpired
	case errors.Is(err, payload.ErrForbidden), errors.Is(err, store.ErrPayloadScopeMismatch):
		return ErrForbidden
	case errors.Is(err, payload.ErrDigestMismatch):
		return ErrDigestMismatch
	case errors.Is(err, ErrBackendMismatch), errors.Is(err, ErrContractMismatch),
		errors.Is(err, ErrProviderUnavailable), errors.Is(err, ErrPendingVerification):
		return err
	case errors.Is(err, io.ErrUnexpectedEOF):
		// A client that stops before its declared Content-Length has not
		// completed the reserved upload; it is a conflict, not a server fault.
		return fmt.Errorf("%w: upload body ended early", ErrConflict)
	case errors.Is(err, context.DeadlineExceeded), errors.Is(err, context.Canceled):
		return ErrUnavailable
	default:
		return err
	}
}

// translateAuth maps the auth service's typed denials onto relay outcomes.
func translateAuth(err error) error {
	if err == nil {
		return nil
	}
	var denial *auth.AuthorityDenial
	if errors.As(err, &denial) {
		if denial.StatusCode == 503 {
			return fmt.Errorf("%w: %s", ErrUnavailable, denial.Reason)
		}
		return ErrForbidden
	}
	switch {
	case errors.Is(err, auth.ErrUnauthorized), errors.Is(err, auth.ErrSignatureExpired):
		// A signature outside the window is a bad Host signature on this
		// surface: the wire contract maps both to 401 unauthorized.
		return ErrUnauthorized
	case errors.Is(err, auth.ErrBadRequest):
		return fmt.Errorf("%w: %s", ErrInvalid, err.Error())
	case errors.Is(err, auth.ErrForbidden):
		return ErrForbidden
	case errors.Is(err, auth.ErrUnavailable):
		return ErrUnavailable
	default:
		return err
	}
}

// observeRelay emits one ciphertext object boundary. The object token is the
// scoped object identity; the request token is the parent when one exists and
// the object's own message identity for a pre-admission body.
func (s *Service) observeRelay(scope, request, object string, stage observation.RelayStage, outcome observation.Outcome, bytes int) {
	emitObjectFact(s.observation, scope, request, object, stage, outcome, bytes)
}

// emitObjectFact is shared by the HTTP relay service and the broker stager.
// Both carry reference-route object boundaries; only the sink owner differs.
func emitObjectFact(sink *observation.Sink, scope, request, object string, stage observation.RelayStage, outcome observation.Outcome, bytes int) {
	if sink == nil {
		return
	}
	event := observation.RelayEvent{
		Scope: scope, Request: request, ObjectOp: object, Stage: stage, Route: observation.RouteReference, Outcome: outcome,
	}
	if bytes > 0 {
		event.Bytes = uint64(bytes)
		event.HasBytes = true
	}
	sink.Relay(event)
}

func relayRequestID(parent, object string) string {
	if parent != "" {
		return parent
	}
	return object
}

// countingReader counts physical bytes the payload service actually consumed
// from the request body. It never inspects content.
type countingReader struct {
	reader io.Reader
	count  int
}

func (r *countingReader) Read(buffer []byte) (int, error) {
	n, err := r.reader.Read(buffer)
	r.count += n
	return n, err
}

func relayOutcome(err error) observation.Outcome {
	return observation.OutcomeForError(err, ErrExpired)
}

// relayScope binds an object's parent request token to the authenticated
// host/device scope captured at reservation.
func relayScope(hostID, deviceID string) string {
	return observation.Scope(hostID, deviceID)
}
