package ws

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

const (
	defaultPublishTimeout = 5 * time.Second
	maxReadyWorkSlots     = 32
)

// QueryHandler owns the transient query and handshake lane.
type QueryHandler interface {
	Admit(ctx context.Context, message ServerMessage) error
	Complete(ctx context.Context, hostID string, message ServerMessage) bool
	CancelConnection(ref store.ConnectionRef)
}

// SelfStatusHandler owns the bounded HTTPS bootstrap self-status relay.
type SelfStatusHandler interface {
	Complete(ctx context.Context, hostID string, result *whalereinv1.HostResult) bool
}

// RequestLaneHandler owns the durable command lane (submit, read, heartbeat).
type RequestLaneHandler interface {
	Submit(ctx context.Context, message ServerMessage)
	State(ctx context.Context, message ServerMessage)
	Renew(ctx context.Context, message ServerMessage)
}

// Handlers are the application callbacks wired onto the WebSocket relay.
type Handlers struct {
	Result      func(ctx context.Context, hostID string, result *whalereinv1.HostResult) error
	Event       func(ctx context.Context, hostID string, payload []byte) error
	Ready       func(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error
	VerifyReady func(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error
	RememberKey func(ctx context.Context, hostID string, publicKey []byte) error
	Query       QueryHandler
	SelfStatus  SelfStatusHandler
	RequestLane RequestLaneHandler
}

// RelayConfig configures application-layer relay behavior on a Server.
type RelayConfig struct {
	Transport      config.TransportEffective
	PublishTimeout time.Duration
	DeviceHosts    func(ctx context.Context, deviceID string) ([]string, error)
	Metrics        *diagnostics.Metrics
	Masker         *diagnostics.Masker
	Observation    *observation.Sink
}

type relayState struct {
	transport      config.TransportEffective
	publishTimeout time.Duration
	deviceHosts    func(ctx context.Context, deviceID string) ([]string, error)
	metrics        *diagnostics.Metrics
	masker         *diagnostics.Masker
	observation    *observation.Sink
	logger         *slog.Logger

	handlers atomic.Pointer[Handlers]
	baseCtx  atomic.Pointer[context.Context]
	detach   func()

	transientMu sync.Mutex
	transient   map[string]chan *whalereinv1.HostResult

	advertisedMu sync.Mutex
	advertised   map[string]string

	readyWorkMu     sync.Mutex
	readyWorkClosed bool
	readyWorkSlots  chan struct{}
	readyWork       sync.WaitGroup
}

func newRelayState(logger *slog.Logger) *relayState {
	if logger == nil {
		logger = slog.Default()
	}
	return &relayState{
		transport:      config.DefaultTransportEffective(),
		publishTimeout: defaultPublishTimeout,
		metrics:        diagnostics.NewMetrics(),
		masker:         diagnostics.NewMasker(),
		logger:         logger,
		transient:      map[string]chan *whalereinv1.HostResult{},
		advertised:     map[string]string{},
		readyWorkSlots: make(chan struct{}, maxReadyWorkSlots),
	}
}

// ConfigureRelay sets the transport budget, observability sinks, and offline
// host resolver on the Server.
func (s *Server) ConfigureRelay(cfg RelayConfig) {
	if s == nil {
		return
	}
	if cfg.Transport.EnvelopeBytes > 0 {
		s.relay.transport = cfg.Transport
	}
	if cfg.PublishTimeout > 0 {
		s.relay.publishTimeout = cfg.PublishTimeout
	}
	if cfg.DeviceHosts != nil {
		s.relay.deviceHosts = cfg.DeviceHosts
	}
	if cfg.Metrics != nil {
		s.relay.metrics = cfg.Metrics
	}
	if cfg.Masker != nil {
		s.relay.masker = cfg.Masker
	}
	if cfg.Observation != nil {
		s.relay.observation = cfg.Observation
	}
}

// SetTransport updates the effective transport budget used for outbound notices
// and Access-ready advertisements.
func (s *Server) SetTransport(budget config.TransportEffective) {
	if s == nil || budget.EnvelopeBytes == 0 {
		return
	}
	s.relay.transport = budget
}

var relayInboundPatterns = []string{
	"host/*/result",
	"host/*/event",
	"host/*/svc/self-status/reply",
	"host/*/device/*/query",
	"host/*/device/*/command",
	"host/*/device/*/read",
	"host/*/device/*/heartbeat",
	"host/*/device/*/ready",
}

// BindHandlers attaches the application-layer inbound handlers directly to the
// WebSocket server's routing table and wires connection-close cleanup.
func (s *Server) BindHandlers(ctx context.Context, handlers Handlers) error {
	if s == nil {
		return ErrNotConfigured
	}
	if ctx == nil {
		ctx = context.Background()
	}
	s.relay.baseCtx.Store(&ctx)
	copyHandlers := handlers
	s.relay.handlers.Store(&copyHandlers)
	if s.relay.detach != nil {
		s.relay.detach()
	}
	s.relay.detach = s.AttachServer(relayInboundPatterns, s.handleRelayMessage)
	s.SetConnectionObserver(func(principal Principal, ref Ref, online bool) {
		if online {
			return
		}
		if principal.Kind == KindHost && principal.HostID != "" {
			s.relay.advertisedMu.Lock()
			delete(s.relay.advertised, principal.HostID)
			s.relay.advertisedMu.Unlock()
			return
		}
		if principal.Kind == KindDevice && principal.DeviceID != "" {
			s.handleDeviceOffline(principal.DeviceID, "disconnect", s.nowTime(), store.ConnectionRef{
				Epoch: ref.Epoch,
				ID:    ref.ID,
			})
		}
	})
	return nil
}

// ShutdownRelay detaches server-side relay handlers and waits for bounded
// readiness background work to complete.
func (s *Server) ShutdownRelay() {
	if s == nil || s.relay == nil {
		return
	}
	if s.relay.detach != nil {
		s.relay.detach()
		s.relay.detach = nil
	}
	s.SetConnectionObserver(nil)
	s.relay.readyWorkMu.Lock()
	s.relay.readyWorkClosed = true
	s.relay.readyWorkMu.Unlock()
	s.relay.readyWork.Wait()
}

func (s *Server) inbound() Handlers {
	if s == nil || s.relay == nil {
		return Handlers{}
	}
	if ptr := s.relay.handlers.Load(); ptr != nil {
		return *ptr
	}
	return Handlers{}
}

func (s *Server) baseContext() context.Context {
	if s != nil && s.relay != nil {
		if ptr := s.relay.baseCtx.Load(); ptr != nil && *ptr != nil {
			return *ptr
		}
	}
	return context.Background()
}

func (s *Server) handleRelayMessage(message ServerMessage) {
	parsed, err := ParseChannel(message.Channel)
	if err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("transport message on unknown channel")
		return
	}
	switch parsed.Kind {
	case ChannelHost:
		switch parsed.Verb {
		case VerbResult:
			s.handleResult(parsed.HostID, message)
		case VerbEvent:
			s.handleEvent(parsed.HostID, message.Body)
		case VerbSelfStatusReply:
			s.handleSelfStatusReply(parsed.HostID, message)
		}
	case ChannelDevice:
		switch parsed.Verb {
		case VerbQuery:
			s.handleQuery(message)
		case VerbCommand, VerbRead, VerbHeartbeat:
			s.handleRequestLane(message, parsed.Verb)
		case VerbReady:
			s.handleDeviceReady(parsed.DeviceID, message.Body)
		}
	}
}

func (s *Server) handleRequestLane(message ServerMessage, verb string) {
	handler := s.inbound().RequestLane
	if handler == nil {
		s.relay.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	switch verb {
	case VerbCommand:
		handler.Submit(ctx, message)
	case VerbRead:
		handler.State(ctx, message)
	case VerbHeartbeat:
		handler.Renew(ctx, message)
	default:
		s.relay.metrics.RouteError()
	}
}

func (s *Server) handleQuery(message ServerMessage) {
	handler := s.inbound().Query
	if handler == nil {
		s.relay.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	if err := handler.Admit(ctx, message); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Debug("query admission rejected", "error", err.Error())
	}
}

func (s *Server) handleSelfStatusReply(hostID string, message ServerMessage) {
	handler := s.inbound().SelfStatus
	if handler == nil {
		s.relay.metrics.RouteError()
		return
	}
	var result whalereinv1.HostResult
	if err := proto.Unmarshal(message.Body, &result); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("self-status result decode failed", "error", err.Error())
		return
	}
	if result.GetProtocolVersion() != config.MinSupportedProtocolVersion || !s.requireRelayEpoch("self-status", result.GetHostId(), result.GetRelayVersion()) {
		return
	}
	if result.GetHostId() == "" {
		result.HostId = hostID
	} else if result.GetHostId() != hostID {
		s.relay.metrics.RouteError()
		s.logger.Warn("self-status result host mismatch")
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 5*time.Second)
	defer cancel()
	if !handler.Complete(ctx, hostID, &result) {
		s.logger.Debug("self-status reply had no matching waiter")
	}
}

func (s *Server) handleResult(hostID string, message ServerMessage) {
	var result whalereinv1.HostResult
	if err := proto.Unmarshal(message.Body, &result); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("result decode failed", "error", err.Error())
		return
	}
	if !s.requireRelayEpoch("result", result.GetHostId(), result.GetRelayVersion()) {
		return
	}
	if result.GetHostId() == "" {
		result.HostId = hostID
	} else if result.GetHostId() != hostID {
		s.relay.metrics.RouteError()
		s.logger.Warn("result host mismatch")
		return
	}
	if result.GetRequestId() == "" {
		s.handleHostReady(&result)
		return
	}
	if query := s.inbound().Query; query != nil && query.Complete(s.baseContext(), hostID, message) {
		return
	}
	if s.deliverTransient(&result) {
		return
	}
	handler := s.inbound().Result
	if handler == nil {
		s.relay.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 15*time.Second)
	defer cancel()
	if err := handler(ctx, hostID, &result); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("host result rejected", "error", err.Error())
	}
}

