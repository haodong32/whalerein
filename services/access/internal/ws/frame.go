// Package ws is the WhaleRein node transport: one ordered, authenticated
// WebSocket connection per client, with explicit channels instead of WebSocket
// topics.
//
// The package never inspects an encrypted payload. It authenticates a
// principal from the handshake, authorizes the channels that principal may use
// and routes opaque protobuf bodies between connections.
package ws

import (
	"encoding/binary"
	"errors"
	"fmt"
)

// Frame types. The numeric values are part of the wire contract.
const (
	TypeSubscribe   uint8 = 1
	TypeUnsubscribe uint8 = 2
	TypePublish     uint8 = 3
	TypeDeliver     uint8 = 4
	TypeAck         uint8 = 5
	TypePing        uint8 = 6
	TypePong        uint8 = 7
	TypeReauth      uint8 = 8
	TypeClose       uint8 = 9
)

// FrameVersion is the only accepted envelope version.
const FrameVersion uint8 = 1

// Subprotocol is the WebSocket subprotocol every client must request.
const Subprotocol = "whalerein.v1"

// MaxFrameSize is the default hard bound for one frame.
const MaxFrameSize = 1 << 20

// Close codes in the application range.
const (
	// ClosePolicyViolation reports a request the principal may not make. It is
	// not a revocation: the client may stay connected and correct the request.
	ClosePolicyViolation = 4400
	ClosePermitExpired   = 4401
	CloseReauthFailed    = 4402
	CloseRevoked         = 4403
	CloseSlowConsumer    = 4408
	// CloseIdleTimeout reports a peer that stopped answering keepalives. It is
	// not a permit expiry: a reconnect with the same or a fresh permit works.
	CloseIdleTimeout = 4409
)

// Stable frame errors.
var (
	ErrShortFrame   = errors.New("ws: frame is truncated")
	ErrFrameVersion = errors.New("ws: unsupported frame version")
	ErrFrameType    = errors.New("ws: unknown frame type")
	ErrFrameSize    = errors.New("ws: frame exceeds the configured bound")
	ErrFrameFlags   = errors.New("ws: unknown frame flags")
	ErrFrameSeq     = errors.New("ws: reserved sequence field must be zero")
)

// frameOverhead is the fixed part: version, type, flags, three 64-bit fields,
// one 32-bit field and three 16/16/32-bit length prefixes.
const frameOverhead = 1 + 1 + 2 + 8 + 8 + 8 + 4 + 2 + 2 + 4

// Frame is one transport envelope. Body is opaque to this package.
type Frame struct {
	Type        uint8
	Flags       uint16
	MessageID   uint64
	Seq         uint64
	Deadline    int64
	ErrorCode   uint32
	Channel     string
	Correlation string
	Body        []byte
}

// Encode renders the frame in the fixed big-endian layout.
func Encode(frame Frame) ([]byte, error) {
	if !knownType(frame.Type) {
		return nil, ErrFrameType
	}
	if err := validFrameFields(frame); err != nil {
		return nil, err
	}
	if len(frame.Channel) > 0xffff || len(frame.Correlation) > 0xffff || len(frame.Body) > MaxFrameSize {
		return nil, ErrFrameSize
	}
	total := frameOverhead + len(frame.Channel) + len(frame.Correlation) + len(frame.Body)
	if total > MaxFrameSize {
		return nil, ErrFrameSize
	}
	raw := make([]byte, total)
	raw[0] = FrameVersion
	raw[1] = frame.Type
	binary.BigEndian.PutUint16(raw[2:], frame.Flags)
	binary.BigEndian.PutUint64(raw[4:], frame.MessageID)
	binary.BigEndian.PutUint64(raw[12:], frame.Seq)
	binary.BigEndian.PutUint64(raw[20:], uint64(frame.Deadline))
	binary.BigEndian.PutUint32(raw[28:], frame.ErrorCode)
	offset := 32
	binary.BigEndian.PutUint16(raw[offset:], uint16(len(frame.Channel)))
	offset += 2
	copy(raw[offset:], frame.Channel)
	offset += len(frame.Channel)
	binary.BigEndian.PutUint16(raw[offset:], uint16(len(frame.Correlation)))
	offset += 2
	copy(raw[offset:], frame.Correlation)
	offset += len(frame.Correlation)
	binary.BigEndian.PutUint32(raw[offset:], uint32(len(frame.Body)))
	offset += 4
	copy(raw[offset:], frame.Body)
	return raw, nil
}

// validFrameFields enforces the reserved parts of the envelope. Only
// flagReliable is defined; Seq is reserved and must stay zero on every frame.
func validFrameFields(frame Frame) error {
	if frame.Flags&^flagReliable != 0 {
		return ErrFrameFlags
	}
	if frame.Seq != 0 {
		return ErrFrameSeq
	}
	return nil
}

// Decode parses one frame and enforces the configured size bound.
func Decode(raw []byte, max int) (Frame, error) {
	if max <= 0 {
		max = MaxFrameSize
	}
	if len(raw) > max || len(raw) < frameOverhead {
		return Frame{}, ErrFrameSize
	}
	if raw[0] != FrameVersion {
		return Frame{}, ErrFrameVersion
	}
	frame := Frame{
		Type:      raw[1],
		Flags:     binary.BigEndian.Uint16(raw[2:]),
		MessageID: binary.BigEndian.Uint64(raw[4:]),
		Seq:       binary.BigEndian.Uint64(raw[12:]),
		Deadline:  int64(binary.BigEndian.Uint64(raw[20:])),
		ErrorCode: binary.BigEndian.Uint32(raw[28:]),
	}
	if !knownType(frame.Type) {
		return Frame{}, ErrFrameType
	}
	if err := validFrameFields(frame); err != nil {
		return Frame{}, err
	}
	offset := 32
	channel, offset, err := readString(raw, offset)
	if err != nil {
		return Frame{}, err
	}
	correlation, offset, err := readString(raw, offset)
	if err != nil {
		return Frame{}, err
	}
	if len(raw)-offset < 4 {
		return Frame{}, ErrShortFrame
	}
	bodyLen := int(binary.BigEndian.Uint32(raw[offset:]))
	offset += 4
	if bodyLen < 0 || len(raw)-offset != bodyLen {
		return Frame{}, ErrShortFrame
	}
	frame.Channel = channel
	frame.Correlation = correlation
	if bodyLen > 0 {
		frame.Body = raw[offset : offset+bodyLen]
	}
	return frame, nil
}

func readString(raw []byte, offset int) (string, int, error) {
	if len(raw)-offset < 2 {
		return "", 0, ErrShortFrame
	}
	size := int(binary.BigEndian.Uint16(raw[offset:]))
	offset += 2
	if size < 0 || len(raw)-offset < size {
		return "", 0, ErrShortFrame
	}
	return string(raw[offset : offset+size]), offset + size, nil
}

func knownType(value uint8) bool {
	switch value {
	case TypeSubscribe, TypeUnsubscribe, TypePublish, TypeDeliver,
		TypeAck, TypePing, TypePong, TypeReauth, TypeClose:
		return true
	default:
		return false
	}
}

func (f Frame) String() string {
	return fmt.Sprintf("ws frame type=%d channel=%q id=%d", f.Type, f.Channel, f.MessageID)
}
