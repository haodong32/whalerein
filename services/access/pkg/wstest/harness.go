// Package wstest is a public, test-only constructor for a real Access
// WebSocket endpoint.
//
// It exists so another Go module can exercise the production Access
// handshake without importing services/access/internal/* — Go permits that
// tree only to packages under services/access. Every runtime piece is the real
// one: the node-local SQLite store and its migrations, external-mode permit
// verification against the pinned trust keys, and the production WebSocket
// transport. Only the durable enrollment/pairing plumbing that an ordinary
// handshake does not touch is replaced with explicit refusals.
//
// This package is NOT for production use. Do not import it from a server,
// CLI or library; it opens a local database, starts a listener and is free to
// change with the test fixtures it serves.
package wstest

import (
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"strings"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// Trust is the pinned issuer configuration the production permit verifier
// consumes. It is an alias for the internal type so a caller outside
// services/access can build the value through this package without importing
// the internal tree.
type Trust = external.Trust

// VerificationKey is one pinned issuer key with its validity window.
type VerificationKey = external.VerificationKey

// Options declares the real endpoint under test.
//
// DatabasePath must name a local SQLite file the caller owns; the harness never
// creates or deletes it. Trust is the pinned Cloud issuer configuration the
// production verifier consumes. Environment and AuthorityRevision, when set,
// override the matching Trust fields so a test can keep one key set and vary
// only the session scope. AuthorizedHosts maps a Device ID to the Host IDs its
// session may bind at the handshake (?host_id=...) and on device channels; a
// nil map falls back to the durable AdmissionGrantFor/DeviceSessionAllowsHost
// path.
type Options struct {
	DatabasePath      string
	Trust             Trust
	Environment       string
	AuthorityRevision string
	AuthorizedHosts   map[string][]string
}

// storePort is the narrow durable surface the harness reads. *store.Store
// implements it; the seam exists so the test suite can force a store failure
// without a second database implementation.
type storePort interface {
	AdmitDeviceSession(context.Context, store.DeviceSession, time.Time) error
	DeviceSessionByCredential(context.Context, []byte, time.Time) (store.DeviceSession, error)
	ActiveDeviceSession(context.Context, string, time.Time) (store.DeviceSession, error)
	DeviceSessionAllowsHost(context.Context, store.DeviceSession, string) (bool, error)
	AdmissionGrantFor(context.Context, string, string) (store.AdmissionGrant, error)
	HostRelayCredential(context.Context, string) (store.EnrollmentCredential, error)
	EnsureHost(context.Context, string) (store.Host, error)
	Close()
}

// Harness is one running Access endpoint backed by a real SQLite store and the
// real WebSocket transport.
type Harness struct {
	store    storePort
	external *external.Service
	server   *ws.Server
	listener net.Listener
	url      string
	cancel   context.CancelFunc
	logger   *slog.Logger

	closeOnce sync.Once

	mu       sync.Mutex
	ended    map[string]bool
	hosts    map[string]map[string]bool
	fallback bool
	now      func() time.Time
}

// New opens DatabasePath, applies the node migrations, wires the production
// external/permit and WebSocket services and starts listening on a loopback
// port. The caller must Close it.
func New(opts Options) (*Harness, error) {
	if strings.TrimSpace(opts.DatabasePath) == "" {
		return nil, errors.New("wstest: DatabasePath is required")
	}
	if strings.Contains(opts.DatabasePath, "://") {
		return nil, errors.New("wstest: DatabasePath must be a local SQLite path")
	}
	if opts.Trust.Issuer == "" || opts.Trust.ServiceIdentity == "" {
		return nil, errors.New("wstest: Trust must pin the issuer and service identity")
	}
	trust := opts.Trust
	if opts.Environment != "" {
		trust.SessionEnvironment = opts.Environment
	}
	if opts.AuthorityRevision != "" {
		trust.SessionAuthorityRevision = opts.AuthorityRevision
	}
	if trust.SessionEnvironment == "" {
		return nil, errors.New("wstest: the session environment is required")
	}
	if trust.SessionAuthorityRevision == "" {
		return nil, errors.New("wstest: the session authority revision is required")
	}

	ctx := context.Background()
	data, err := store.Open(ctx, opts.DatabasePath)
	if err != nil {
		return nil, fmt.Errorf("wstest: open store: %w", err)
	}
	if err := data.MigrateSQLite(ctx); err != nil {
		data.Close()
		return nil, fmt.Errorf("wstest: migrate store: %w", err)
	}

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		data.Close()
		return nil, fmt.Errorf("wstest: listen: %w", err)
	}
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	server, err := ws.NewUnbound(ws.Config{}, logger)
	if err != nil {
		_ = listener.Close()
		data.Close()
		return nil, fmt.Errorf("wstest: build transport: %w", err)
	}

	h := &Harness{
		store:    data,
		server:   server,
		listener: listener,
		url:      "ws://" + listener.Addr().String() + "/v1/ws",
		logger:   logger,
		ended:    map[string]bool{},
		now:      func() time.Time { return time.Now().UTC() },
	}
	if opts.AuthorizedHosts != nil {
		h.hosts = make(map[string]map[string]bool, len(opts.AuthorizedHosts))
		for deviceID, hostIDs := range opts.AuthorizedHosts {
			allowed := make(map[string]bool, len(hostIDs))
			for _, hostID := range hostIDs {
				allowed[hostID] = true
			}
			h.hosts[deviceID] = allowed
		}
	} else {
		h.fallback = true
	}

	service, err := external.New(external.Dependencies{
		Trust:       trust,
		Store:       data,
		WSURL:       h.url,
		NodeID:      "wstest-node",
		Incarnation: "wstest-incarnation",
		// Enrollment, pairing and removal are outside a handshake. They are
		// wired to explicit refusals so a test cannot accidentally exercise an
		// unimplemented durable path.
		HostEnforcer:          refusingHostEnforcer{},
		DevicePairing:         refusingDevicePairing{},
		DeviceGrants:          data,
		DeviceEnforcer:        noopDeviceEnforcer{},
		HostClientGrants:      data,
		HostClientProbe:       server,
		HostPresence:          server,
		DeviceSessions:        data,
		DeviceSessionEnforcer: server,
		RequireDeviceSession:  true,
	})
	if err != nil {
		_ = listener.Close()
		data.Close()
		return nil, fmt.Errorf("wstest: build external service: %w", err)
	}
	h.external = service

	server.SetAuthenticators(authenticator{harness: h}, authenticator{harness: h})
	if err := server.BindHandlers(ctx, ws.Handlers{}); err != nil {
		_ = listener.Close()
		data.Close()
		return nil, fmt.Errorf("wstest: bind handlers: %w", err)
	}
	runCtx, cancel := context.WithCancel(ctx)
	h.cancel = cancel
	go func() {
		if err := server.Serve(runCtx, listener); err != nil {
			h.logger.Warn("wstest transport stopped", "error", err.Error())
		}
	}()
	return h, nil
}

