// Package auth owns transport identity, database-derived authorization and
// revocation for WhaleRein Access.
//
// The package never imports the ws package. WebSocket authentication and ACL
// callbacks are wired in cmd/server through the interfaces declared here.
package auth

import (
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Stable authorization failures.
var (
	ErrUnauthorized     = errors.New("unauthorized")
	ErrForbidden        = errors.New("forbidden")
	ErrNotFound         = errors.New("not found")
	ErrConflict         = errors.New("authorization conflict")
	ErrBadRequest       = errors.New("invalid credentials")
	ErrUnavailable      = errors.New("unavailable")
	ErrSignatureExpired = errors.New("host signature expired")
)

// Identity is an HTTP- or WebSocket-authenticated device.
type Identity struct {
	DeviceID  string
	SessionID string
	// ExpiresAt is the permit deadline the caller must enforce. A zero value
	// means the credential does not expire (standalone device token).
	ExpiresAt time.Time
}

// HostView is the device-visible host record plus transport presence.
type HostView struct {
	HostID                  string
	Fingerprint             string
	ProtocolVersion         uint32
	DisplayName             string
	AgentCount              uint32
	ConnectedClients        uint32
	SummaryObservedAtUnixMs int64
	Online                  bool
}

// Store is the subset of store.Store used by auth.
type Store interface {
	EnsureHost(ctx context.Context, hostID string) (store.Host, error)
	GetHost(ctx context.Context, hostID string) (store.Host, error)
	ListAuthorizedHosts(ctx context.Context, deviceID string) ([]store.Host, error)
	ListAuthorizedHostsPage(ctx context.Context, deviceID string, limit, offset int) ([]store.Host, error)
	ActiveDeviceByAuthHash(ctx context.Context, authHash []byte) (store.Device, error)
	DeviceByID(ctx context.Context, deviceID string) (store.Device, error)
	HasActiveGrant(ctx context.Context, hostID, deviceID string) (bool, error)
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
	ListDeviceGrants(ctx context.Context, deviceID string) ([]store.AdmissionGrant, error)
	ListHostGrants(ctx context.Context, hostID string) ([]store.AdmissionGrant, error)
	RevokeDeviceGrants(ctx context.Context, deviceID string, at time.Time) ([]string, bool, error)
	RevokeExactGrant(ctx context.Context, hostID, deviceID, grantID string, generation uint64, at time.Time, beforeWrite func()) (bool, error)
	// RevokeGrantGeneration revokes only the frozen grant generation. It
	// reports whether this generation was current, so a delayed retry cannot
	// revoke a newer authorization.
	RevokeGrantGeneration(ctx context.Context, hostID, deviceID string, grantGeneration uint64, at time.Time) (bool, error)
	SetHostAuthorizationKey(ctx context.Context, hostID string, publicKey []byte) error
	HostAuthorizationKey(ctx context.Context, hostID string) ([]byte, error)
	HostRelayCredential(ctx context.Context, hostID string) (store.EnrollmentCredential, error)
	PendingRevocations(ctx context.Context, hostID string) ([]store.Revocation, error)
	MarkRevocationsReplayed(ctx context.Context, hostID string, deviceIDs []string, revokedBefore, at time.Time, generations map[string]uint64) error
	// Enrollment reads the managed Host enrollment generation used to decide
	// whether a frozen scope was already replaced.
	Enrollment(ctx context.Context, hostID string) (store.ExternalEnrollment, error)
}

// SessionPermitAdmitter verifies a client-presented App-session permit,
// checks local revocation cursor freshness and persists the verified claims
// in the local session store. External mode owns this path.
// Terminal rejections return ErrUnauthorized; transient failures (stale
// revocation cursor, store outage) return ErrUnavailable.
type SessionPermitAdmitter interface {
	AdmitSessionPermit(ctx context.Context, token string) (store.DeviceSession, error)
}

// RevocationFreshness proves this node's revocation cursor is current. A node
// that cannot prove freshness refuses Host WebSocket reconnects.
type RevocationFreshness interface {
	Fresh(now time.Time) bool
}

// Admission is the bounded local grant authority used by realtime checks.
// PostgreSQL remains authoritative and reconciliation repairs local state.
type Admission interface {
	Authorize(ctx context.Context, hostID, deviceID string) (bool, error)
	BeginGrantRevoke(hostID, deviceID string) func()
	Deny(hostID, deviceID string)
	DenyDevice(deviceID string)
	CompleteDeviceRevoke(deviceID string)
	Allow(ctx context.Context, hostID, deviceID string) error
}

// RevocationEnforcer applies one frozen revocation scope to the WebSocket policy and
// closes only the admitted connections that carried it. A revocation response
// is only complete after this succeeds.
type RevocationEnforcer interface {
	RevokeGrant(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error)
	RevokeDevice(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error)
	RevokeHost(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error)
}

// Presence is WebSocket-derived host connectivity. It never reads the database.
type Presence interface {
	IsHostOnline(ctx context.Context, hostID string) bool
}

// ConnectionPresence is the WebSocket-derived admitted-connection registry. A
// presence source that omits it (a test double) freezes no live connection and
// enforcement still fences by generation.
type ConnectionPresence interface {
	DeviceConnections(deviceID string) []store.ScopeConnection
	// HostConnections returns every live Host connection for one Host ordered
	// oldest to newest so a Host-disable scope can freeze the full overlap set.
	HostConnections(hostID string) []store.ScopeConnection
	HostScopeConnection(hostID string) (store.ScopeConnection, bool)
}

// Transport publishes host requests on the Host channel. Explicit disconnects
// are scoped through RevocationEnforcer, never an unfenced username kick.
type Transport interface {
	PublishAndAwait(ctx context.Context, hostID string, req *whalereinv1.HostRequest, timeout time.Duration) (*whalereinv1.HostResult, error)
}

// Config holds auth-relevant settings. Tokens are never logged.
type Config struct {
	AdminToken            string
	HostProvisioningToken string
	ProtocolVersion       uint32
	RevocationAckTimeout  time.Duration
	// RequireHostEnrollment is set in external account mode. It removes the
	// Standalone shared-token fallback so an unenrolled Host principal is
	// denied instead of being projected from a deployment-wide secret.
	RequireHostEnrollment bool
	// RequireHostWhitelist is set in Standalone mode. A Host may authenticate
	// only when its hosts row exists, is not disabled, and the presented bearer
	// password hashes to the per-Host relay credential pinned by enrollment.
	// This path never creates a Host row and never accepts the deployment-wide
	// provisioning token.
	RequireHostWhitelist     bool
	RequireDeviceSession     bool
	SessionAuthorityRevision string
}

// HostWhitelistStore is the durable Standalone Host whitelist lookup. *store.Store
// implements it; a store that does not cannot admit a Standalone Host and the
// whitelist authentication path fails closed.
type HostWhitelistStore interface {
	StandaloneHostCredential(ctx context.Context, hostID string) (store.StandaloneHostCredential, error)
}

// Dependencies wires the auth service.
type Dependencies struct {
	Store       Store
	Sessions    DeviceSessionStore
	Permits     SessionPermitAdmitter
	Revocations RevocationFreshness
	Admission   Admission
	Enforcer    RevocationEnforcer
	Presence    Presence
	Transport   Transport
	Config      Config
	Metrics     *diagnostics.Metrics
	Masker      *diagnostics.Masker
	Logger      *slog.Logger
	Now         func() time.Time
}

// Service implements transport authorization and revocation.
type Service struct {
	store       Store
	sessions    DeviceSessionStore
	permits     SessionPermitAdmitter
	revocations RevocationFreshness
	admission   Admission
	enforcer    RevocationEnforcer
	presence    Presence
	transport   Transport
	cfg         Config
	metrics     *diagnostics.Metrics
	masker      *diagnostics.Masker
	logger      *slog.Logger
	now         func() time.Time

	seenMu sync.Mutex
	seen   map[string]int64
}

// New constructs an auth service.
func New(deps Dependencies) (*Service, error) {
	if deps.Store == nil {
		return nil, errors.New("auth: store is required")
	}
	if deps.Admission == nil {
		return nil, errors.New("auth: admission is required")
	}
	if deps.Enforcer == nil {
		return nil, errors.New("auth: line enforcer is required")
	}
	if deps.Presence == nil {
		return nil, errors.New("auth: presence is required")
	}
	if deps.Transport == nil {
		return nil, errors.New("auth: transport is required")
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
	return &Service{
		store:       deps.Store,
		sessions:    deps.Sessions,
		permits:     deps.Permits,
		revocations: deps.Revocations,
		admission:   deps.Admission,
		enforcer:    deps.Enforcer,
		presence:    deps.Presence,
		transport:   deps.Transport,
		cfg:         deps.Config,
		metrics:     deps.Metrics,
		masker:      deps.Masker,
		logger:      deps.Logger,
		now:         deps.Now,
		seen:        map[string]int64{},
	}, nil
}

// ConfigureSessionPermits installs the external App-session permit admitter and
// the revocation freshness gate for Host reconnects. It runs during startup,
// before any listener accepts work.
func (s *Service) ConfigureSessionPermits(admitter SessionPermitAdmitter, freshness RevocationFreshness) {
	s.permits = admitter
	s.revocations = freshness
}

// HashToken returns SHA-256(token), the only representation Access stores for
// pairing and device transport credentials.
func HashToken(token string) []byte {
	sum := sha256.Sum256([]byte(token))
	return sum[:]
}

func tokenEqual(a, b string) bool {
	if b == "" {
		return false
	}
	left := sha256.Sum256([]byte(a))
	right := sha256.Sum256([]byte(b))
	return subtle.ConstantTimeCompare(left[:], right[:]) == 1
}

// AuthenticateAdmin checks the configured admin bearer token.
func (s *Service) AuthenticateAdmin(token string) error {
	if token == "" || !tokenEqual(token, s.cfg.AdminToken) {
		return ErrUnauthorized
	}
	return nil
}

// AuthenticateDeviceToken authenticates a device transport token and requires
// at least one live grant.
//
// In external account mode the token is the signed App-session permit. Access
// verifies it with the pinned Cloud key, checks its local revocation fence
// freshness and caches the verified claims for the request-scoped authority
// checks. Nothing is synchronized from Cloud to make this succeed.
func (s *Service) AuthenticateDeviceToken(ctx context.Context, token string) (Identity, error) {
	if strings.TrimSpace(token) == "" {
		return Identity{}, ErrUnauthorized
	}
	if s.permits != nil {
		permission, err := s.permits.AdmitSessionPermit(ctx, token)
		if err != nil {
			if errors.Is(err, ErrUnavailable) {
				return Identity{}, ErrUnavailable
			}
			return Identity{}, ErrUnauthorized
		}
		return Identity{DeviceID: permission.DeviceID, SessionID: permission.ID, ExpiresAt: permission.ExpiresAt}, nil
	}
	if s.cfg.RequireDeviceSession {
		return Identity{}, ErrUnauthorized
	}
	device, err := s.store.ActiveDeviceByAuthHash(ctx, HashToken(token))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return Identity{}, ErrUnauthorized
		}
		return Identity{}, fmt.Errorf("authenticate device: %w", mapStoreError(err))
	}
	return Identity{DeviceID: device.DeviceID}, nil
}

