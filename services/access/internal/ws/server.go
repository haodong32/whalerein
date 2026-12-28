package ws

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
)

// Config bounds the WebSocket transport.
type Config struct {
	// Listen is the public listener address. An empty value disables the
	// transport, which is how a node without WebSocket wiring stays explicit.
	Listen string
	// MaxFrame bounds one binary frame in bytes.
	MaxFrame int
	// PingInterval is the keepalive period; IdleTimeout closes a peer that has
	// not answered within it.
	PingInterval time.Duration
	IdleTimeout  time.Duration
	// MaxConnectionsPerIP bounds one source address.
	MaxConnectionsPerIP int
	// MaxConnectionsPerPrincipal bounds concurrent sockets for one device
	// session or Host. It is independent of the source address, so a shared
	// ingress address cannot turn the IP cap into a global cap.
	MaxConnectionsPerPrincipal int
	// ClientIP resolves the peer address. A deployment behind a trusted
	// ingress supplies a proxy-aware resolver; the default uses RemoteAddr.
	ClientIP func(*http.Request) string
}

// Defaults for the transport.
const (
	// HostOnlineHeader carries the bound Host's presence ("1" online, "0"
	// offline) on the 101 Switching Protocols response for a bound Device
	// handshake. Reading it from the upgrade response lets the client project
	// an offline Hub before its first frame arrives, avoiding a transient
	// "connected" flash between upgrade and the sequenced presence snapshot.
	HostOnlineHeader                  = "X-WhaleRein-Host-Online"
	DefaultPingInterval               = 20 * time.Second
	DefaultIdleTimeout                = 60 * time.Second
	DefaultMaxConnectionsPerIP        = 32
	DefaultMaxConnectionsPerPrincipal = 8
)

// ErrNotConfigured reports a transport without the required dependencies.
var ErrNotConfigured = errors.New("ws: transport is not configured")

// Server accepts authenticated WebSocket connections and routes frames.
type Server struct {
	config        Config
	authenticator DeviceAuthenticator
	hosts         HostAuthenticator
	registry      *Registry
	logger        *slog.Logger
	messageID     atomic.Uint64
	connID        atomic.Uint64
	// epoch names this server process. Connection ids restart at boot, so the
	// pair is the stable identity for receipts and usage references.
	epoch string

	ipMu       sync.Mutex
	ips        map[string]int
	maxPerIP   int
	maxPerPrin int
	prinMu     sync.Mutex
	prins      map[string]int
	// hostGrants gates Host subscriptions to per-device presence lanes. A nil
	// checker denies those subscriptions.
	hostGrants HostDeviceGrants
	// blocker is an optional additional quota block gate (tests/custom sinks).
	blocker func(kind, id string) bool
	// blocks is the built-in in-process quota block set.
	blocks blockSet
	// relay holds the in-process application routing state (handlers, transient
	// waiters, readiness work pool, transport budget).
	relay *relayState
	now   func() time.Time
}

// New validates the transport configuration.
func New(config Config, devices DeviceAuthenticator, hosts HostAuthenticator, logger *slog.Logger) (*Server, error) {
	if devices == nil {
		return nil, fmt.Errorf("%w: device authenticator is required", ErrNotConfigured)
	}
	if hosts == nil {
		return nil, fmt.Errorf("%w: host authenticator is required", ErrNotConfigured)
	}
	return newServer(config, devices, hosts, logger)
}

// NewUnbound constructs a Server whose authenticators will be attached before
// Serve/Handler accepts traffic. This breaks the startup wiring cycle between
// auth (which needs transport presence/publish) and the WebSocket server.
func NewUnbound(config Config, logger *slog.Logger) (*Server, error) {
	return newServer(config, nil, nil, logger)
}

// SetAuthenticators installs the device and host authenticators before the
// server starts accepting connections.
func (s *Server) SetAuthenticators(devices DeviceAuthenticator, hosts HostAuthenticator) {
	if s == nil {
		return
	}
	s.authenticator = devices
	s.hosts = hosts
}

func newServer(config Config, devices DeviceAuthenticator, hosts HostAuthenticator, logger *slog.Logger) (*Server, error) {
	if config.MaxFrame <= 0 {
		config.MaxFrame = MaxFrameSize
	}
	if config.MaxFrame > MaxFrameSize {
		return nil, fmt.Errorf("%w: max frame exceeds %d", ErrNotConfigured, MaxFrameSize)
	}
	if config.PingInterval <= 0 {
		config.PingInterval = DefaultPingInterval
	}
	if config.IdleTimeout <= 0 {
		config.IdleTimeout = DefaultIdleTimeout
	}
	if config.IdleTimeout <= config.PingInterval {
		return nil, fmt.Errorf("%w: idle timeout must exceed the ping interval", ErrNotConfigured)
	}
	if config.MaxConnectionsPerIP <= 0 {
		config.MaxConnectionsPerIP = DefaultMaxConnectionsPerIP
	}
	if config.MaxConnectionsPerPrincipal <= 0 {
		config.MaxConnectionsPerPrincipal = DefaultMaxConnectionsPerPrincipal
	}
	if config.ClientIP == nil {
		config.ClientIP = clientIP
	}
	if logger == nil {
		logger = slog.Default()
	}
	raw := make([]byte, 8)
	if _, err := rand.Read(raw); err != nil {
		return nil, fmt.Errorf("%w: server epoch: %v", ErrNotConfigured, err)
	}
	server := &Server{
		config: config, authenticator: devices, hosts: hosts,
		registry: newRegistry(), logger: logger, ips: map[string]int{}, prins: map[string]int{},
		maxPerIP:   config.MaxConnectionsPerIP,
		maxPerPrin: config.MaxConnectionsPerPrincipal,
		epoch:      hex.EncodeToString(raw),
		relay:      newRelayState(logger),
		now:        func() time.Time { return time.Now().UTC() },
	}
	return server, nil
}