func (s *Server) handleDeviceReady(deviceID string, payload []byte) {
	var advertisement whalereinv1.ReceiveAdvertisement
	if err := proto.Unmarshal(payload, &advertisement); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("device receive advertisement decode failed", "device", s.relay.masker.Device(deviceID))
		return
	}
	if _, _, err := validateAdvertisement(&advertisement); err != nil {
		s.relay.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("device receive advertisement rejected", "device", s.relay.masker.Device(deviceID), "code", transportCodeOf(err))
	}
}

func (s *Server) handleHostReady(result *whalereinv1.HostResult) {
	if result.GetStatus() != whalereinv1.OnlineStatus_succeeded || result.GetProtocolVersion() != config.MinSupportedProtocolVersion {
		s.relay.metrics.RouteError()
		return
	}
	var ready whalereinv1.HostReady
	if err := proto.Unmarshal(result.GetResultBody(), &ready); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("host ready decode failed", "error", err.Error())
		return
	}
	if !s.requireRelayEpoch("ready", result.GetHostId(), ready.GetRelayVersion()) {
		return
	}
	if _, _, err := validateAdvertisement(ready.GetReceive()); err != nil {
		s.relay.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("host ready has no valid receive advertisement",
			"host", s.relay.masker.Host(result.GetHostId()), "code", transportCodeOf(err))
		return
	}
	hostID := ready.GetHostId()
	if hostID == "" {
		hostID = result.GetHostId()
	}
	if hostID == "" || (result.GetHostId() != "" && hostID != result.GetHostId()) {
		s.relay.metrics.RouteError()
		return
	}
	if err := s.verifyAndRememberReady(hostID, &ready); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("host readiness proof rejected", "host", s.relay.masker.Host(hostID))
		return
	}
	s.logger.Info("host ready", "host", s.relay.masker.Host(hostID))
	if ref, ok := s.registry.HostConnection(hostID); ok {
		s.publishAccessReady(hostID, accessReceiveAdvertisement(s.relay.transport, ref.ID))
	}
	handler := s.inbound().Ready
	if handler == nil {
		return
	}
	if !s.startReadinessWork(60*time.Second, func(ctx context.Context) {
		if err := handler(ctx, hostID, &ready); err != nil {
			s.relay.metrics.RouteError()
			s.logger.Warn("host readiness handling failed", "host", s.relay.masker.Host(hostID), "error", err.Error())
		}
	}) {
		s.relay.metrics.RouteError()
	}
}

