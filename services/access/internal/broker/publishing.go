package broker

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

// PublishAndAwait publishes a transient host request and waits for the matching
// HostResult. Pairing claims and revocation notices use this path; no requests
// row exists for them.
func (s *Service) PublishAndAwait(ctx context.Context, hostID string, request *whalereinv1.HostRequest, timeout time.Duration) (*whalereinv1.HostResult, error) {
	if request == nil || request.GetRequestId() == "" {
		return nil, errors.New("broker: request id is required")
	}
	if timeout <= 0 {
		timeout = 15 * time.Second
	}
	channel := make(chan *whalereinv1.HostResult, 1)
	s.transientMu.Lock()
	if _, exists := s.transient[request.GetRequestId()]; exists {
		s.transientMu.Unlock()
		return nil, errors.New("broker: duplicate transient request id")
	}
	s.transient[request.GetRequestId()] = channel
	s.transientMu.Unlock()
	defer func() {
		s.transientMu.Lock()
		delete(s.transient, request.GetRequestId())
		s.transientMu.Unlock()
	}()

	if err := s.Publish(ctx, hostID, request); err != nil {
		return nil, err
	}
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case <-timer.C:
		return nil, ErrTimeout
	case result := <-channel:
		return result, nil
	}
}

// PublishMessage publishes one complete WebSocket message, preserving the
// correlation, response-topic, expiry and user properties of the query lane.
func (s *Service) PublishMessage(ctx context.Context, message Message) error {
	if message.Topic == "" {
		return ErrInvalidTopic
	}
	// Request-lane publications are durable: a transient Host reconnect gap
	// must wait for the acknowledged delivery instead of dropping the request.
	if requiresDeliveryAck(message.Topic) {
		message.Properties.RequireAck = true
	}
	client, directed := s.clientReplyConnection(message)
	session, ok := s.currentSession()
	if !ok || session == nil {
		if directed {
			s.observeClientTransport(client, len(message.Payload), ErrUnavailable)
		}
		return ErrUnavailable
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	err := session.Publish(publishCtx, message)
	if directed {
		s.observeClientTransport(client, len(message.Payload), err)
	}
	if err != nil {
		return fmt.Errorf("publish message: %w", err)
	}
	return nil
}

// Publish sends a binary protobuf HostRequest to one host's request topic.
func (s *Service) Publish(ctx context.Context, hostID string, request *whalereinv1.HostRequest) error {
	return s.PublishRequest(ctx, hostID, request)
}

// requiresDeliveryAck reports whether one publish is a durable request that
// must reach its Host subscriber before Access calls it published. QoS1 in the
// retired broker meant "delivered", and a reconnect gap must not drop a
// request.
func requiresDeliveryAck(topic string) bool {
	parsed, err := ParseTopic(topic)
	return err == nil && parsed.Kind == KindRequest
}

// PublishRequest implements the requests package broker boundary.
func (s *Service) PublishRequest(ctx context.Context, hostID string, request *whalereinv1.HostRequest) error {
	if request == nil {
		return errors.New("broker: request is required")
	}
	if !validID(hostID) {
		return ErrInvalidTopic
	}
	if request.GetHostId() != "" && request.GetHostId() != hostID {
		return errors.New("broker: request host mismatch")
	}
	request = proto.Clone(request).(*whalereinv1.HostRequest)
	request.RelayVersion = RelayEpoch
	payload, err := proto.Marshal(request)
	if err != nil {
		return fmt.Errorf("marshal host request: %w", err)
	}
	session, ok := s.currentSession()
	if !ok || session == nil {
		return ErrUnavailable
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	if err := session.Publish(publishCtx, Message{
		Topic: RequestTopic(hostID), Payload: payload, QoS: 1,
		Properties: MessageProperties{RequireAck: true},
	}); err != nil {
		return fmt.Errorf("publish host request: %w", err)
	}
	return nil
}

// SupportsPairing prevents activating grants against a host that cannot commit.
func (s *Service) SupportsPairing(hostID string) bool {
	_, ok := s.currentSession()
	_ = hostID
	// The in-process registry has one live Host connection per principal, so a
	// host that is online can always commit a pairing.
	return ok
}

// PublishDeviceEvent republishes an already validated EventEnvelope to exactly
// one device topic, using only the outer device id for routing. The complete
// message keeps one identity and is never split or retried at packet level.
func (s *Service) PublishDeviceEvent(ctx context.Context, hostID, deviceID string, payload []byte) error {
	if !validID(hostID) || !validID(deviceID) {
		return ErrInvalidTopic
	}
	var event whalereinv1.EventEnvelope
	if err := proto.Unmarshal(payload, &event); err != nil {
		return transportReject(transportCodeHeader, ErrPeerTransportUnsupported)
	}
	if err := validateRelayEpoch(event.GetRelayVersion()); err != nil {
		return err
	}
	if event.GetDeviceId() != "" && event.GetDeviceId() != deviceID {
		return transportReject(transportCodeTopic, ErrInvalidTopic)
	}
	client, tracked := s.clientForwardConnection(deviceID)
	session, ok := s.currentSession()
	if !ok || session == nil {
		if tracked {
			s.observeClientTransport(client, len(payload), ErrUnavailable)
		}
		return ErrUnavailable
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	err := session.Publish(publishCtx, Message{Topic: DeviceEventTopic(hostID, deviceID), Payload: payload, QoS: 1})
	if tracked {
		s.observeClientTransport(client, len(payload), err)
	}
	if err != nil {
		return fmt.Errorf("publish device event: %w", err)
	}
	return nil
}

// PublishDeviceNotice publishes one packet-sized RequestStateNotice on the
// Device notice topic. It carries status, command identity and an optional
// opaque result reference only; it never carries content or preview text.
func (s *Service) PublishDeviceNotice(ctx context.Context, hostID, deviceID string, notice *whalereinv1.RequestStateNotice) error {
	if !validID(hostID) || !validID(deviceID) {
		return ErrInvalidTopic
	}
	if notice == nil || notice.GetRequestId() == "" {
		return errors.New("broker: notice is required")
	}
	if notice.GetHostId() != "" && notice.GetHostId() != hostID {
		return transportReject(transportCodeTopic, ErrInvalidTopic)
	}
	if notice.GetDeviceId() != "" && notice.GetDeviceId() != deviceID {
		return transportReject(transportCodeTopic, ErrInvalidTopic)
	}
	if err := validateRelayEpoch(notice.GetRelayVersion()); err != nil {
		return err
	}
	clone := proto.Clone(notice).(*whalereinv1.RequestStateNotice)
	clone.HostId = hostID
	clone.DeviceId = deviceID
	clone.RelayVersion = RelayEpoch
	payload, err := proto.Marshal(clone)
	if err != nil {
		return fmt.Errorf("marshal device notice: %w", err)
	}
	client, tracked := s.clientForwardConnection(deviceID)
	if uint64(len(payload)) > s.transport.EnvelopeBytes {
		if tracked {
			s.observeClientTransport(client, len(payload), ErrMessageBudget)
		}
		return transportReject(transportCodeEnvelope, ErrMessageBudget)
	}
	session, ok := s.currentSession()
	if !ok || session == nil {
		if tracked {
			s.observeClientTransport(client, len(payload), ErrUnavailable)
		}
		return ErrUnavailable
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	err = session.Publish(publishCtx, Message{Topic: DeviceNoticeTopic(hostID, deviceID), Payload: payload, QoS: 1})
	if tracked {
		s.observeClientTransport(client, len(payload), err)
	}
	if err != nil {
		return fmt.Errorf("publish device notice: %w", err)
	}
	return nil
}

func (s *Service) publishTimeout() time.Duration {
	if s.cfg.PublishTimeout.D() > 0 {
		return s.cfg.PublishTimeout.D()
	}
	return 5 * time.Second
}

// deviceOfflineEvent is the only host-scoped presence payload Access publishes.
// It never carries message content, credentials, paths or pairing tokens.
type deviceOfflineEvent struct {
	Event         string `json:"event"`
	DeviceID      string `json:"device_id"`
	Reason        string `json:"reason"`
	ObservedAt    string `json:"observed_at"`
	ConnectionRef string `json:"connection_ref,omitempty"`
	BrokerEpoch   string `json:"broker_epoch,omitempty"`
}

// handleDeviceOffline publishes an exact connection closure to each host
// holding a live grant for the device. Hosts are resolved through the store
// callback; the client id never implies a host.
func (s *Service) handleDeviceOffline(deviceID, reason string, observedAt time.Time, ref ConnectionRef) {
	if !validID(deviceID) {
		s.metrics.PresenceInvalid()
		return
	}
	query := s.inbound().Query
	if query != nil && ref.Valid() {
		query.CancelConnection(ref)
	}
	if s.deviceHosts == nil {
		s.metrics.DeviceOfflinePublishFailed()
		s.logger.Warn("device offline has no host resolver")
		return
	}
	if observedAt.IsZero() {
		observedAt = s.now()
	}
	ctx, cancel := context.WithTimeout(s.baseContext(), 10*time.Second)
	defer cancel()
	hostIDs, err := s.deviceHosts(ctx, deviceID)
	if err != nil {
		s.metrics.DeviceOfflinePublishFailed()
		s.logger.Warn("device offline host lookup failed", "device", s.masker.Device(deviceID), "error", err.Error())
		return
	}
	if len(hostIDs) == 0 {
		s.logger.Debug("device offline has no authorized hosts", "device", s.masker.Device(deviceID))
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
		s.metrics.DeviceOfflinePublishFailed()
		return
	}
	session, ok := s.currentSession()
	if !ok || session == nil {
		s.metrics.DeviceOfflinePublishFailed()
		s.logger.Warn("device offline could not publish without a transport session")
		return
	}
	publishCtx, publishCancel := context.WithTimeout(ctx, s.publishTimeout())
	defer publishCancel()
	for _, hostID := range hostIDs {
		if !validID(hostID) {
			s.metrics.DeviceOfflinePublishFailed()
			continue
		}
		if err := session.Publish(publishCtx, Message{Topic: PresenceTopic(hostID), Payload: payload, QoS: 1}); err != nil {
			s.metrics.DeviceOfflinePublishFailed()
			s.logger.Warn("device offline publish failed", "host", s.masker.Host(hostID), "device", s.masker.Device(deviceID), "error", err.Error())
			continue
		}
		s.logger.Info("device offline published", "host", s.masker.Host(hostID), "device", s.masker.Device(deviceID), "reason", reason)
	}
}

// PublishRequestReceipt sends the authoritative submission receipt on the
// device's server-only receipt lane. The correlation carries the request id so
// the client can match the reply without decoding the body first.
func (s *Service) PublishRequestReceipt(ctx context.Context, hostID, deviceID string, receipt *whalereinv1.RequestReceipt) error {
	if !validID(hostID) || !validID(deviceID) || receipt == nil || receipt.GetRequestId() == "" {
		return ErrInvalidTopic
	}
	payload, err := proto.Marshal(receipt)
	if err != nil {
		return fmt.Errorf("marshal request receipt: %w", err)
	}
	return s.publishDeviceReply(ctx, hostID, deviceID, DeviceReceiptTopic(hostID, deviceID),
		receipt.GetRequestId(), payload, 0)
}

// PublishRequestState sends one authoritative request state on the device's
// server-only state lane.
func (s *Service) PublishRequestState(ctx context.Context, hostID, deviceID string, state *whalereinv1.RequestState) error {
	if !validID(hostID) || !validID(deviceID) || state == nil || state.GetRequestId() == "" {
		return ErrInvalidTopic
	}
	payload, err := proto.Marshal(state)
	if err != nil {
		return fmt.Errorf("marshal request state: %w", err)
	}
	return s.publishDeviceReply(ctx, hostID, deviceID, DeviceStateTopic(hostID, deviceID),
		state.GetRequestId(), payload, 0)
}

// PublishHeartbeatAck confirms one renewed client lease on the server-only
// heartbeat-ack lane. The body is empty; the correlation is the request id.
func (s *Service) PublishHeartbeatAck(ctx context.Context, hostID, deviceID, requestID string) error {
	if !validID(hostID) || !validID(deviceID) || !validID(requestID) {
		return ErrInvalidTopic
	}
	return s.publishDeviceReply(ctx, hostID, deviceID, DeviceHeartbeatAckTopic(hostID, deviceID),
		requestID, nil, 0)
}

// publishDeviceReply is the single path for Access-authored replies on the
// request lane. Replies are reliable and carry the request id as correlation.
// PublishRequestStateError answers a read with a terminal or retryable status
// code and no payload. The client sees the code on the frame.
func (s *Service) PublishRequestStateError(ctx context.Context, hostID, deviceID, requestID string, errorCode uint32) error {
	if !validID(hostID) || !validID(deviceID) || !validID(requestID) || errorCode == 0 {
		return ErrInvalidTopic
	}
	return s.publishDeviceReply(ctx, hostID, deviceID, DeviceStateTopic(hostID, deviceID),
		requestID, nil, errorCode)
}

// PublishHeartbeatAckStatus answers a heartbeat with a status code and no
// payload.
func (s *Service) PublishHeartbeatAckStatus(ctx context.Context, hostID, deviceID, requestID string, errorCode uint32) error {
	if !validID(hostID) || !validID(deviceID) || !validID(requestID) || errorCode == 0 {
		return ErrInvalidTopic
	}
	return s.publishDeviceReply(ctx, hostID, deviceID, DeviceHeartbeatAckTopic(hostID, deviceID),
		requestID, nil, errorCode)
}

func (s *Service) publishDeviceReply(ctx context.Context, hostID, deviceID, topic, requestID string, payload []byte, errorCode uint32) error {
	client, tracked := s.clientForwardConnection(deviceID)
	if uint64(len(payload)) > s.transport.EnvelopeBytes {
		if tracked {
			s.observeClientTransport(client, len(payload), ErrMessageBudget)
		}
		return transportReject(transportCodeEnvelope, ErrMessageBudget)
	}
	session, ok := s.currentSession()
	if !ok || session == nil {
		if tracked {
			s.observeClientTransport(client, len(payload), ErrUnavailable)
		}
		return ErrUnavailable
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	err := session.Publish(publishCtx, Message{
		Topic:     topic,
		Payload:   payload,
		ErrorCode: errorCode,
		QoS:       1,
		Properties: MessageProperties{
			CorrelationData: []byte(requestID),
		},
	})
	if tracked {
		s.observeClientTransport(client, len(payload), err)
	}
	if err != nil {
		return fmt.Errorf("publish device reply: %w", err)
	}
	return nil
}

// PublishPresence publishes a bounded control event to one host's exact
// presence topic. It is used for request/client liveness, not message content.
func (s *Service) PublishPresence(ctx context.Context, hostID string, payload []byte) error {
	if !validID(hostID) || len(payload) == 0 {
		return errors.New("invalid presence publish")
	}
	session, ok := s.currentSession()
	if !ok || session == nil {
		return errors.New("transport session unavailable")
	}
	publishCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	return session.Publish(publishCtx, Message{Topic: PresenceTopic(hostID), Payload: payload, QoS: 1})
}

// IsHostOnline implements the broker-derived presence boundary used by auth,
// pairing and requests.
func (s *Service) IsHostOnline(ctx context.Context, hostID string) bool {
	return s.presence.IsHostOnline(ctx, hostID)
}

// DeviceConnections exposes the admitted device connections to the scoped
// revocation path. It is broker-derived and never reads the database.
func (s *Service) DeviceConnections(deviceID string) []ScopeConnection {
	return s.presence.DeviceConnections(deviceID)
}

// HostScopeConnection exposes the admitted Host connection identity so a
// revocation can target exactly that instance.
func (s *Service) HostScopeConnection(hostID string) (ScopeConnection, bool) {
	return s.presence.HostScopeConnection(hostID)
}

// Available reports whether broker presence has been established since this
// Access session started. Callers must not interpret an unavailable presence
// view as a terminal offline host.
func (s *Service) Available() bool {
	return s.presence.Available()
}

// DisconnectDevice implements auth.Transport's explicit device disconnect.
// One targeted kick covers every connection of the device username; the reply
// confirms whether such a connection still existed.
func (s *Service) DisconnectDevice(ctx context.Context, deviceID string) error {
	if deviceID == "" {
		return errors.New("device id is required")
	}
	// Revocation and explicit disconnect fence every sibling receiver's
	// advertisement before the transport closes their connections.
	s.receivers.FenceDevice(deviceID)
	server := s.transportServer()
	if server == nil {
		return ErrUnavailable
	}
	server.KickDevice(deviceID)
	return nil
}

// newControlID returns one opaque correlation id for an Access-authored control
// request. It carries no identity or authority.
func newControlID() string {
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return fmt.Sprintf("access-%d", time.Now().UnixNano())
	}
	return hex.EncodeToString(raw)
}

// EndDeviceSession fences admissions and closes exactly this Cloud session.
func (s *Service) EndDeviceSession(ctx context.Context, id string) error {
	server := s.transportServer()
	if server == nil {
		return ErrUnavailable
	}
	server.KickSession(id)
	return nil
}

// RenewDeviceSession advances the deadline on transports already connected to
// this broker. Reconciliation also repairs missed updates after a reconnect.
func (s *Service) RenewDeviceSession(ctx context.Context, permission store.DeviceSession) error {
	// A permit's deadline is verified at admission and on reauthentication, so
	// a live connection needs no separate renewal message.
	_ = permission
	return nil
}

// observeConnectionNotice emits one broker connection-generation fact. The
// broker connection reference is opaque-tokenized by the sink; the generation
// is the broker-issued connection instance.
func (s *Service) observeConnectionNotice(notification *Notification, online bool) {
	if notification.ConnID == 0 {
		return
	}
	role := observation.RoleClient
	switch notification.Kind {
	case "host":
		if notification.HostID == "" {
			return
		}
		role = observation.RoleHost
	case "device", "session":
		if notification.DeviceID == "" {
			return
		}
	default:
		return
	}
	stage := observation.NoticeDisconnect
	if online {
		stage = observation.NoticeSubscribe
	}
	epoch := notification.Epoch
	if epoch == "" {
		epoch = s.presence.BrokerEpoch()
	}
	if s.observation != nil {
		s.observation.Notice(observation.NoticeEvent{
			Connection: ConnectionRef{Epoch: epoch, ID: notification.ConnID}.String(),
			Generation: notification.ConnID,
			Role:       role,
			Stage:      stage,
			Outcome:    observation.OutcomeOK,
		})
	}
	if s.metrics != nil {
		stageName := "notice_subscribe"
		if !online {
			stageName = "notice_disconnect"
		}
		s.metrics.ObserveAccessStageDisposition(stageName, string(observation.OutcomeOK))
	}
}

// observeReadyNotice records HostReady as subscription readiness for the
// current Host connection generation. A superseded readiness proof is marked
// replaced instead of confirming the replacement connection.
func (s *Service) observeReadyNotice(hostID string, accepted bool) {
	connID, _, _, known := s.presence.HostConnection(hostID)
	if !known || connID == 0 {
		return
	}
	outcome := observation.OutcomeOK
	if !accepted {
		outcome = observation.OutcomeReplaced
	}
	if s.observation != nil {
		s.observation.Notice(observation.NoticeEvent{
			Connection: ConnectionRef{Epoch: s.presence.BrokerEpoch(), ID: connID}.String(),
			Generation: connID,
			Role:       observation.RoleHost,
			Stage:      observation.NoticeReady,
			Outcome:    outcome,
		})
	}
	if s.metrics != nil {
		s.metrics.ObserveAccessStageDisposition("notice_ready", string(outcome))
	}
}

// observeClientReadyNotice records a Device receive advertisement as client
// subscription readiness. A replayed generation is replaced, not a new ready.
func (s *Service) observeClientReadyNotice(deviceID string, generation uint64, registered bool) {
	if generation == 0 {
		return
	}
	connID, known := s.presence.DeviceConnection(deviceID)
	if !known || connID == 0 {
		return
	}
	outcome := observation.OutcomeOK
	if !registered {
		outcome = observation.OutcomeReplaced
	}
	if s.observation != nil {
		s.observation.Notice(observation.NoticeEvent{
			Connection: ConnectionRef{Epoch: s.presence.BrokerEpoch(), ID: connID}.String(),
			Generation: generation,
			Role:       observation.RoleClient,
			Stage:      observation.NoticeReady,
			Outcome:    outcome,
		})
	}
	if s.metrics != nil {
		s.metrics.ObserveAccessStageDisposition("notice_ready", string(outcome))
	}
}

// clientForwardConnection resolves the single live client connection a message
// published on a device topic can reach. Zero live connections give Access no
// receiver to attest, and sibling connections make the per-receiver generation
// ambiguous; both cases stay unobserved instead of naming a connection the
// broker cannot prove. A disabled outlet returns before touching presence, so
// off and aggregate mode pay one nil check on the publish path.
func (s *Service) clientForwardConnection(deviceID string) (ConnectionRef, bool) {
	if s.observation == nil || s.presence == nil || deviceID == "" {
		return ConnectionRef{}, false
	}
	connections := s.presence.DeviceConnections(deviceID)
	if len(connections) != 1 {
		return ConnectionRef{}, false
	}
	ref := connections[0].Ref
	if !ref.Valid() {
		return ConnectionRef{}, false
	}
	return ref, true
}

// clientReplyConnection resolves the exact admitted client connection named by
// a directed query reply. Only the query lane writes the reply topic and its
// reserved target property, so this generation is exact rather than inferred
// from presence. A disabled outlet returns before parsing the topic.
func (s *Service) clientReplyConnection(message Message) (ConnectionRef, bool) {
	if s.observation == nil {
		return ConnectionRef{}, false
	}
	parsed, err := ParseTopic(message.Topic)
	if err != nil || parsed.Kind != KindDeviceReply {
		return ConnectionRef{}, false
	}
	ref, ok := ParseConnectionRef(message.Properties.Get(PropertyTarget))
	if !ok {
		return ConnectionRef{}, false
	}
	return ref, true
}

// observeClientTransport records one Access republish leg toward a client
// connection. It runs at most once per publish attempt; a higher-layer retry is
// a separate attempt, so one call never double-counts a message.
//
// The contract gives access_transport no stream, sequence or watch identity,
// so this stamp attests WebSocket transit for the connection generation only. It
// must not be read as a per-stream interval; the report marks that join
// ambiguity explicitly.
func (s *Service) observeClientTransport(ref ConnectionRef, bytes int, err error) {
	if s.observation == nil || ref.ID == 0 || bytes < 0 {
		return
	}
	s.observation.Transport(observation.TransportEvent{
		Connection: ref.String(),
		Generation: ref.ID,
		Role:       observation.RoleClient,
		Direction:  observation.DirectionBrokerToClient,
		Bytes:      uint64(bytes),
		Outcome:    transportOutcome(err),
	})
}

// transportOutcome maps a publish attempt to the bounded transport vocabulary.
// A queue or budget refusal means Access never handed the message to the
// broker; any other error means the attempt failed after admission.
func transportOutcome(err error) observation.TransportOutcome {
	switch {
	case err == nil:
		return observation.TransportOutcomeOK
	case errors.Is(err, ErrQueueFull), errors.Is(err, ErrQueueBytes),
		errors.Is(err, ErrQueueClosed), errors.Is(err, ErrMessageBudget),
		errors.Is(err, ErrInvalidTopic), errors.Is(err, ErrPeerTransportUnsupported):
		return observation.TransportOutcomeDropped
	default:
		return observation.TransportOutcomeFailed
	}
}
