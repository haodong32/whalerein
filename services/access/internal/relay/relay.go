// Package relay owns the authorization and lifecycle policy for the
// node-scoped temporary ciphertext directory.
//
// It sits between the public HTTP surface and exactly one physical backend:
// the node-local services/access/internal/payload service for `access-http`, or
// services/access/internal/s3payload for `s3`. The HTTP layer extracts headers and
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
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"regexp"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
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

// WrongOwnerError carries both the requested owner node and the authoritative
// owner of the path this node serves. The HTTP layer answers a wrong-owner
// request with the authoritative owner in the WhaleRein-Owner-Node header
// (WIRE: a wrong-owner answer names the authoritative owner), so a client can
// correct its routing; the requested value is kept for diagnostics and tests.
type WrongOwnerError struct {
	Requested     string
	Authoritative string
}

func (e *WrongOwnerError) Error() string { return ErrWrongOwner.Error() }

// Is keeps errors.Is(err, ErrWrongOwner) working through the concrete type.
func (e *WrongOwnerError) Is(target error) bool { return target == ErrWrongOwner }

var (
	objectIDPattern = regexp.MustCompile(`^[0-9a-f]{32}$`)
	// Host and Device ids follow the shared routing alphabet in
	// internal/identifier so a verified reservation always addresses a
	// routable WebSocket channel.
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
	// EnvelopeBytes is the negotiated transport envelope for one complete
	// logical message. A relay object is the resolved ciphertext of such a
	// message, so a reservation or fetch may not exceed it. Zero leaves the
	// bound unset for narrow unit fixtures; production wiring always supplies
	// the resolved transport envelope.
	EnvelopeBytes uint64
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
	// MaxInflightObjects bounds live object reservations per workspace. Zero
	// selects DefaultMaxInflightObjects; deployment configuration validates
	// the 1..1024 range.
	MaxInflightObjects int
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

// Payloads is the node-local ciphertext service. services/access/internal/payload owns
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
	// Quota is the object admission seam. Nil disables object blocks, object
	// download charges and the in-flight cap while leaving transfer policy
	// unchanged.
	Quota ObjectQuota
	// Meter receives access-http object stream bytes (relay) and S3 plan
	// charges (object). Nil disables both meters.
	Meter       TrafficMeter
	Config      Config
	Now         func() time.Time
	Metrics     *diagnostics.Metrics
	Observation *observation.Sink
	Logger      *slog.Logger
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
	logger        *slog.Logger
	quota         ObjectQuota
	meter         TrafficMeter
	inflight      *inflightGate
	maxInflight   int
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
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	if deps.Config.MaxInflightObjects <= 0 {
		deps.Config.MaxInflightObjects = DefaultMaxInflightObjects
	}
	// The durable store is the natural object-quota seam. Use it when the
	// caller did not inject a narrower adapter, so a deployment cannot wire
	// metering without admission state by accident.
	quota := deps.Quota
	if quota == nil {
		if candidate, ok := deps.Store.(ObjectQuota); ok {
			quota = candidate
		}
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
		logger:        deps.Logger,
		quota:         quota,
		meter:         deps.Meter,
		inflight:      &inflightGate{gates: map[string]*workspaceGate{}},
		maxInflight:   deps.Config.MaxInflightObjects,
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