func (s *Server) verifyAndRememberReady(hostID string, ready *whalereinv1.HostReady) error {
	handlers := s.inbound()
	verify, remember := handlers.VerifyReady, handlers.RememberKey
	key := identity.PublicKey(ready.GetIdentityEd25519PublicKey(), ready.GetIdentityPqPublicKey())
	if key == nil || verify == nil || remember == nil {
		return errors.New("host readiness verification unavailable")
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 5*time.Second)
	defer cancel()
	if err := verify(ctx, hostID, ready); err != nil {
		return err
	}
	return remember(ctx, hostID, key)
}

func (s *Server) publishAccessReady(hostID string, advertisement *whalereinv1.ReceiveAdvertisement) {
	if hostID == "" || advertisement == nil {
		return
	}
	fingerprint := fmt.Sprintf("%d\x00%d\x00%d\x00%d\x00%d\x00%d",
		advertisement.GetConnectionGeneration(), advertisement.GetRelayVersion(),
		advertisement.GetBudget().GetPacketBytes(), advertisement.GetBudget().GetEnvelopeBytes(),
		advertisement.GetBudget().GetBulkConcurrency(), advertisement.GetBudget().GetReservedBytes())
	s.relay.advertisedMu.Lock()
	previous, seen := s.relay.advertised[hostID]
	s.relay.advertised[hostID] = fingerprint
	s.relay.advertisedMu.Unlock()
	if seen && previous == fingerprint {
		return
	}
	body, err := proto.Marshal(advertisement)
	if err != nil {
		s.relay.metrics.RouteError()
		return
	}
	request := &whalereinv1.HostRequest{
		RequestId:       newControlID(),
		HostId:          hostID,
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_ACCESS_READY,
		Body:            body,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    RelayEpoch,
		ExpiresAtUnixMs: s.nowTime().Add(5 * time.Minute).UnixMilli(),
	}
	forget := func() {
		s.relay.advertisedMu.Lock()
		defer s.relay.advertisedMu.Unlock()
		if s.relay.advertised[hostID] == fingerprint {
			delete(s.relay.advertised, hostID)
		}
	}
	if !s.startReadinessWork(10*time.Second, func(ctx context.Context) {
		if err := s.PublishRequest(ctx, hostID, request); err != nil {
			forget()
			s.relay.metrics.TransportRejected(transportCodeOf(err), 0, 0)
			s.logger.Warn("access receive advertisement publish failed",
				"host", s.relay.masker.Host(hostID), "code", transportCodeOf(err))
		}
	}) {
		forget()
		s.relay.metrics.RouteError()
	}
}

