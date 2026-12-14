package broker

import (
	"context"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"google.golang.org/protobuf/proto"
)

// HandleMessage routes one transport message. It is called by the session read
// loop, so it performs only validation, a non-blocking transient handoff and
// bounded handler calls.
func (s *Service) HandleMessage(message Message) {
	parsed, err := ParseTopic(message.Topic)
	if err != nil {
		s.metrics.RouteError()
		s.logger.Warn("transport message on unknown topic")
		return
	}
	switch parsed.Kind {
	case KindResult:
		s.handleResult(parsed.HostID, message)
	case KindEvent:
		s.handleEvent(parsed.HostID, message.Payload)
	case KindDeviceQuery:
		s.handleQuery(message)
	case KindDeviceCommand:
		s.handleRequestLane(message, KindDeviceCommand)
	case KindDeviceRead:
		s.handleRequestLane(message, KindDeviceRead)
	case KindDeviceHeartbeat:
		s.handleRequestLane(message, KindDeviceHeartbeat)
	case KindDeviceReply:
		// Access publishes device replies; an echoed copy is not input.
		return
	case KindDeviceLive:
		// Previews travel directly from the Host; Access never republishes
		// them and an echoed copy is not control input.
		return
	case KindDeviceReady:
		s.handleDeviceReady(parsed.HostID, parsed.DeviceID, message.Payload)
	case KindServiceSelfStatusReply:
		s.handleSelfStatusReply(parsed.HostID, message)
	case KindServiceSelfStatusRequest:
		// Access is the only publisher of the service request topic; an echoed
		// copy is not input.
		return
	case KindPresence:
		// Access publishes host-scoped presence; Hosts consume it. If a
		// broker/ACL change ever echoes it back, it must not enter result or
		// event routing.
		return
	default:
		s.metrics.RouteError()
	}
}

// handleRequestLane dispatches one durable request-lane call on a bounded
// context. The handler authorizes with the authenticated publisher carried on
// the message; an absent handler is a routing error, not a silent success.
func (s *Service) handleRequestLane(message Message, kind TopicKind) {
	handler := s.inbound().RequestLane
	if handler == nil {
		s.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	switch kind {
	case KindDeviceCommand:
		handler.Submit(ctx, message)
	case KindDeviceRead:
		handler.State(ctx, message)
	case KindDeviceHeartbeat:
		handler.Renew(ctx, message)
	default:
		s.metrics.RouteError()
	}
}

// handleQuery admits one deadline-bound query on a short bounded context. A
// rejected query is dropped without a durable row or a Host dispatch.
func (s *Service) handleQuery(message Message) {
	handler := s.inbound().Query
	if handler == nil {
		s.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	if err := handler.Admit(ctx, message); err != nil {
		s.metrics.RouteError()
		s.logger.Debug("query admission rejected", "error", err.Error())
	}
}

// handleSelfStatusReply routes one Host reply from the private service reply
// topic to the self-status relay. It never enters the durable command path and
// never echoes a reply back to a Device.
func (s *Service) handleSelfStatusReply(topicHost string, message Message) {
	handler := s.inbound().SelfStatus
	if handler == nil {
		s.metrics.RouteError()
		return
	}
	var result whalereinv1.HostResult
	if err := proto.Unmarshal(message.Payload, &result); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("self-status result decode failed", "error", err.Error())
		return
	}
	if result.GetProtocolVersion() != config.MinSupportedProtocolVersion || !s.requireRelayEpoch("self-status", result.GetHostId(), result.GetRelayVersion()) {
		return
	}
	if result.GetHostId() == "" {
		result.HostId = topicHost
	} else if result.GetHostId() != topicHost {
		s.metrics.RouteError()
		s.logger.Warn("self-status result host mismatch")
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 5*time.Second)
	defer cancel()
	if !handler.Complete(ctx, topicHost, &result) {
		// A stale, foreign or duplicate reply is deliberately silent: it must
		// not become an answer, an error or a log line carrying its tuple.
		s.logger.Debug("self-status reply had no matching waiter")
	}
}

func (s *Service) handleResult(topicHost string, message Message) {
	var result whalereinv1.HostResult
	if err := proto.Unmarshal(message.Payload, &result); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("result decode failed", "error", err.Error())
		return
	}
	if !s.requireRelayEpoch("result", result.GetHostId(), result.GetRelayVersion()) {
		return
	}
	if result.GetHostId() == "" {
		result.HostId = topicHost
	} else if result.GetHostId() != topicHost {
		s.metrics.RouteError()
		s.logger.Warn("result host mismatch")
		return
	}
	if result.GetRequestId() == "" {
		s.handleReady(&result)
		return
	}
	// A matching transient query waiter consumes the result before the
	// durable command path. A result with no waiter falls through so a
	// command result is still persisted by the requests service.
	query := s.inbound().Query
	if query != nil && query.Complete(s.baseContext(), topicHost, message) {
		return
	}
	if s.deliverTransient(&result) {
		return
	}
	handler := s.inbound().Result
	if handler == nil {
		s.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 15*time.Second)
	defer cancel()
	if err := handler(ctx, topicHost, &result); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("host result rejected", "error", err.Error())
	}
}