// AuthorizeHost requires a live grant from the device to the host. Warmed
// decisions read only local admission state.
func (s *Service) AuthorizeHost(ctx context.Context, identity Identity, hostID string) error {
	if identity.SessionID != "" {
		allowed, err := s.sessionAllowsHost(ctx, identity, hostID)
		if err != nil {
			if errors.Is(err, ErrUnauthorized) {
				return &AuthorityDenial{Reason: ReasonSessionRevoked, StatusCode: 403}
			}
			return &AuthorityDenial{Reason: ReasonAuthorityUnavailable, StatusCode: 503, Cause: err}
		}
		if !allowed {
			// The session is live but this Host is no longer in its authorized
			// set: either the grant or the enrollment went away. Explain which
			// so a watch can end with a terminal reason instead of retrying.
			return s.hostDenial(ctx, hostID)
		}
	}
	active, err := s.admission.Authorize(ctx, hostID, identity.DeviceID)
	if err != nil {
		return &AuthorityDenial{Reason: ReasonAuthorityUnavailable, StatusCode: 503, Cause: err}
	}
	if !active {
		return s.hostDenial(ctx, hostID)
	}
	return nil
}

// ListHosts returns one bounded page of the hosts the device may access and
// their current WebSocket presence. truncated reports that another page exists.
func (s *Service) ListHosts(ctx context.Context, identity Identity, limit, offset int) ([]HostView, bool, error) {
	if limit <= 0 {
		return nil, false, ErrBadRequest
	}
	if offset < 0 {
		return nil, false, ErrBadRequest
	}
	var hosts []store.Host
	var err error
	if identity.SessionID == "" {
		hosts, err = s.store.ListAuthorizedHostsPage(ctx, identity.DeviceID, limit+1, offset)
	} else {
		permission, permitErr := s.activeSession(ctx, identity)
		if permitErr != nil {
			return nil, false, mapStoreError(permitErr)
		}
		hosts, err = s.sessions.ListDeviceSessionHostsPage(ctx, permission, limit+1, offset)
	}
	if err != nil {
		return nil, false, fmt.Errorf("list hosts: %w", mapStoreError(err))
	}
	truncated := len(hosts) > limit
	if truncated {
		hosts = hosts[:limit]
	}
	views := make([]HostView, 0, len(hosts))
	for _, host := range hosts {
		views = append(views, HostView{
			HostID:                  host.HostID,
			Fingerprint:             host.Fingerprint,
			ProtocolVersion:         host.ProtocolVersion,
			DisplayName:             host.DisplayName,
			AgentCount:              host.AgentCount,
			ConnectedClients:        host.ConnectedClients,
			SummaryObservedAtUnixMs: host.SummaryReceivedAtUnixMs,
			Online:                  s.presence.IsHostOnline(ctx, host.HostID),
		})
	}
	return views, truncated, nil
}