func (s *Server) startReadinessWork(timeout time.Duration, run func(context.Context)) bool {
	s.relay.readyWorkMu.Lock()
	defer s.relay.readyWorkMu.Unlock()
	parent := s.baseContext()
	if s.relay.readyWorkClosed || parent.Err() != nil {
		return false
	}
	select {
	case s.relay.readyWorkSlots <- struct{}{}:
	default:
		return false
	}
	s.relay.readyWork.Go(func() {
		defer func() { <-s.relay.readyWorkSlots }()
		ctx, cancel := context.WithTimeout(parent, timeout)
		defer cancel()
		run(ctx)
	})
	return true
}

func (s *Server) handleEvent(hostID string, payload []byte) {
	var event whalereinv1.EventEnvelope
	if err := proto.Unmarshal(payload, &event); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("event decode failed", "error", err.Error())
		return
	}
	if !s.requireRelayEpoch("event", hostID, event.GetRelayVersion()) {
		return
	}
	handler := s.inbound().Event
	if handler == nil {
		s.relay.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 15*time.Second)
	defer cancel()
	if err := handler(ctx, hostID, payload); err != nil {
		s.relay.metrics.RouteError()
		s.logger.Warn("event route failed", "error", err.Error())
	}
}

func (s *Server) requireRelayEpoch(kind, hostID string, version uint32) bool {
	if err := validateRelayEpoch(version); err != nil {
		s.relay.metrics.RouteError()
		s.relay.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("relay epoch incompatible", "kind", kind, "host", s.relay.masker.Host(hostID), "code", transportCodeOf(err))
		return false
	}
	return true
}

func (s *Server) deliverTransient(result *whalereinv1.HostResult) bool {
	s.relay.transientMu.Lock()
	channel, ok := s.relay.transient[result.GetRequestId()]
	s.relay.transientMu.Unlock()
	if !ok {
		return false
	}
	select {
	case channel <- result:
	default:
	}
	return true
}

type deviceOfflineEvent struct {
	Event         string `json:"event"`
	DeviceID      string `json:"device_id"`
	Reason        string `json:"reason"`
	ObservedAt    string `json:"observed_at"`
	ConnectionRef string `json:"connection_ref,omitempty"`
	BrokerEpoch   string `json:"broker_epoch,omitempty"`
}