// Registry exposes the live routing table for presence and revocation kicks.
func (s *Server) Registry() *Registry { return s.registry }

// Handler returns the public WebSocket endpoint.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/v1/ws", s.handle)
	return mux
}

func (s *Server) handle(w http.ResponseWriter, r *http.Request) {
	if !hasSubprotocol(r) {
		http.Error(w, "subprotocol "+Subprotocol+" is required", http.StatusBadRequest)
		return
	}
	// Reserve the per-IP slot before authentication so unauthenticated handshake
	// floods cannot bypass the IP cap.
	remote := s.config.ClientIP(r)
	if !s.acquireIP(remote) {
		http.Error(w, "too many connections", http.StatusTooManyRequests)
		return
	}
	// Capture the revocation epoch before authentication. A revocation or
	// enforcement action that lands before this connection registers moves
	// the epoch and makes its admission fail closed, so a handshake that
	// authenticated against the pre-revocation state cannot join the revoked
	// scope.
	handshakeEpoch := s.registry.revocationEpoch()
	principal, permitExpiry, err := s.authenticate(r)
	if err != nil {
		s.releaseIP(remote)
		status := http.StatusUnauthorized
		switch {
		case errors.Is(err, ErrForbidden):
			status = http.StatusForbidden
		case errors.Is(err, ErrUnavailable):
			status = http.StatusServiceUnavailable
		}
		http.Error(w, http.StatusText(status), status)
		return
	}
	if s.Blocked(principal) {
		s.releaseIP(remote)
		// A quota block is cost protection, not a credential failure: 429 is
		// retryable and keeps the client's pairing and grants. A 403 here would
		// be classified as a terminal credential rejection.
		http.Error(w, "quota blocked", http.StatusTooManyRequests)
		return
	}
	// Reserve the principal slot before the upgrade so concurrent handshakes
	// cannot exceed the cap; a shared ingress address therefore never turns the
	// per-IP bound into a node-wide bound.
	if !s.acquirePrincipal(principal) {
		s.releaseIP(remote)
		http.Error(w, "too many connections for this principal", http.StatusTooManyRequests)
		return
	}
	// Carry the bound Host's current presence on the 101 response so the client
	// knows before reading its first frame whether the Hub is already offline.
	// conn.run still pushes the sequenced presence snapshot after registration
	// to close any transition that races the upgrade itself.
	if principal.Kind == KindDevice && principal.HostID != "" {
		if s.registry.HostOnline(principal.HostID) {
			w.Header().Set(HostOnlineHeader, "1")
		} else {
			w.Header().Set(HostOnlineHeader, "0")
		}
	}
	// Authentication is a bearer header, so a browser origin never grants
	// authority and a permissive origin check is safe. Do not reuse this
	// transport with cookie authentication without an origin allow-list.
	socket, err := websocket.Accept(w, r, &websocket.AcceptOptions{
		Subprotocols:       []string{Subprotocol},
		InsecureSkipVerify: true,
	})
	if err != nil {
		s.releaseIP(remote)
		s.releasePrincipal(principal)
		return
	}
	conn := newConn(s, principal, socket, remote, s.connID.Add(1), s.epoch, permitExpiry, handshakeEpoch)
	s.logger.Info("ws connection accepted",
		"kind", principal.Kind, "session", pseudonym(principal.SessionID),
		"device", pseudonym(principal.DeviceID), "host", pseudonym(principal.HostID))
	go conn.run()
}

// authenticate binds one handshake to a principal. Device permits and Host
// credentials are accepted only in the Authorization header.
func (s *Server) authenticate(r *http.Request) (Principal, time.Time, error) {
	header := r.Header.Get("Authorization")
	if len(header) <= 7 || !strings.EqualFold(header[:7], "bearer ") {
		return Principal{}, time.Time{}, ErrUnauthorized
	}
	token := strings.TrimSpace(header[7:])
	if token == "" {
		return Principal{}, time.Time{}, ErrUnauthorized
	}
	if strings.HasPrefix(token, "host:") {
		principal, err := s.authenticateHost(r.Context(), token)
		return principal, time.Time{}, err
	}
	identity, err := s.authenticator.AuthenticateDeviceToken(r.Context(), token)
	if err != nil {
		return Principal{}, time.Time{}, err
	}
	// Channel names embed both identifiers. Refuse a credential that cannot be
	// routed instead of admitting a connection whose channels can never parse.
	if !identifier.ValidDeviceID(identity.DeviceID) {
		return Principal{}, time.Time{}, ErrUnauthorized
	}
	hostID := strings.TrimSpace(r.URL.Query().Get("host_id"))
	if hostID != "" {
		if !identifier.ValidHostID(hostID) {
			return Principal{}, time.Time{}, ErrForbidden
		}
		if err := s.authenticator.AuthorizeHost(r.Context(), identity, hostID); err != nil {
			return Principal{}, time.Time{}, err
		}
	}
	return Principal{Kind: KindDevice, DeviceID: identity.DeviceID, SessionID: identity.SessionID,
		HostID: hostID, ExpiresAt: identity.ExpiresAt}, identity.ExpiresAt, nil
}

