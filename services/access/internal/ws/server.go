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

	"github.com/gorilla/websocket"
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
}

// Defaults for the transport.
const (
	DefaultPingInterval        = 20 * time.Second
	DefaultIdleTimeout         = 60 * time.Second
	DefaultMaxConnectionsPerIP = 32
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
	upgrader      websocket.Upgrader
	messageID     atomic.Uint64
	connID        atomic.Uint64
	// epoch names this server process. Connection ids restart at boot, so the
	// pair is the stable identity for receipts and usage references.
	epoch string

	ipMu     sync.Mutex
	ips      map[string]int
	maxPerIP int
	// blocker reports whether one device or session principal is currently
	// blocked for quota reasons. A blocked principal is refused before the
	// upgrade; live connections are closed by the block push itself.
	blocker func(kind, id string) bool
}

// New validates the transport configuration.
func New(config Config, devices DeviceAuthenticator, hosts HostAuthenticator, logger *slog.Logger) (*Server, error) {
	if devices == nil {
		return nil, fmt.Errorf("%w: device authenticator is required", ErrNotConfigured)
	}
	if hosts == nil {
		return nil, fmt.Errorf("%w: host authenticator is required", ErrNotConfigured)
	}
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
	if logger == nil {
		logger = slog.Default()
	}
	raw := make([]byte, 8)
	if _, err := rand.Read(raw); err != nil {
		return nil, fmt.Errorf("%w: server epoch: %v", ErrNotConfigured, err)
	}
	server := &Server{
		config: config, authenticator: devices, hosts: hosts,
		registry: newRegistry(), logger: logger, ips: map[string]int{},
		maxPerIP: config.MaxConnectionsPerIP,
		epoch:    hex.EncodeToString(raw),
	}
	server.upgrader = websocket.Upgrader{
		ReadBufferSize:  4096,
		WriteBufferSize: 4096,
		Subprotocols:    []string{Subprotocol},
		// Authentication is a bearer header, never a cookie, so a browser
		// origin cannot add ambient credentials on its own.
		CheckOrigin: func(*http.Request) bool { return true },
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
	principal, err := s.authenticate(r)
	if err != nil {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}
	if s.Blocked(principal) {
		http.Error(w, "blocked", http.StatusForbidden)
		return
	}
	remote := clientIP(r)
	if !s.acquireIP(remote) {
		http.Error(w, "too many connections", http.StatusTooManyRequests)
		return
	}
	socket, err := s.upgrader.Upgrade(w, r, nil)
	if err != nil {
		s.releaseIP(remote)
		return
	}
	// The handler may run on an http.Server with read/write timeouts. Those
	// deadlines would otherwise kill a long-lived transport connection, so the
	// upgraded socket owns its own keepalive and idle timers.
	_ = socket.UnderlyingConn().SetDeadline(time.Time{})
	conn := newConn(s, principal, socket, remote, s.connID.Add(1), s.epoch)
	s.logger.Info("ws connection accepted",
		"kind", principal.Kind, "session", pseudonym(principal.SessionID),
		"device", pseudonym(principal.DeviceID), "host", pseudonym(principal.HostID))
	go conn.run()
}

// authenticate binds one handshake to a principal. Device permits and Host
// credentials are accepted only in the Authorization header.
func (s *Server) authenticate(r *http.Request) (Principal, error) {
	header := r.Header.Get("Authorization")
	if len(header) <= 7 || !strings.EqualFold(header[:7], "bearer ") {
		return Principal{}, ErrUnauthorized
	}
	token := strings.TrimSpace(header[7:])
	if token == "" {
		return Principal{}, ErrUnauthorized
	}
	if strings.HasPrefix(token, "host:") {
		return s.authenticateHost(r.Context(), token)
	}
	identity, err := s.authenticator.AuthenticateDeviceToken(r.Context(), token)
	if err != nil {
		return Principal{}, ErrUnauthorized
	}
	return Principal{Kind: KindDevice, DeviceID: identity.DeviceID, SessionID: identity.SessionID}, nil
}

func (s *Server) authenticateHost(ctx context.Context, token string) (Principal, error) {
	parts := strings.SplitN(token, ":", 3)
	if len(parts) != 3 || parts[1] == "" || parts[2] == "" {
		return Principal{}, ErrUnauthorized
	}
	hostID, credential := parts[1], parts[2]
	identity, err := s.hosts.AuthenticateBroker(ctx, "whalerein-host-"+hostID, "host:"+hostID, credential)
	if err != nil || identity.HostID != hostID {
		return Principal{}, ErrUnauthorized
	}
	return Principal{Kind: KindHost, HostID: hostID}, nil
}

func (s *Server) authorize(ctx context.Context, principal Principal, channel string) error {
	return authorizeChannel(ctx, s.authenticator, principal, channel)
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

func (s *Server) acquireIP(remote string) bool {
	if remote == "" {
		return true
	}
	s.ipMu.Lock()
	defer s.ipMu.Unlock()
	if s.ips[remote] >= s.maxPerIP {
		return false
	}
	s.ips[remote]++
	return true
}

func (s *Server) releaseIP(remote string) {
	if remote == "" {
		return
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