func (s *Service) verifyAndRememberReady(hostID string, ready *whalereinv1.HostReady) error {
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

// registerHostAdvertisement binds one HostReady receive advertisement to the
// authenticated Host and its current broker connection generation. The
// advertisement's connection_generation is the Host's authenticated generation
// for that broker connection; Access scopes it through the broker-derived
// connection and never compares it with a device-leg generation. Missing,
// invalid, replayed or stale-generation metadata fails explicitly and leaves no
// stale entry behind.
func (s *Service) registerHostAdvertisement(hostID string, advertisement *whalereinv1.ReceiveAdvertisement) bool {
	route := receiverRoute{kind: "host", hostID: hostID}
	connID, _, ready, known := s.presence.HostConnection(hostID)
	if known && !ready {
		return false
	}
	if advertisement == nil {
		s.receivers.Clear(route)
		s.metrics.TransportRejected(transportCodeBudget, 0, 0)
		s.logger.Warn("host receive advertisement missing", "host", s.masker.Host(hostID), "code", transportCodeBudget)
		return false
	}
	budget, generation, err := validateAdvertisement(advertisement)
	if err != nil {
		s.receivers.Clear(route)
		s.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("host receive advertisement rejected", "host", s.masker.Host(hostID), "code", transportCodeOf(err))
		return false
	}
	if !s.receivers.RegisterHost(route, connID, generation, budget) {
		s.logger.Warn("stale host receive advertisement ignored", "host", s.masker.Host(hostID), "code", transportCodeBudgetBad)
		return false
	}
	return true
}

// handleDeviceReady registers one authenticated Device receive advertisement.
// The advertisement generation must be one of the broker's current connection
// generations for that Device; a sibling reconnect does not clear another
// receiver's limits, and an old generation never refreshes a newer one.
func (s *Service) handleDeviceReady(hostID, deviceID string, payload []byte) {
	var advertisement whalereinv1.ReceiveAdvertisement
	if err := proto.Unmarshal(payload, &advertisement); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("device receive advertisement decode failed", "device", s.masker.Device(deviceID))
		return
	}
	budget, generation, err := validateAdvertisement(&advertisement)
	if err != nil {
		s.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("device receive advertisement rejected", "device", s.masker.Device(deviceID), "code", transportCodeOf(err))
		return
	}
	route := receiverRoute{kind: "device", deviceID: deviceID}
	// The broker subscriber cannot observe which sibling connection published
	// this topic, so the advertised generation is the per-receiver key. An
	// offline broker notification for the last known connection clears the
	// whole route; a sibling's advertisement persists across another sibling's
	// reconnect.
	registered := s.receivers.Register(route, 0, generation, budget)
	s.observeClientReadyNotice(deviceID, generation, registered)
	if !registered {
		s.logger.Warn("replayed device receive advertisement ignored", "device", s.masker.Device(deviceID), "code", transportCodeBudgetBad)
	}
}

func (s *Service) handleReady(result *whalereinv1.HostResult) {
	if result.GetStatus() != whalereinv1.OnlineStatus_succeeded || result.GetProtocolVersion() != config.MinSupportedProtocolVersion {
		s.metrics.RouteError()
		return
	}
	var ready whalereinv1.HostReady
	if err := proto.Unmarshal(result.GetResultBody(), &ready); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("host ready decode failed", "error", err.Error())
		return
	}
	// The readiness gate requires the relay epoch and a valid advertisement.
	// A foreign epoch is rejected before any presence or capability effect.
	if !s.requireRelayEpoch("ready", result.GetHostId(), ready.GetRelayVersion()) {
		return
	}
	if _, _, err := validateAdvertisement(ready.GetReceive()); err != nil {
		s.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("host ready has no valid receive advertisement",
			"host", s.masker.Host(result.GetHostId()), "code", transportCodeOf(err))
		return
	}
	hostID := ready.GetHostId()
	if hostID == "" {
		hostID = result.GetHostId()
	}
	if hostID == "" || (result.GetHostId() != "" && hostID != result.GetHostId()) {
		s.metrics.RouteError()
		return
	}
	if err := s.verifyAndRememberReady(hostID, &ready); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("host readiness proof rejected", "host", s.masker.Host(hostID))
		return
	}
	// HostReady carries the publication time. A delayed readiness proof from a
	// superseded connection must not confirm the replacement connection that
	// the broker already reported, so presence compares this timestamp with the
	// observed connection time.
	readyAt := s.now()
	if ready.GetConnectedAtUnixMs() > 0 {
		readyAt = time.UnixMilli(ready.GetConnectedAtUnixMs()).UTC()
	}
	accepted := s.presence.MarkHostReady(hostID, readyAt)
	s.observeReadyNotice(hostID, accepted)
	s.logger.Info("host ready", "host", s.masker.Host(hostID))
	if accepted {
		s.registerHostAdvertisement(hostID, ready.GetReceive())
		connID, _, _, _ := s.presence.HostConnection(hostID)
		s.publishAccessReady(hostID, accessReceiveAdvertisement(s.transport, connID))
	}

	handler := s.inbound().Ready
	if handler == nil {
		return
	}
	if !s.startReadinessWork(60*time.Second, func(ctx context.Context) {
		if err := handler(ctx, hostID, &ready); err != nil {
			s.metrics.RouteError()
			s.logger.Warn("host readiness handling failed", "host", s.masker.Host(hostID), "error", err.Error())
		}
	}) {
		s.metrics.RouteError()
	}
}

