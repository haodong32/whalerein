// Command wsrequestlane drives the durable command lane over the Access
// WebSocket transport. The container integration suite owns no protobuf
// runtime, so this helper exposes submit/read/heartbeat as JSON over stdin and
// stdout while the wire stays protobuf.
package main

import (
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strconv"
	"time"

	"github.com/gorilla/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

const (
	frameVersion uint8 = 1

	frameSubscribe uint8 = 1
	framePublish   uint8 = 3
	frameDeliver   uint8 = 4
	frameAck       uint8 = 5
	framePing      uint8 = 6
	framePong      uint8 = 7
	frameClose     uint8 = 9

	wsSubprotocol = "whalerein.v1"
	callTimeout   = 20 * time.Second
)

type wireFrame struct {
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

func encodeFrame(frame wireFrame) []byte {
	// The fixed header is 32 bytes; the three big-endian length prefixes add
	// another 8 bytes before their fields.
	raw := make([]byte, 32+2+len(frame.Channel)+2+len(frame.Correlation)+4+len(frame.Body))
	raw[0] = frameVersion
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
	return raw
}

func decodeFrame(raw []byte) (wireFrame, error) {
	if len(raw) < 40 || raw[0] != frameVersion {
		return wireFrame{}, errors.New("invalid frame header")
	}
	frame := wireFrame{
		Type:      raw[1],
		Flags:     binary.BigEndian.Uint16(raw[2:]),
		MessageID: binary.BigEndian.Uint64(raw[4:]),
		Seq:       binary.BigEndian.Uint64(raw[12:]),
		Deadline:  int64(binary.BigEndian.Uint64(raw[20:])),
		ErrorCode: binary.BigEndian.Uint32(raw[28:]),
	}
	offset := 32
	if offset+2 > len(raw) {
		return wireFrame{}, errors.New("truncated channel length")
	}
	channelLength := int(binary.BigEndian.Uint16(raw[offset:]))
	offset += 2
	if offset+channelLength+2 > len(raw) {
		return wireFrame{}, errors.New("truncated channel")
	}
	frame.Channel = string(raw[offset : offset+channelLength])
	offset += channelLength
	correlationLength := int(binary.BigEndian.Uint16(raw[offset:]))
	offset += 2
	if offset+correlationLength+4 > len(raw) {
		return wireFrame{}, errors.New("truncated correlation")
	}
	frame.Correlation = string(raw[offset : offset+correlationLength])
	offset += correlationLength
	bodyLength := int(binary.BigEndian.Uint32(raw[offset:]))
	offset += 4
	if offset+bodyLength != len(raw) {
		return wireFrame{}, errors.New("truncated body")
	}
	frame.Body = append([]byte(nil), raw[offset:]...)
	return frame, nil
}

type requestInput struct {
	RequestID       string `json:"requestId"`
	HostID          string `json:"hostId"`
	DeviceID        string `json:"deviceId"`
	Kind            string `json:"kind"`
	CommandID       string `json:"commandId"`
	ProtocolVersion uint32 `json:"protocolVersion"`
	ChannelID       string `json:"channelId"`
	RelayVersion    uint32 `json:"relayVersion"`
	TraceID         string `json:"traceId"`
	Body            string `json:"body"`
	PayloadDigest   string `json:"payloadDigest"`
	ExpiresAtUnixMs int64  `json:"expiresAtUnixMs"`
}

type result struct {
	Status  int             `json:"status"`
	Receipt json.RawMessage `json:"receipt,omitempty"`
	State   json.RawMessage `json:"state,omitempty"`
	Error   string          `json:"error,omitempty"`
}

type lane struct {
	conn   *websocket.Conn
	wsURL  string
	nextID uint64
	device string
}

func dial(wsURL, token string) (*websocket.Conn, error) {
	header := map[string][]string{
		"Authorization":          {"Bearer " + token},
		"Sec-WebSocket-Protocol": {wsSubprotocol},
	}
	conn, response, err := websocket.DefaultDialer.Dial(wsURL, header)
	if err != nil {
		if response != nil {
			return nil, fmt.Errorf("handshake failed: HTTP %d", response.StatusCode)
		}
		return nil, fmt.Errorf("handshake failed: %w", err)
	}
	return conn, nil
}

func newLane(wsURL, token, device string) (*lane, error) {
	conn, err := dial(wsURL, token)
	if err != nil {
		return nil, err
	}
	return &lane{conn: conn, wsURL: wsURL, device: device}, nil
}

func (l *lane) close() { _ = l.conn.Close() }

func (l *lane) write(frame wireFrame) error {
	return l.conn.WriteMessage(websocket.BinaryMessage, encodeFrame(frame))
}

func (l *lane) subscribe(channels ...string) error {
	ids := make([]uint64, 0, len(channels))
	for _, channel := range channels {
		l.nextID++
		ids = append(ids, l.nextID)
		if err := l.write(wireFrame{
			Type:      frameSubscribe,
			Flags:     1,
			MessageID: l.nextID,
			Channel:   channel,
		}); err != nil {
			return err
		}
	}
	pending := map[uint64]bool{}
	for _, id := range ids {
		pending[id] = true
	}
	deadline := time.Now().Add(callTimeout)
	for len(pending) > 0 {
		if time.Now().After(deadline) {
			return errors.New("subscribe acknowledgement timeout")
		}
		_ = l.conn.SetReadDeadline(time.Now().Add(callTimeout))
		_, raw, err := l.conn.ReadMessage()
		if err != nil {
			return err
		}
		frame, err := decodeFrame(raw)
		if err != nil {
			return err
		}
		switch frame.Type {
		case frameAck:
			if pending[frame.MessageID] {
				delete(pending, frame.MessageID)
				if frame.ErrorCode != 0 {
					return fmt.Errorf("subscribe refused with code %d", frame.ErrorCode)
				}
			}
		case framePing:
			_ = l.write(wireFrame{Type: framePong, MessageID: frame.MessageID})
		case frameClose:
			return fmt.Errorf("server closed the lane with code %d", frame.ErrorCode)
		}
	}
	return nil
}

// await waits for the reply whose correlation equals want on the given lane.
func (l *lane) await(channel, correlation string) (wireFrame, error) {
	deadline := time.Now().Add(callTimeout)
	for {
		if time.Now().After(deadline) {
			return wireFrame{}, errors.New("reply timeout")
		}
		_ = l.conn.SetReadDeadline(time.Now().Add(callTimeout))
		_, raw, err := l.conn.ReadMessage()
		if err != nil {
			return wireFrame{}, err
		}
		frame, err := decodeFrame(raw)
		if err != nil {
			return wireFrame{}, err
		}
		switch frame.Type {
		case frameDeliver:
			_ = l.write(wireFrame{Type: frameAck, MessageID: frame.MessageID, Channel: frame.Channel, Correlation: frame.Correlation})
			if frame.Channel == channel && frame.Correlation == correlation {
				return frame, nil
			}
		case framePing:
			_ = l.write(wireFrame{Type: framePong, MessageID: frame.MessageID})
		case frameClose:
			return wireFrame{}, fmt.Errorf("server closed the lane with code %d", frame.ErrorCode)
		}
	}
}

func (l *lane) call(channel, reply, correlation string, body []byte) (wireFrame, error) {
	if err := l.subscribe(reply); err != nil {
		return wireFrame{}, err
	}
	l.nextID++
	if err := l.write(wireFrame{
		Type:        framePublish,
		Flags:       1,
		MessageID:   l.nextID,
		Deadline:    0,
		Channel:     channel,
		Correlation: correlation,
		Body:        body,
	}); err != nil {
		return wireFrame{}, err
	}
	return l.await(reply, correlation)
}

func emit(value result) {
	encoded, err := json.Marshal(value)
	if err != nil {
		fmt.Fprintf(os.Stderr, "encode result: %v\n", err)
		os.Exit(1)
	}
	fmt.Println(string(encoded))
}

func kindOf(name string) (whalereinv1.RequestKind, error) {
	if name == "" {
		return whalereinv1.RequestKind_REQUEST_KIND_UNSPECIFIED, nil
	}
	if value, ok := whalereinv1.RequestKind_value[name]; ok {
		return whalereinv1.RequestKind(value), nil
	}
	if number, err := strconv.ParseInt(name, 10, 32); err == nil {
		return whalereinv1.RequestKind(number), nil
	}
	return whalereinv1.RequestKind_REQUEST_KIND_UNSPECIFIED, fmt.Errorf("unknown request kind %q", name)
}

func decodeBase64(value string) ([]byte, error) {
	if value == "" {
		return nil, nil
	}
	return base64.StdEncoding.DecodeString(value)
}

func submit(input requestInput) result {
	conn, err := newLane(os.Getenv("WHALEREIN_REQUEST_LANE_WS"), os.Getenv("WHALEREIN_REQUEST_LANE_TOKEN"), input.DeviceID)
	if err != nil {
		return result{Status: 401, Error: err.Error()}
	}
	defer conn.close()
	if input.HostID == "" || input.DeviceID == "" || input.RequestID == "" {
		return result{Status: 400, Error: "hostId, deviceId and requestId are required"}
	}
	kind, err := kindOf(input.Kind)
	if err != nil {
		return result{Status: 400, Error: err.Error()}
	}
	body, err := decodeBase64(input.Body)
	if err != nil {
		return result{Status: 400, Error: "invalid body"}
	}
	digest, err := decodeBase64(input.PayloadDigest)
	if err != nil {
		return result{Status: 400, Error: "invalid payloadDigest"}
	}
	expires := input.ExpiresAtUnixMs
	if expires == 0 {
		expires = time.Now().Add(time.Minute).UnixMilli()
	}
	request := &whalereinv1.HostRequest{
		RequestId:       input.RequestID,
		HostId:          input.HostID,
		DeviceId:        input.DeviceID,
		Kind:            kind,
		CommandId:       input.CommandID,
		PayloadDigest:   digest,
		ExpiresAtUnixMs: expires,
		TraceId:         input.TraceID,
		ProtocolVersion: input.ProtocolVersion,
		ChannelId:       input.ChannelID,
		RelayVersion:    input.RelayVersion,
		Body:            body,
	}
	encoded, err := proto.Marshal(request)
	if err != nil {
		return result{Status: 500, Error: err.Error()}
	}
	channel := "host/" + input.HostID + "/device/" + input.DeviceID + "/command"
	frame, err := conn.call(channel, "host/"+input.HostID+"/device/"+input.DeviceID+"/receipt", input.RequestID, encoded)
	if err != nil {
		return result{Status: 504, Error: err.Error()}
	}
	receipt := &whalereinv1.RequestReceipt{}
	if err := proto.Unmarshal(frame.Body, receipt); err != nil {
		return result{Status: 502, Error: "invalid receipt"}
	}
	encodedReceipt, _ := protojson.Marshal(receipt)
	status := 202
	if receipt.Status == whalereinv1.OnlineStatus_rejected {
		status = 403
	}
	return result{Status: status, Receipt: encodedReceipt}
}

func read(input requestInput) result {
	conn, err := newLane(os.Getenv("WHALEREIN_REQUEST_LANE_WS"), os.Getenv("WHALEREIN_REQUEST_LANE_TOKEN"), input.DeviceID)
	if err != nil {
		return result{Status: 401, Error: err.Error()}
	}
	defer conn.close()
	if input.HostID == "" || input.DeviceID == "" || input.RequestID == "" {
		return result{Status: 400, Error: "hostId, deviceId and requestId are required"}
	}
	channel := "host/" + input.HostID + "/device/" + input.DeviceID + "/read"
	frame, err := conn.call(channel, "host/"+input.HostID+"/device/"+input.DeviceID+"/state", input.RequestID, nil)
	if err != nil {
		return result{Status: 504, Error: err.Error()}
	}
	state := &whalereinv1.RequestState{}
	if err := proto.Unmarshal(frame.Body, state); err != nil {
		return result{Status: 502, Error: "invalid state"}
	}
	encodedState, _ := protojson.Marshal(state)
	return result{Status: 200, State: encodedState}
}

func heartbeat(input requestInput) result {
	conn, err := newLane(os.Getenv("WHALEREIN_REQUEST_LANE_WS"), os.Getenv("WHALEREIN_REQUEST_LANE_TOKEN"), input.DeviceID)
	if err != nil {
		return result{Status: 401, Error: err.Error()}
	}
	defer conn.close()
	if input.HostID == "" || input.DeviceID == "" || input.RequestID == "" {
		return result{Status: 400, Error: "hostId, deviceId and requestId are required"}
	}
	channel := "host/" + input.HostID + "/device/" + input.DeviceID + "/heartbeat"
	frame, err := conn.call(channel, "host/"+input.HostID+"/device/"+input.DeviceID+"/heartbeat-ack", input.RequestID, nil)
	if err != nil {
		return result{Status: 504, Error: err.Error()}
	}
	if frame.ErrorCode != 0 {
		return result{Status: 409, Error: fmt.Sprintf("heartbeat rejected with code %d", frame.ErrorCode)}
	}
	return result{Status: 200}
}

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: wsrequestlane submit|read|heartbeat [--device ID] < request.json")
		os.Exit(2)
	}
	var input requestInput
	if err := json.NewDecoder(os.Stdin).Decode(&input); err != nil && !errors.Is(err, os.ErrClosed) {
		if err.Error() != "EOF" {
			fmt.Fprintf(os.Stderr, "decode request: %v\n", err)
			os.Exit(2)
		}
	}
	switch os.Args[1] {
	case "submit":
		emit(submit(input))
	case "read":
		emit(read(input))
	case "heartbeat":
		emit(heartbeat(input))
	default:
		fmt.Fprintf(os.Stderr, "unknown command %q\n", os.Args[1])
		os.Exit(2)
	}
}
