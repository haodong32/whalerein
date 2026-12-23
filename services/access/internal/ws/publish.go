package ws

import (
	"context"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

// PublishAndAwait publishes a transient host request and waits for the matching
// HostResult. Pairing claims and revocation notices use this path.
func (s *Server) PublishAndAwait(ctx context.Context, hostID string, request *whalereinv1.HostRequest, timeout time.Duration) (*whalereinv1.HostResult, error) {
	if s == nil {
		return nil, ErrUnavailable
	}
	if request == nil || request.GetRequestId() == "" {
		return nil, errors.New("ws: request id is required")
	}
	if timeout <= 0 {
		timeout = 15 * time.Second
	}
	channel := make(chan *whalereinv1.HostResult, 1)
	s.relay.transientMu.Lock()
	if _, exists := s.relay.transient[request.GetRequestId()]; exists {
		s.relay.transientMu.Unlock()
		return nil, errors.New("ws: duplicate transient request id")
	}
	s.relay.transient[request.GetRequestId()] = channel
	s.relay.transientMu.Unlock()
	defer func() {
		s.relay.transientMu.Lock()
		delete(s.relay.transient, request.GetRequestId())
		s.relay.transientMu.Unlock()
	}()

	if err := s.PublishRequest(ctx, hostID, request); err != nil {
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

// PublishMessage publishes one ServerMessage directly onto its canonical
// WebSocket channel. Host request channels wait for peer acknowledgement: a
// short Host reconnect gap is tolerated, while a Host that is genuinely offline
// fails the publish immediately instead of holding the caller.
func (s *Server) PublishMessage(ctx context.Context, message ServerMessage) error {
	if s == nil {
		return ErrUnavailable
	}
	parsed, err := ParseChannel(message.Channel)
	if err != nil {
		return ErrInvalidChannel
	}
	if parsed.Kind == ChannelHost && parsed.Verb == VerbRequest {
		waitCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
		defer cancel()
		if !s.PublishHostRequestAcknowledged(waitCtx, message.Channel, message.Body, message.Correlation, message.Deadline, message.ErrorCode) {
			return fmt.Errorf("publish message: %w", ErrPublishNotAcknowledged)
		}
		return nil
	}
	s.PublishWithCode(message.Channel, message.Body, message.Correlation, !isLiveChannel(message.Channel), message.Deadline, message.ErrorCode)
	return nil
}

// PublishRequest sends a binary protobuf HostRequest to one Host's request
// channel and waits for the Host to acknowledge receipt.
func (s *Server) PublishRequest(ctx context.Context, hostID string, request *whalereinv1.HostRequest) error {
	if s == nil {
		return ErrUnavailable
	}
	if request == nil {
		return errors.New("ws: request is required")
	}
	if !identifier.ValidHostID(hostID) {
		return ErrInvalidChannel
	}
	if request.GetHostId() != "" && request.GetHostId() != hostID {
		return errors.New("ws: request host mismatch")
	}
	cloned := proto.Clone(request).(*whalereinv1.HostRequest)
	cloned.RelayVersion = RelayEpoch
	payload, err := proto.Marshal(cloned)
	if err != nil {
		return fmt.Errorf("marshal host request: %w", err)
	}
	waitCtx, cancel := context.WithTimeout(ctx, s.publishTimeout())
	defer cancel()
	if !s.PublishHostRequestAcknowledged(waitCtx, HostRequestChannel(hostID), payload, "", time.Time{}, 0) {
		return fmt.Errorf("publish host request: %w", ErrPublishNotAcknowledged)
	}
	return nil
}

// PublishDeviceEvent republishes an already validated EventEnvelope to one
// Device's event channel.
func (s *Server) PublishDeviceEvent(_ context.Context, hostID, deviceID string, payload []byte) error {
	if s == nil {
		return ErrUnavailable
	}
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) {
		return ErrInvalidChannel
	}
	var event whalereinv1.EventEnvelope
	if err := proto.Unmarshal(payload, &event); err != nil {
		return transportReject(transportCodeHeader, ErrPeerTransportUnsupported)
	}
	if err := validateRelayEpoch(event.GetRelayVersion()); err != nil {
		return err
	}
	if event.GetDeviceId() != "" && event.GetDeviceId() != deviceID {
		return transportReject(transportCodeChannel, ErrInvalidChannel)
	}
	s.Publish(DeviceEventChannel(hostID, deviceID), payload, "", true, time.Time{})
	return nil
}

// PublishValidatedDeviceEvent publishes an EventEnvelope whose protobuf
// structure, device scope, and relay epoch were already verified by
// EventRouter, avoiding a redundant second proto.Unmarshal and ciphertext copy.
func (s *Server) PublishValidatedDeviceEvent(_ context.Context, hostID, deviceID string, payload []byte) error {
	if s == nil {
		return ErrUnavailable
	}
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) {
		return ErrInvalidChannel
	}
	s.Publish(DeviceEventChannel(hostID, deviceID), payload, "", true, time.Time{})
	return nil
}

// PublishDeviceNotice publishes one RequestStateNotice on the Device notice
// channel.
func (s *Server) PublishDeviceNotice(_ context.Context, hostID, deviceID string, notice *whalereinv1.RequestStateNotice) error {
	if s == nil {
		return ErrUnavailable
	}
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) {
		return ErrInvalidChannel
	}
	if notice == nil || notice.GetRequestId() == "" {
		return errors.New("ws: notice is required")
	}
	if notice.GetHostId() != "" && notice.GetHostId() != hostID {
		return transportReject(transportCodeChannel, ErrInvalidChannel)
	}
	if notice.GetDeviceId() != "" && notice.GetDeviceId() != deviceID {
		return transportReject(transportCodeChannel, ErrInvalidChannel)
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
	if uint64(len(payload)) > s.relay.transport.EnvelopeBytes {
		return transportReject(transportCodeEnvelope, ErrMessageBudget)
	}
	s.Publish(DeviceNoticeChannel(hostID, deviceID), payload, "", true, time.Time{})
	return nil
}

// PublishRequestReceipt sends an authoritative submission receipt on the
// Device's server-only receipt channel.
func (s *Server) PublishRequestReceipt(_ context.Context, hostID, deviceID string, receipt *whalereinv1.RequestReceipt) error {
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		receipt == nil || !identifier.ValidOpaqueID(receipt.GetRequestId(), identifier.MaxOpaqueIDBytes) {
		return ErrInvalidChannel
	}
	payload, err := proto.Marshal(receipt)
	if err != nil {
		return fmt.Errorf("marshal request receipt: %w", err)
	}
	return s.publishDeviceReply(DeviceReceiptChannel(hostID, deviceID), receipt.GetRequestId(), payload, 0, ReplyHint{})
}

// PublishRequestReceiptError answers a submission with a status code and no
// payload, preserving the retryability of temporary failures.
func (s *Server) PublishRequestReceiptError(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ReplyHint) error {
	// requestID is the frame correlation, not a channel segment: it keeps the
	// opaque identifier alphabet ("/", "#", "+", "*" are valid).
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		!identifier.ValidOpaqueID(requestID, identifier.MaxOpaqueIDBytes) || errorCode == 0 {
		return ErrInvalidChannel
	}
	return s.publishDeviceReply(DeviceReceiptChannel(hostID, deviceID), requestID, nil, errorCode, hint)
}

// PublishRequestState sends an authoritative request state on the Device's
// server-only state channel.
func (s *Server) PublishRequestState(_ context.Context, hostID, deviceID string, state *whalereinv1.RequestState) error {
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		state == nil || !identifier.ValidOpaqueID(state.GetRequestId(), identifier.MaxOpaqueIDBytes) {
		return ErrInvalidChannel
	}
	payload, err := proto.Marshal(state)
	if err != nil {
		return fmt.Errorf("marshal request state: %w", err)
	}
	return s.publishDeviceReply(DeviceStateChannel(hostID, deviceID), state.GetRequestId(), payload, 0, ReplyHint{})
}

// PublishRequestStateError answers a read with a status code and no payload.
func (s *Server) PublishRequestStateError(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ReplyHint) error {
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		!identifier.ValidOpaqueID(requestID, identifier.MaxOpaqueIDBytes) || errorCode == 0 {
		return ErrInvalidChannel
	}
	return s.publishDeviceReply(DeviceStateChannel(hostID, deviceID), requestID, nil, errorCode, hint)
}

// PublishHeartbeatAck confirms one renewed client lease on the Device's
// server-only heartbeat-ack channel.
func (s *Server) PublishHeartbeatAck(_ context.Context, hostID, deviceID, requestID string) error {
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		!identifier.ValidOpaqueID(requestID, identifier.MaxOpaqueIDBytes) {
		return ErrInvalidChannel
	}
	return s.publishDeviceReply(DeviceHeartbeatAckChannel(hostID, deviceID), requestID, nil, 0, ReplyHint{})
}

// PublishHeartbeatAckStatus answers a heartbeat with a status code and no payload.
func (s *Server) PublishHeartbeatAckStatus(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ReplyHint) error {
	if !identifier.ValidHostID(hostID) || !identifier.ValidDeviceID(deviceID) ||
		!identifier.ValidOpaqueID(requestID, identifier.MaxOpaqueIDBytes) || errorCode == 0 {
		return ErrInvalidChannel
	}
	return s.publishDeviceReply(DeviceHeartbeatAckChannel(hostID, deviceID), requestID, nil, errorCode, hint)
}

func (s *Server) publishDeviceReply(channel, requestID string, payload []byte, errorCode uint32, hint ReplyHint) error {
	if s == nil {
		return ErrUnavailable
	}
	if uint64(len(payload)) > s.relay.transport.EnvelopeBytes {
		return transportReject(transportCodeEnvelope, ErrMessageBudget)
	}
	s.publishWithHint(channel, payload, requestID, true, time.Time{}, errorCode, hint)
	return nil
}

func (s *Server) publishTimeout() time.Duration {
	if s != nil && s.relay != nil && s.relay.publishTimeout > 0 {
		return s.relay.publishTimeout
	}
	return defaultPublishTimeout
}

// Presence & lifecycle helpers backed directly by the live WebSocket Registry.

func (s *Server) IsHostOnline(_ context.Context, hostID string) bool {
	return s != nil && s.registry.HostOnline(hostID)
}

func (s *Server) HostPresence(hostID string) (online, known bool) {
	if s == nil {
		return false, false
	}
	return s.registry.HostOnline(hostID), true
}

func (s *Server) Available() bool { return s != nil }
func (s *Server) Ready() bool     { return s != nil }

func (s *Server) SupportsPairing(_ string) bool { return s != nil }

func (s *Server) ServingCounts() (hosts, devices int) {
	if s == nil {
		return 0, 0
	}
	return s.registry.ServingCounts()
}

func (s *Server) ConnectedDeviceIDs() map[string]bool {
	if s == nil {
		return nil
	}
	return s.registry.ConnectedDeviceIDs()
}

func (s *Server) DeviceConnections(deviceID string) []store.ScopeConnection {
	if s == nil {
		return nil
	}
	return s.registry.DeviceConnections(deviceID)
}

func (s *Server) DeviceConnectionSession(deviceID string, ref store.ConnectionRef) (string, bool) {
	if s == nil {
		return "", false
	}
	return s.registry.DeviceConnectionSession(deviceID, ref)
}

// HostConnections returns every live connection of one Host ordered oldest to
// newest so revocation can freeze the complete reconnect-overlap set.
func (s *Server) HostConnections(hostID string) []store.ScopeConnection {
	if s == nil {
		return nil
	}
	return s.registry.HostConnections(hostID)
}

func (s *Server) HostScopeConnection(hostID string) (store.ScopeConnection, bool) {
	if s == nil {
		return store.ScopeConnection{}, false
	}
	return s.registry.HostScopeConnection(hostID)
}

func (s *Server) EndDeviceSession(_ context.Context, sessionID string) error {
	if s == nil {
		return ErrUnavailable
	}
	s.KickSession(sessionID)
	return nil
}
