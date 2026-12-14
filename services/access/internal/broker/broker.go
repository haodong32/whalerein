// Package broker owns transport callbacks, presence and event routing for
// WhaleRein Access. The WebSocket server is the only data plane; this package
// routes messages to and from it in process.
//
// The package never imports the auth package. Authentication and ACL decisions
// are injected by cmd/server, which keeps database-derived authorization out
// of the transport layer.
package broker

import (
	"context"
	"errors"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// ErrUnavailable is returned when the Access transport session is down.
var ErrUnavailable = errors.New("broker unavailable")

// ErrTimeout is returned when a transient host result does not arrive.
var ErrTimeout = errors.New("broker result timeout")

// ErrPublishNotAcknowledged reports a reliable publish whose target subscriber
// never acknowledged the delivery. The relay treats "published" as
// "acknowledged by the peer", so callers must retry or record a failure.
var ErrPublishNotAcknowledged = errors.New("broker: reliable publish was not acknowledged")

// ResultHandler consumes a permanent HostResult (a request status copy).
type ResultHandler func(ctx context.Context, hostID string, result *whalereinv1.HostResult) error

// EventHandler consumes a control EventEnvelope payload published by a host.
type EventHandler func(ctx context.Context, hostID string, payload []byte) error

// QueryHandler admits deadline-bound device queries and completes their
// transient waiters. It is implemented by services/access/internal/query.
type QueryHandler interface {
	Admit(ctx context.Context, message Message) error
	Complete(ctx context.Context, hostID string, message Message) bool
	CancelConnection(ref ConnectionRef)
	CancelAll()
}

// SelfStatusHandler completes the bounded self-status bootstrap exchange. It is
// implemented by services/access/internal/selfstatus and never persists a row.
type SelfStatusHandler interface {
	Complete(ctx context.Context, hostID string, result *whalereinv1.HostResult) bool
}

// RequestLaneHandler serves the durable request lane over WebSocket. It
// authorizes with Message.Publisher (never the channel segment) and publishes
// its replies on the server-only receipt/state/heartbeat-ack lanes.
type RequestLaneHandler interface {
	Submit(ctx context.Context, message Message)
	State(ctx context.Context, message Message)
	Renew(ctx context.Context, message Message)
}

// ReadyHandler runs host readiness work (revocation replay and route
// attachment). It receives the validated HostReady body.
type ReadyHandler func(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error

// HostKeyHandler stores the Ed25519 public key carried by HostReady.
type HostKeyHandler func(ctx context.Context, hostID string, publicKey []byte) error

// DeviceHosts resolves a device to every host holding a live grant. Presence
// events are scoped per authorized host; a device id never implies a host.
type DeviceHosts func(ctx context.Context, deviceID string) ([]string, error)

// Dependencies wires a broker service.
type Dependencies struct {
	Config      config.BrokerConfig
	Transport   config.TransportEffective
	Presence    *Presence
	Connector   Connector
	DeviceHosts DeviceHosts
	Receivers   *ReceiverBudgets
	Stager      PayloadStager
	Metrics     *diagnostics.Metrics
	Masker      *diagnostics.Masker
	Logger      *slog.Logger
	Observation *observation.Sink
}

// Service owns the Access transport session and routes inbound messages.
type Service struct {
	cfg         config.BrokerConfig
	transport   config.TransportEffective
	presence    *Presence
	connector   Connector
	wsTransport *ws.Server
	blocks      blockSet
	receivers   *ReceiverBudgets
	deviceHosts DeviceHosts
	metrics     *diagnostics.Metrics
	masker      *diagnostics.Masker
	logger      *slog.Logger
	observation *observation.Sink

	advertisedMu sync.Mutex
	advertised   map[string]string

	handlers atomic.Pointer[Handlers]

	readyWorkMu     sync.Mutex
	readyWorkClosed bool
	readyWork       sync.WaitGroup
	readyWorkSlots  chan struct{}

	sessionMu sync.RWMutex
	session   Session
	connected bool

	transientMu sync.Mutex
	transient   map[string]chan *whalereinv1.HostResult

	runCtxMu sync.RWMutex
	runCtx   context.Context

	now func() time.Time
}

// New constructs the outbound broker service. BindHandlers completes inbound wiring.
func New(deps Dependencies) (*Service, error) {
	if deps.Connector == nil {
		return nil, errors.New("broker: connector is required")
	}
	if deps.Presence == nil {
		return nil, errors.New("broker: presence is required")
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
	if deps.Transport.EnvelopeBytes == 0 {
		deps.Transport = config.DefaultTransportEffective()
	}
	receivers := deps.Receivers
	if receivers == nil {
		receivers = NewReceiverBudgets()
	}
	service := &Service{
		cfg:            deps.Config,
		transport:      deps.Transport,
		presence:       deps.Presence,
		connector:      deps.Connector,
		receivers:      receivers,
		deviceHosts:    deps.DeviceHosts,
		metrics:        deps.Metrics,
		masker:         deps.Masker,
		logger:         deps.Logger,
		observation:    deps.Observation,
		transient:      make(map[string]chan *whalereinv1.HostResult),
		advertised:     map[string]string{},
		readyWorkSlots: make(chan struct{}, 32),
		now:            func() time.Time { return time.Now().UTC() },
	}
	if registrar, ok := deps.Connector.(interface{ SetReceiverBudgets(*ReceiverBudgets) }); ok {
		registrar.SetReceiverBudgets(receivers)
	}
	if deps.Stager != nil {
		if registrar, ok := deps.Connector.(interface{ SetPayloadStager(PayloadStager) }); ok {
			registrar.SetPayloadStager(deps.Stager)
		}
	}
	deps.Presence.onEpochChange = func() {
		service.receivers.reset()
		service.advertisedMu.Lock()
		clear(service.advertised)
		service.advertisedMu.Unlock()
	}
	deps.Presence.SetConnectionClosedHandler(service.handleDeviceOffline)
	return service, nil
}

// Handlers collects inbound dispatch callbacks so the completed application
// graph is installed atomically before message processing starts.
type Handlers struct {
	Result      ResultHandler
	Event       EventHandler
	Query       QueryHandler
	RequestLane RequestLaneHandler
	SelfStatus  SelfStatusHandler
	Ready       ReadyHandler
	VerifyReady ReadyHandler
	RememberKey HostKeyHandler
	Connected   func(context.Context) error
}

// BindHandlers installs the broker's immutable inbound dispatch once. The
// other services can first depend on the broker's outbound publishing methods.
func (s *Service) BindHandlers(handlers Handlers) error {
	if !s.handlers.CompareAndSwap(nil, &handlers) {
		return errors.New("broker: handlers already bound")
	}
	return nil
}

var emptyHandlers Handlers

func (s *Service) inbound() *Handlers {
	if handlers := s.handlers.Load(); handlers != nil {
		return handlers
	}
	return &emptyHandlers
}

// SetPayloadStager installs the temporary ciphertext staging seam. It is
// optional: without it an oversized hop fails explicitly before publish.
func (s *Service) SetPayloadStager(stager PayloadStager) {
	if registrar, ok := s.connector.(interface{ SetPayloadStager(PayloadStager) }); ok {
		registrar.SetPayloadStager(stager)
	}
}

// Presence returns the broker-derived presence source.
func (s *Service) Presence() *Presence { return s.presence }

// Receivers returns the authenticated receive-advertisement registry.
func (s *Service) Receivers() *ReceiverBudgets { return s.receivers }

// handleNotification applies one ordered broker connection notification and
// invalidates the receive advertisement of a superseded connection before any
// delayed readiness proof can arrive.
func (s *Service) handleNotification(notification *Notification) {
	s.presence.HandleNotification(notification)
	if notification == nil {
		return
	}
	online := notification.Event == "connected"
	s.observeConnectionNotice(notification, online)
	switch notification.Kind {
	case "host":
		if notification.HostID != "" {
			s.receivers.NoteConnection(receiverRoute{kind: "host", hostID: notification.HostID}, notification.ConnID, notification.ClientID, online)
		}
	case "device", "session":
		if notification.DeviceID != "" {
			s.receivers.NoteConnection(receiverRoute{kind: "device", deviceID: notification.DeviceID}, notification.ConnID, notification.ClientID, online)
		}

	}
}

// Ready reports whether Access has an established, subscribed WebSocket session.
func (s *Service) Ready() bool {
	s.sessionMu.RLock()
	defer s.sessionMu.RUnlock()
	return s.connected
}

// Run maintains one transport session, retrying with capped exponential
// backoff until ctx is cancelled.
func (s *Service) Run(ctx context.Context) error {
	defer s.waitForReadinessWork()
	s.runCtxMu.Lock()
	s.runCtx = ctx
	s.runCtxMu.Unlock()

	const reconnectMin = 500 * time.Millisecond
	const maxBackoff = 30 * time.Second
	backoff := reconnectMin
	for {
		if ctx.Err() != nil {
			return nil
		}
		session, err := s.connector.Connect(ctx)
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			s.logger.Warn("transport connect failed", "retry_in_ms", backoff.Milliseconds(), "error", err.Error())
			if !sleepContext(ctx, backoff) {
				return nil
			}
			backoff *= 2
			if backoff > maxBackoff {
				backoff = maxBackoff
			}
			continue
		}
		subscribeCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
		err = session.Subscribe(subscribeCtx, []string{
			ResultFilter, EventFilter, DeviceQueryFilter, DeviceReadyFilter,
			SelfStatusReplyFilter,
			DeviceCommandFilter, DeviceReadFilter, DeviceHeartbeatFilter,
		}, 1)
		cancel()
		if err != nil {
			_ = session.Close()
			if ctx.Err() != nil {
				return nil
			}
			s.logger.Warn("transport subscribe failed", "error", err.Error())
			if !sleepContext(ctx, backoff) {
				return nil
			}
			continue
		}
		s.setSession(session, true)
		backoff = reconnectMin
		s.logger.Info("transport connected")
		// The in-process transport reports connection lifecycle directly, so a
		// subscribed session is the presence authority: there is no separate
		// broker snapshot to reconcile and an empty node is a valid state.
		s.presence.SetAvailable(true)
		hook := s.inbound().Connected
		if hook != nil {
			hookCtx, hookCancel := context.WithTimeout(ctx, 15*time.Second)
			if err := hook(hookCtx); err != nil {
				s.logger.Warn("broker readiness work failed", "error", err.Error())
			}
			hookCancel()
		}

		select {
		case <-ctx.Done():
			s.setSession(nil, false)
			_ = session.Close()
			return nil
		case <-session.Done():
			s.setSession(nil, false)
			s.presence.SetAvailable(false)
			// A lost Access session cannot receive or publish replies for the
			// waiters it holds; a safe read retries with its remaining deadline.
			query := s.inbound().Query
			if query != nil {
				query.CancelAll()
			}
			s.logger.Warn("transport disconnected")
			if !sleepContext(ctx, reconnectMin) {
				return nil
			}
		}
	}
}

func (s *Service) setSession(session Session, connected bool) {
	s.sessionMu.Lock()
	defer s.sessionMu.Unlock()
	s.session = session
	s.connected = connected
}

func (s *Service) currentSession() (Session, bool) {
	s.sessionMu.RLock()
	defer s.sessionMu.RUnlock()
	return s.session, s.connected
}

func sleepContext(ctx context.Context, d time.Duration) bool {
	if d <= 0 {
		d = time.Millisecond
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}

func (s *Service) baseContext() context.Context {
	s.runCtxMu.RLock()
	defer s.runCtxMu.RUnlock()
	if s.runCtx != nil {
		return s.runCtx
	}
	return context.Background()
}

// SetTransport installs the served WebSocket transport. It is called during
// startup, before the transport accepts connections.
func (s *Service) SetTransport(server *ws.Server) {
	if s != nil {
		s.wsTransport = server
	}
}

// transportServer returns the served transport or nil.
func (s *Service) transportServer() *ws.Server {
	if s == nil {
		return nil
	}
	return s.wsTransport
}