func (s *Server) authenticateHost(ctx context.Context, token string) (Principal, error) {
	parts := strings.SplitN(token, ":", 3)
	if len(parts) != 3 || parts[1] == "" || parts[2] == "" {
		return Principal{}, ErrUnauthorized
	}
	hostID, credential := parts[1], parts[2]
	// Host ids may not contain ":" because this bearer splits on the first two
	// colons; reject any other out-of-contract identity before touching the
	// authority store.
	if !identifier.ValidHostID(hostID) {
		return Principal{}, ErrUnauthorized
	}
	identity, err := s.hosts.AuthenticateHost(ctx, hostID, credential)
	if err != nil {
		if errors.Is(err, ErrUnavailable) {
			return Principal{}, ErrUnavailable
		}
		return Principal{}, ErrUnauthorized
	}
	if identity.HostID != hostID {
		return Principal{}, ErrUnauthorized
	}
	return Principal{Kind: KindHost, HostID: hostID}, nil
}

func (s *Server) authorize(ctx context.Context, principal Principal, channel string, direction Direction) error {
	if s.hostGrants != nil {
		return authorizeChannel(ctx, s.authenticator, principal, channel, direction, s.hostGrants)
	}
	return authorizeChannel(ctx, s.authenticator, principal, channel, direction)
}

func (s *Server) nextMessageID() uint64 { return s.messageID.Add(1) }

// Serve accepts connections until the context ends or the listener fails.
func (s *Server) Serve(ctx context.Context, listener net.Listener) error {
	server := &http.Server{
		Handler:           s.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
	}
	stop := context.AfterFunc(ctx, func() {
		shutdown, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = server.Shutdown(shutdown)
	})
	defer stop()
	if err := server.Serve(listener); err != nil && !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

// unknownClientBucket is the shared admission bucket for a connection whose
// address cannot be resolved. It fails closed: with a trusted proxy that sends
// no usable header every such peer shares one bucket instead of escaping the
// per-address bound.
const unknownClientBucket = "unknown"

func (s *Server) acquireIP(remote string) bool {
	if remote == "" {
		remote = unknownClientBucket
	}
	s.ipMu.Lock()
	defer s.ipMu.Unlock()
	if s.ips[remote] >= s.maxPerIP {
		return false
	}
	s.ips[remote]++
	return true
}

// principalKey identifies one admission bucket from the authenticated identity.
// A Device is bucketed by its device and App session, never by the Host it
// selected with ?host_id=, so a workspace-wide permit cannot open the cap
// again for every Host it binds to. A Host is bucketed by its Host id.
func principalKey(principal Principal) string {
	switch principal.Kind {
	case KindHost:
		return string(KindHost) + "\x00" + principal.HostID
	case KindDevice:
		return string(KindDevice) + "\x00" + principal.DeviceID + "\x00" + principal.SessionID
	default:
		return string(principal.Kind)
	}
}

func (s *Server) acquirePrincipal(principal Principal) bool {
	key := principalKey(principal)
	s.prinMu.Lock()
	defer s.prinMu.Unlock()
	if s.prins[key] >= s.maxPerPrin {
		return false
	}
	s.prins[key]++
	return true
}

func (s *Server) releasePrincipal(principal Principal) {
	key := principalKey(principal)
	s.prinMu.Lock()
	defer s.prinMu.Unlock()
	if s.prins[key] > 1 {
		s.prins[key]--
		return
	}
	delete(s.prins, key)
}

func (s *Server) releaseIP(remote string) {
	if remote == "" {
		remote = unknownClientBucket
	}
	s.ipMu.Lock()
	defer s.ipMu.Unlock()
	if s.ips[remote] > 0 {
		s.ips[remote]--
	}
	if s.ips[remote] == 0 {
		delete(s.ips, remote)
	}
}

func hasSubprotocol(r *http.Request) bool {
	for _, header := range r.Header.Values("Sec-WebSocket-Protocol") {
		for _, value := range strings.Split(header, ",") {
			if strings.TrimSpace(value) == Subprotocol {
				return true
			}
		}
	}
	return false
}

func clientIP(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}

// pseudonym keeps logs free of raw session, device and Host identifiers.
func pseudonym(value string) string {
	if value == "" {
		return ""
	}
	sum := sha256.Sum256([]byte("ws:" + value))
	return hex.EncodeToString(sum[:6])
}

var _ = time.Second