// URL is the dial target, for example ws://127.0.0.1:54321/v1/ws. It is plain
// ws:// because the harness listens on loopback without TLS.
func (h *Harness) URL() string {
	if h == nil {
		return ""
	}
	return h.url
}

// AdmitPermit verifies one signed device_session permit with the production
// verifier and persists its local admission record. The handshake can succeed
// only after this call (or an equivalent first presentation).
func (h *Harness) AdmitPermit(token string) error {
	if h == nil {
		return errors.New("wstest: nil harness")
	}
	permission, err := h.external.VerifySessionPermit(token, h.now())
	if err != nil {
		return fmt.Errorf("wstest: verify permit: %w", err)
	}
	if err := h.store.AdmitDeviceSession(context.Background(), permission, h.now()); err != nil {
		return fmt.Errorf("wstest: admit device session: %w", err)
	}
	return nil
}

// EndSession applies the durable session fence and closes every live socket
// bound to the session with the transport's revocation close code (4403).
func (h *Harness) EndSession(sessionID string) error {
	if h == nil {
		return errors.New("wstest: nil harness")
	}
	if strings.TrimSpace(sessionID) == "" {
		return errors.New("wstest: session id is required")
	}
	h.mu.Lock()
	h.ended[sessionID] = true
	h.mu.Unlock()
	if err := h.external.RevokeDeviceSession(context.Background(), sessionID, 1); err != nil {
		return fmt.Errorf("wstest: end session: %w", err)
	}
	return nil
}

// Close stops the listener and closes the store. It is idempotent.
func (h *Harness) Close() {
	if h == nil {
		return
	}
	h.closeOnce.Do(func() {
		if h.cancel != nil {
			h.cancel()
		}
		if h.listener != nil {
			_ = h.listener.Close()
		}
		if h.store != nil {
			h.store.Close()
		}
	})
}

// authenticator adapts the harness to the transport's identity interfaces. It
// is unexported so Harness keeps the small test-facing API.
type authenticator struct{ harness *Harness }

// AuthenticateDeviceToken implements ws.DeviceAuthenticator with the same
// steps as cmd/server: verify the signed permit, cache the verified claims once
// and refuse a session the local fence already ended.
func (a authenticator) AuthenticateDeviceToken(ctx context.Context, token string) (ws.DeviceIdentity, error) {
	h := a.harness
	if strings.TrimSpace(token) == "" {
		return ws.DeviceIdentity{}, ws.ErrUnauthorized
	}
	permission, err := h.external.VerifySessionPermit(token, h.now())
	if err != nil {
		return ws.DeviceIdentity{}, ws.ErrUnauthorized
	}
	if h.endedSession(permission.ID) {
		return ws.DeviceIdentity{}, ws.ErrUnauthorized
	}
	current, err := h.store.DeviceSessionByCredential(ctx, permission.CredentialHash, h.now())
	if err != nil && !errors.Is(err, store.ErrNotFound) {
		if errors.Is(err, store.ErrPairingFenced) || errors.Is(err, store.ErrDeviceSessionEnded) {
			return ws.DeviceIdentity{}, ws.ErrUnauthorized
		}
		return ws.DeviceIdentity{}, ws.ErrUnavailable
	}
	if err != nil || current.ID != permission.ID || current.DeviceID != permission.DeviceID ||
		current.Revision != permission.Revision {
		if err := h.store.AdmitDeviceSession(ctx, permission, h.now()); err != nil {
			if errors.Is(err, store.ErrPairingFenced) || errors.Is(err, store.ErrDeviceSessionEnded) ||
				errors.Is(err, store.ErrNotFound) {
				return ws.DeviceIdentity{}, ws.ErrUnauthorized
			}
			return ws.DeviceIdentity{}, ws.ErrUnavailable
		}
	}
	return ws.DeviceIdentity{
		DeviceID:  permission.DeviceID,
		SessionID: permission.ID,
		ExpiresAt: permission.ExpiresAt,
	}, nil
}