// AuthenticateHost verifies a Host's WebSocket bearer credential directly.
func (s *Service) AuthenticateHost(ctx context.Context, hostID, password string) error {
	if hostID == "" || password == "" {
		return ErrUnauthorized
	}
	if s.revocations != nil && !s.revocations.Fresh(s.now()) {
		return ErrUnavailable
	}
	if s.cfg.RequireHostWhitelist {
		return s.authenticateWhitelistedHost(ctx, hostID, password)
	}
	// A managed Host authenticates with the per-enrollment credential hash.
	// A disabled or unknown enrollment never falls back to another secret.
	credential, err := s.store.HostRelayCredential(ctx, hostID)
	switch {
	case err == nil:
		if credential.DisabledAt != nil || credential.State == "enrollment_disabled" {
			return ErrUnauthorized
		}
		presented := HashToken(password)
		if len(credential.RelayCredentialHash) != sha256.Size ||
			subtle.ConstantTimeCompare(presented, credential.RelayCredentialHash) != 1 {
			return ErrUnauthorized
		}
	case errors.Is(err, store.ErrNotFound):
		// External account mode denies an unknown enrollment outright. A
		// Standalone deployment keeps the deployment provisioning token;
		// managed enrollments never accept that shared token.
		if s.cfg.RequireHostEnrollment || !tokenEqual(password, s.cfg.HostProvisioningToken) {
			return ErrUnauthorized
		}
	default:
		return fmt.Errorf("authenticate host: %w", mapStoreError(err))
	}
	if _, err := s.store.EnsureHost(ctx, hostID); err != nil {
		return fmt.Errorf("provision host: %w", mapStoreError(err))
	}
	return nil
}

// authenticateWhitelistedHost is the Standalone fail-closed Host gate. The Host
// row is the only authority: it must exist, it must not be disabled, and the
// presented password must hash to the credential pinned at enrollment. An
// unknown Host, a revoked Host and a wrong credential are indistinguishable to
// the caller. Nothing is auto-created, so revoking a Host row immediately
// removes every way to re-authenticate.
func (s *Service) authenticateWhitelistedHost(ctx context.Context, hostID, password string) error {
	whitelist, ok := s.store.(HostWhitelistStore)
	if !ok {
		// A store that cannot prove the Host whitelist must never admit a Host.
		return ErrUnauthorized
	}
	credential, err := whitelist.StandaloneHostCredential(ctx, hostID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrUnauthorized
		}
		return fmt.Errorf("authenticate host: %w", mapStoreError(err))
	}
	if credential.DisabledAt != nil || len(credential.RelayCredentialHash) != sha256.Size {
		return ErrUnauthorized
	}
	if subtle.ConstantTimeCompare(HashToken(password), credential.RelayCredentialHash) != 1 {
		return ErrUnauthorized
	}
	return nil
}