func (s *Server) handleDeviceOffline(deviceID, reason string, observedAt time.Time, ref store.ConnectionRef) {
	if !ValidID(deviceID) {
		s.relay.metrics.PresenceInvalid()
		return
	}
	if query := s.inbound().Query; query != nil && ref.Valid() {
		query.CancelConnection(ref)
	}
	if s.relay.deviceHosts == nil {
		return
	}
	if observedAt.IsZero() {
		observedAt = s.nowTime()
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	hostIDs, err := s.relay.deviceHosts(ctx, deviceID)
	if err != nil {
		s.relay.metrics.DeviceOfflinePublishFailed()
		s.logger.Warn("device offline host lookup failed", "device", s.relay.masker.Device(deviceID), "error", err.Error())
		return
	}
	if len(hostIDs) == 0 {
		return
	}
	payload, err := json.Marshal(deviceOfflineEvent{
		Event:         "connection_closed",
		DeviceID:      deviceID,
		Reason:        reason,
		ObservedAt:    observedAt.UTC().Format(time.RFC3339Nano),
		ConnectionRef: ref.String(),
		BrokerEpoch:   ref.Epoch,
	})
	if err != nil {
		s.relay.metrics.DeviceOfflinePublishFailed()
		return
	}
	for _, hostID := range hostIDs {
		if !ValidID(hostID) {
			s.relay.metrics.DeviceOfflinePublishFailed()
			continue
		}
		if err := s.PublishPresence(ctx, hostID, payload); err != nil {
			s.relay.metrics.DeviceOfflinePublishFailed()
			s.logger.Warn("device offline publish failed", "host", s.relay.masker.Host(hostID), "device", s.relay.masker.Device(deviceID), "error", err.Error())
			continue
		}
		s.logger.Info("device offline published", "host", s.relay.masker.Host(hostID), "device", s.relay.masker.Device(deviceID), "reason", reason)
	}
}

func newControlID() string {
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return fmt.Sprintf("access-%d", time.Now().UnixNano())
	}
	return hex.EncodeToString(raw)
}

// EventAdmission is the local grant authority used for each routed event.
type EventAdmission interface {
	Check(hostID, deviceID string) (allowed bool, known bool)
}

// EventPublisher publishes validated control events to the device channel.
type EventPublisher interface {
	PublishDeviceEvent(ctx context.Context, hostID, deviceID string, payload []byte) error
}

// EventRouterDependencies wires the event router.
type EventRouterDependencies struct {
	Admission EventAdmission
	Publisher EventPublisher
	Metrics   *diagnostics.Metrics
	Masker    *diagnostics.Masker
	Logger    *slog.Logger
}

// EventRouter validates Host control events against live grants and republishes
// them onto the exact Device event channel.
type EventRouter struct {
	admission EventAdmission
	publisher EventPublisher
	metrics   *diagnostics.Metrics
	masker    *diagnostics.Masker
	logger    *slog.Logger
}

// NewEventRouter constructs an event router.
func NewEventRouter(deps EventRouterDependencies) (*EventRouter, error) {
	if deps.Admission == nil {
		return nil, errors.New("events: admission is required")
	}
	if deps.Publisher == nil {
		return nil, errors.New("events: publisher is required")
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
	return &EventRouter{
		admission: deps.Admission,
		publisher: deps.Publisher,
		metrics:   deps.Metrics,
		masker:    deps.Masker,
		logger:    deps.Logger,
	}, nil
}

// Handle validates the envelope against the host channel, checks the live grant
// and republishes the original bytes to the device event channel.
func (h *EventRouter) Handle(ctx context.Context, hostID string, payload []byte) error {
	if hostID == "" {
		return errors.New("events: host id is required")
	}
	var envelope whalereinv1.EventEnvelope
	if err := proto.Unmarshal(payload, &envelope); err != nil {
		return fmt.Errorf("events: decode envelope: %w", err)
	}
	if envelope.GetHostId() != "" && envelope.GetHostId() != hostID {
		return errors.New("events: host mismatch")
	}
	deviceID := envelope.GetDeviceId()
	if deviceID == "" {
		return errors.New("events: device id is required")
	}
	active, known := h.admission.Check(hostID, deviceID)
	if !active {
		h.metrics.EventDropped()
		if !known {
			h.logger.Debug("event dropped before the grant was known",
				"host", h.masker.Host(hostID), "device", h.masker.Device(deviceID))
		} else {
			h.logger.Debug("event dropped",
				"host", h.masker.Host(hostID), "device", h.masker.Device(deviceID))
		}
		return nil
	}
	if err := h.publisher.PublishDeviceEvent(ctx, hostID, deviceID, payload); err != nil {
		return fmt.Errorf("events: publish: %w", err)
	}
	return nil
}