// publishAccessReady answers one accepted HostReady with a single
// REQUEST_KIND_ACCESS_READY control request whose inline body is Access's own
// receive advertisement. It refreshes only when the effective budget or the
// broker connection generation changes and is never routed as business.
func (s *Service) publishAccessReady(hostID string, advertisement *whalereinv1.ReceiveAdvertisement) {
	if hostID == "" || advertisement == nil {
		return
	}
	fingerprint := fmt.Sprintf("%d\x00%d\x00%d\x00%d\x00%d\x00%d",
		advertisement.GetConnectionGeneration(), advertisement.GetRelayVersion(),
		advertisement.GetBudget().GetPacketBytes(), advertisement.GetBudget().GetEnvelopeBytes(),
		advertisement.GetBudget().GetBulkConcurrency(), advertisement.GetBudget().GetReservedBytes())
	s.advertisedMu.Lock()
	previous, seen := s.advertised[hostID]
	s.advertised[hostID] = fingerprint
	s.advertisedMu.Unlock()
	if seen && previous == fingerprint {
		return
	}
	body, err := proto.Marshal(advertisement)
	if err != nil {
		s.metrics.RouteError()
		return
	}
	request := &whalereinv1.HostRequest{
		RequestId:       newControlID(),
		HostId:          hostID,
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_ACCESS_READY,
		Body:            body,
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    RelayEpoch,
		ExpiresAtUnixMs: s.now().Add(5 * time.Minute).UnixMilli(),
	}
	forget := func() {
		s.advertisedMu.Lock()
		defer s.advertisedMu.Unlock()
		if s.advertised[hostID] == fingerprint {
			delete(s.advertised, hostID)
		}
	}
	if !s.startReadinessWork(10*time.Second, func(ctx context.Context) {
		if err := s.PublishRequest(ctx, hostID, request); err != nil {
			forget()
			s.metrics.TransportRejected(transportCodeOf(err), 0, 0)
			s.logger.Warn("access receive advertisement publish failed",
				"host", s.masker.Host(hostID), "code", transportCodeOf(err))
		}
	}) {
		forget()
		s.metrics.RouteError()
	}
}

// startReadinessWork keeps the WebSocket receive callback nonblocking and refuses
// work when all slots are occupied. Periodic HostReady heartbeats retry it.
func (s *Service) startReadinessWork(timeout time.Duration, run func(context.Context)) bool {
	s.readyWorkMu.Lock()
	defer s.readyWorkMu.Unlock()
	parent := s.baseContext()
	if s.readyWorkClosed || parent.Err() != nil {
		return false
	}
	select {
	case s.readyWorkSlots <- struct{}{}:
	default:
		return false
	}
	s.readyWork.Go(func() {
		defer func() { <-s.readyWorkSlots }()
		ctx, cancel := context.WithTimeout(parent, timeout)
		defer cancel()
		run(ctx)
	})
	return true
}

func (s *Service) waitForReadinessWork() {
	s.readyWorkMu.Lock()
	s.readyWorkClosed = true
	s.readyWorkMu.Unlock()
	s.readyWork.Wait()
}

func (s *Service) handleEvent(topicHost string, payload []byte) {
	var event whalereinv1.EventEnvelope
	if err := proto.Unmarshal(payload, &event); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("event decode failed", "error", err.Error())
		return
	}
	if !s.requireRelayEpoch("event", topicHost, event.GetRelayVersion()) {
		return
	}
	handler := s.inbound().Event
	if handler == nil {
		s.metrics.RouteError()
		return
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 15*time.Second)
	defer cancel()
	if err := handler(ctx, topicHost, payload); err != nil {
		s.metrics.RouteError()
		s.logger.Warn("event route failed", "error", err.Error())
	}
}

// requireRelayEpoch rejects every foreign or missing relay epoch before
// business handling. It only logs bounded metadata.
func (s *Service) requireRelayEpoch(kind, hostID string, version uint32) bool {
	if err := validateRelayEpoch(version); err != nil {
		s.metrics.RouteError()
		s.metrics.TransportRejected(transportCodeOf(err), 0, 0)
		s.logger.Warn("relay epoch incompatible", "kind", kind, "host", s.masker.Host(hostID), "code", transportCodeOf(err))
		return false
	}
	return true
}

func (s *Service) deliverTransient(result *whalereinv1.HostResult) bool {
	s.transientMu.Lock()
	channel, ok := s.transient[result.GetRequestId()]
	s.transientMu.Unlock()
	if !ok {
		return false
	}
	select {
	case channel <- result:
	default:
	}
	return true
}