// AuthorizeHost implements ws.DeviceAuthenticator. It requires a live admitted
// session for the principal, then either the explicit Options.AuthorizedHosts
// grant or, when that map is nil, the durable managed-session grant path the
// production auth service uses.
func (a authenticator) AuthorizeHost(ctx context.Context, identity ws.DeviceIdentity, hostID string) error {
	h := a.harness
	if hostID == "" || identity.DeviceID == "" {
		return ws.ErrForbidden
	}
	if h.endedSession(identity.SessionID) {
		return ws.ErrForbidden
	}
	permission, err := h.store.ActiveDeviceSession(ctx, identity.SessionID, h.now())
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ws.ErrForbidden
		}
		return ws.ErrUnavailable
	}
	if permission.DeviceID != identity.DeviceID {
		return ws.ErrForbidden
	}
	if !h.fallback {
		if h.hostAllowed(identity.DeviceID, hostID) {
			return nil
		}
		return ws.ErrForbidden
	}
	allowed, err := h.store.DeviceSessionAllowsHost(ctx, permission, hostID)
	if err != nil {
		return ws.ErrUnavailable
	}
	if !allowed {
		return ws.ErrForbidden
	}
	grant, err := h.store.AdmissionGrantFor(ctx, hostID, identity.DeviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ws.ErrForbidden
		}
		return ws.ErrUnavailable
	}
	if !grant.Active {
		return ws.ErrForbidden
	}
	return nil
}

// AuthenticateHost implements ws.HostAuthenticator with the same per-enrollment
// credential check as cmd/server. A Host without a durable enrollment is
// refused; the harness never falls back to a shared provisioning token.
func (a authenticator) AuthenticateHost(ctx context.Context, hostID, credential string) (ws.HostIdentity, error) {
	h := a.harness
	if hostID == "" || credential == "" {
		return ws.HostIdentity{}, ws.ErrUnauthorized
	}
	enrollment, err := h.store.HostRelayCredential(ctx, hostID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ws.HostIdentity{}, ws.ErrUnauthorized
		}
		return ws.HostIdentity{}, ws.ErrUnavailable
	}
	if enrollment.DisabledAt != nil || enrollment.State == "enrollment_disabled" {
		return ws.HostIdentity{}, ws.ErrUnauthorized
	}
	presented := sha256.Sum256([]byte(credential))
	if len(enrollment.RelayCredentialHash) != sha256.Size ||
		subtle.ConstantTimeCompare(presented[:], enrollment.RelayCredentialHash) != 1 {
		return ws.HostIdentity{}, ws.ErrUnauthorized
	}
	if _, err := h.store.EnsureHost(ctx, hostID); err != nil {
		return ws.HostIdentity{}, ws.ErrUnavailable
	}
	return ws.HostIdentity{HostID: hostID}, nil
}

func (h *Harness) endedSession(sessionID string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.ended[sessionID]
}

func (h *Harness) hostAllowed(deviceID, hostID string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.hosts[deviceID][hostID]
}

// refusingHostEnforcer and refusingDevicePairing keep the non-handshake
// external paths honest: a test that reaches them gets a typed refusal rather
// than a silent success.
type refusingHostEnforcer struct{}

func (refusingHostEnforcer) DisableHostScope(context.Context, store.RevocationScope) (store.EnforcementReceipt, error) {
	return store.EnforcementReceipt{}, errors.New("wstest: host removal is not wired")
}

type refusingDevicePairing struct{}

func (refusingDevicePairing) ClaimCloud(context.Context, *whalereinv1.PairingClaimRequest, pairing.CloudScope) (*whalereinv1.PairingClaimResponse, error) {
	return nil, errors.New("wstest: device pairing is not wired")
}

// noopDeviceEnforcer accepts a revocation scope without live connections,
// which is correct for a harness whose only sockets are test sockets.
type noopDeviceEnforcer struct{}

func (noopDeviceEnforcer) EnforceRevocationScope(context.Context, store.RevocationScope) (store.EnforcementReceipt, error) {
	return store.EnforcementReceipt{}, nil
}
