// Package ws is the WhaleRein node transport: one ordered, authenticated
// WebSocket connection per client, with explicit channels instead of WebSocket
// channels.
//
// The package never inspects an encrypted payload. It authenticates a
// principal from the handshake, authorizes the channels that principal may use
// and routes opaque protobuf bodies between connections.
package ws

import (
	"errors"
	"fmt"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

// Frame types. The numeric values match whalerein.v1.WsFrameType.
const (
	TypeSubscribe   uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_SUBSCRIBE)
	TypeUnsubscribe uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_UNSUBSCRIBE)
	TypePublish     uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_PUBLISH)
	TypeDeliver     uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_DELIVER)
	TypeAck         uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_ACK)
	TypeReauth      uint8 = uint8(whalereinv1.WsFrameType_WS_FRAME_TYPE_REAUTH)
)

// Subprotocol is the WebSocket subprotocol every client must request.
const Subprotocol = "whalerein.v1"

// MaxFrameSize is the default hard bound for one frame.
const MaxFrameSize = 1 << 20

// Close codes in the application range (RFC 6455 private-use 4000-4999).
const (
	// ClosePolicyViolation reports a non-quota policy violation that the socket
	// cannot continue after. Quota blocks, including a blocked-principal REAUTH,
	// use CloseQuotaExceeded instead.
	ClosePolicyViolation = 4400
	ClosePermitExpired   = 4401
	CloseReauthFailed    = 4402
	CloseRevoked         = 4403
	CloseSlowConsumer    = 4408
	// CloseIdleTimeout reports a peer that stopped answering keepalives. It is
	// not a permit expiry: a reconnect with the same or a fresh permit works.
	CloseIdleTimeout = 4409
	// CloseQuotaExceeded reports an active workspace quota block. It is a
	// retryable cost-control close, not a revocation: the client keeps its
	// pairing and grants and reconnects after the quota reset.
	CloseQuotaExceeded = 4410
)

// Stable frame errors.
var (
	ErrShortFrame = errors.New("ws: frame is malformed")
	ErrFrameType  = errors.New("ws: unknown frame type")
	ErrFrameSize  = errors.New("ws: frame exceeds the configured bound")
	ErrFrameFlags = errors.New("ws: unknown frame flags")
)

// Frame is one transport envelope backed by whalerein.v1.WsFrame. Body is
// opaque to this package.
type Frame struct {
	Type      uint8
	Flags     uint16
	MessageID uint64
	Deadline  int64
	ErrorCode uint32
	// Reason is the optional shared ErrorCode explaining a retryable status;
	// RetryAfterMs is the optional server backoff hint. Zero means absent.
	Reason       uint32
	RetryAfterMs uint32
	Channel      string
	Correlation  string
	Body         []byte
	// deliveryFence is the principal fence epoch captured when a server-authored
	// delivery was queued. It is transport-local metadata (never encoded) used to
	// re-check queued bytes at final delivery after a revocation moved the fence.
	deliveryFence uint64
}

// Encode renders the frame as a canonical protobuf whalerein.v1.WsFrame.
func Encode(frame Frame) ([]byte, error) {
	if !knownType(frame.Type) {
		return nil, ErrFrameType
	}
	if frame.Flags&^flagReliable != 0 {
		return nil, ErrFrameFlags
	}
	if len(frame.Channel) > 0xffff || len(frame.Correlation) > 0xffff || len(frame.Body) > MaxFrameSize {
		return nil, ErrFrameSize
	}
	wire := &whalereinv1.WsFrame{
		Type:           whalereinv1.WsFrameType(frame.Type),
		Flags:          uint32(frame.Flags),
		MessageId:      frame.MessageID,
		DeadlineUnixMs: frame.Deadline,
		ErrorCode:      frame.ErrorCode,
		Reason:         whalereinv1.ErrorCode(frame.Reason),
		RetryAfterMs:   frame.RetryAfterMs,
		Channel:        frame.Channel,
		Body:           frame.Body,
	}
	if frame.Correlation != "" {
		wire.Correlation = []byte(frame.Correlation)
	}
	raw, err := proto.Marshal(wire)
	if err != nil {
		return nil, ErrShortFrame
	}
	if len(raw) > MaxFrameSize {
		return nil, ErrFrameSize
	}
	return raw, nil
}

// Decode parses one canonical protobuf whalerein.v1.WsFrame and enforces the
// configured size bound.
func Decode(raw []byte, max int) (Frame, error) {
	if max <= 0 {
		max = MaxFrameSize
	}
	if len(raw) == 0 || len(raw) > max {
		return Frame{}, ErrFrameSize
	}
	var wire whalereinv1.WsFrame
	if err := proto.Unmarshal(raw, &wire); err != nil {
		return Frame{}, ErrShortFrame
	}
	if wire.Type < 0 || wire.Type > 255 || !knownType(uint8(wire.Type)) {
		return Frame{}, ErrFrameType
	}
	if wire.Flags&^uint32(flagReliable) != 0 {
		return Frame{}, ErrFrameFlags
	}
	return Frame{
		Type:         uint8(wire.Type),
		Flags:        uint16(wire.Flags),
		MessageID:    wire.MessageId,
		Deadline:     wire.DeadlineUnixMs,
		ErrorCode:    wire.ErrorCode,
		Reason:       uint32(wire.Reason),
		RetryAfterMs: wire.RetryAfterMs,
		Channel:      wire.Channel,
		Correlation:  string(wire.Correlation),
		Body:         wire.Body,
	}, nil
}

func knownType(value uint8) bool {
	switch value {
	case TypeSubscribe, TypeUnsubscribe, TypePublish, TypeDeliver,
		TypeAck, TypeReauth:
		return true
	default:
		return false
	}
}

func (f Frame) String() string {
	return fmt.Sprintf("ws frame type=%d channel=%q id=%d", f.Type, f.Channel, f.MessageID)
}
