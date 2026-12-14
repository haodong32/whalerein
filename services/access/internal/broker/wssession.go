package broker

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// WSConnector is Access's in-process transport session. Access is not a client
// of an external broker any more: it routes messages through the WebSocket
// registry it also serves.
type WSConnector struct {
	server   *ws.Server
	dispatch func(Message)
	logger   *slog.Logger
	now      func() time.Time
}

// NewWSConnector builds the in-process transport. SetServer completes it before
// the service starts: the WebSocket server needs the auth service, which in
// turn needs this broker.
func NewWSConnector(dispatch func(Message), logger *slog.Logger) *WSConnector {
	return &WSConnector{
		dispatch: dispatch,
		logger:   logger,
		now:      func() time.Time { return time.Now().UTC() },
	}
}

// SetServer installs the served transport.
func (c *WSConnector) SetServer(server *ws.Server) { c.server = server }

// Server returns the served transport, or nil before startup completes.
func (c *WSConnector) Server() *ws.Server {
	if c == nil {
		return nil
	}
	return c.server
}

// Connect returns the one in-process session. Reconnection is meaningless for
// a local registry, so the session lives as long as the caller context.
func (c *WSConnector) Connect(ctx context.Context) (Session, error) {
	if c.server == nil {
		return nil, errors.New("broker: websocket transport is not configured")
	}
	sessionCtx, cancel := context.WithCancel(ctx)
	return &wsSession{connector: c, ctx: sessionCtx, cancel: cancel, done: make(chan struct{})}, nil
}

type wsSession struct {
	connector *WSConnector
	ctx       context.Context
	cancel    context.CancelFunc
	done      chan struct{}
	detach    func()
	once      bool
}

// reliableAckTimeout bounds how long one reliable publish waits for the peer
// acknowledgement that makes "published" true.
const reliableAckTimeout = 5 * time.Second

func (s *wsSession) Publish(ctx context.Context, message Message) error {
	channel, ok := ChannelForTopic(message.Topic)
	if !ok {
		return ErrInvalidTopic
	}
	deadline := time.Time{}
	if message.Properties.MessageExpiry != nil {
		deadline = s.connector.now().Add(time.Duration(*message.Properties.MessageExpiry) * time.Second)
	}
	if message.Properties.RequireAck {
		waitCtx, cancel := context.WithTimeout(ctx, reliableAckTimeout)
		defer cancel()
		if !s.connector.server.PublishAcknowledged(waitCtx, channel, message.Payload,
			string(message.Properties.CorrelationData), deadline, message.ErrorCode) {
			return ErrPublishNotAcknowledged
		}
		return nil
	}
	s.connector.server.PublishWithCode(channel, message.Payload, string(message.Properties.CorrelationData),
		message.QoS > 0, deadline, message.ErrorCode)
	return nil
}

func (s *wsSession) Subscribe(_ context.Context, topics []string, _ byte) error {
	patterns := make([]string, 0, len(topics))
	for _, topic := range topics {
		pattern, ok := ChannelPatternForFilter(topic)
		if !ok {
			return ErrInvalidTopic
		}
		patterns = append(patterns, pattern)
	}
	if s.detach != nil {
		s.detach()
	}
	s.detach = s.connector.server.AttachServer(patterns, func(message ws.ServerMessage) {
		topic, ok := TopicForChannel(message.Channel)
		if !ok {
			return
		}
		inbound := messageFromServer(message, topic)
		properties, ok := inboundProperties(message, topic)
		if !ok {
			return
		}
		inbound.Properties = properties
		s.connector.dispatch(inbound)
	})
	return nil
}

func (s *wsSession) Done() <-chan struct{} { return s.done }

func (s *wsSession) Close() error {
	if !s.once {
		s.once = true
		if s.detach != nil {
			s.detach()
		}
		s.cancel()
		close(s.done)
	}
	return nil
}

// ChannelForTopic maps one wire topic to its WebSocket channel. The two names
// are the same shape; only the root and the device segment differ.
func ChannelForTopic(topic string) (string, bool) {
	if !strings.HasPrefix(topic, topicRoot) {
		return "", false
	}
	parts := strings.Split(strings.TrimPrefix(topic, topicRoot), "/")
	if len(parts) < 2 || parts[0] == "" {
		return "", false
	}
	if len(parts) >= 3 && parts[1] == "d" {
		parts[1] = "device"
	}
	return "host/" + strings.Join(parts, "/"), true
}

// TopicForChannel is the inverse of ChannelForTopic.
func TopicForChannel(channel string) (string, bool) {
	if !strings.HasPrefix(channel, "host/") {
		return "", false
	}
	parts := strings.Split(strings.TrimPrefix(channel, "host/"), "/")
	if len(parts) < 2 || parts[0] == "" {
		return "", false
	}
	if len(parts) >= 3 && parts[1] == "device" {
		parts[1] = "d"
	}
	return topicRoot + strings.Join(parts, "/"), true
}

// inboundProperties maps one WebSocket server frame to the broker property
// subset the relay contract uses. The WebSocket lane has no response-topic or
// connection property: a device query's reply lane is fixed by its channel,
// and the query waiter binds to the authenticated publisher connection.
func inboundProperties(message ws.ServerMessage, topic string) (MessageProperties, bool) {
	var properties MessageProperties
	if parsed, err := ParseTopic(topic); err == nil && parsed.Kind == KindDeviceQuery {
		properties.ResponseTopic = DeviceReplyTopic(parsed.HostID, parsed.DeviceID)
	}
	if ref := message.Publisher.Connection; ref.ID != 0 {
		properties.UserProperties = append(properties.UserProperties,
			UserProperty{Key: PropertyConnection, Value: fmt.Sprintf("%s:%d", ref.Epoch, ref.ID)})
	}
	if message.Correlation != "" {
		properties.CorrelationData = []byte(message.Correlation)
	}
	if !message.Deadline.IsZero() {
		remaining := time.Until(message.Deadline)
		if remaining <= 0 {
			return MessageProperties{}, false
		}
		seconds := uint32(remaining / time.Second)
		properties.MessageExpiry = &seconds
	}
	return properties, true
}

// ChannelPatternForFilter maps one WebSocket subscription filter to a channel
// pattern where `+` becomes a one-segment `*`.
func ChannelPatternForFilter(filter string) (string, bool) {
	pattern, ok := ChannelForTopic(filter)
	if !ok {
		return "", false
	}
	segments := strings.Split(pattern, "/")
	for index, segment := range segments {
		if segment == "+" {
			segments[index] = "*"
		}
	}
	return strings.Join(segments, "/"), true
}

// messageFromServer converts one routed transport message into the broker
// message. It carries the authenticated publisher so downstream handlers never
// infer identity from a channel name.
func messageFromServer(message ws.ServerMessage, topic string) Message {
	return Message{
		Topic:   topic,
		Payload: message.Body,
		QoS:     1,
		Publisher: Publisher{
			Kind:       message.Publisher.Kind,
			HostID:     message.Publisher.HostID,
			DeviceID:   message.Publisher.DeviceID,
			SessionID:  message.Publisher.SessionID,
			Connection: ConnectionRef{Epoch: message.Publisher.Connection.Epoch, ID: message.Publisher.Connection.ID},
		},
	}
}
