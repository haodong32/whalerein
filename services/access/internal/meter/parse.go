package meter

import (
	"errors"
	"fmt"
	"strconv"
	"strings"
)

// The broker plugin publishes one bounded usage event per flush. These bounds
// are part of the producer contract and are enforced again here so a buggy or
// hostile broker cannot create unbounded work on the Access read loop.
const (
	MaxMeterLines  = 128
	MaxEventBytes  = 16 << 10
	maxIdentityLen = 256
)

// ErrNotUsage reports a control event that is not a usage event. The caller
// ignores it: presence notifications share the control event topic.
var ErrNotUsage = errors.New("meter: not a usage event")

// MeterKind identifies one metered connection principal.
const (
	KindHost   = "host"
	KindDevice = "device"
)

// Sample is one cumulative counter reading for one connection reference.
//
// The broker reports cumulative in/out byte counters per connection
// reference. The parser only validates the wire shape; the meter computes
// deltas and attributes the reference to a workspace.
type Sample struct {
	Kind      string
	HostID    string
	DeviceID  string
	ConnID    uint64
	Epoch     string
	InBytes   uint64
	OutBytes  uint64
	ConnSeq   uint64
	Reference string
}

// Event is one validated `event usage` message.
type Event struct {
	Epoch   string
	Flush   uint64
	Samples []Sample
}

// ParseEvent parses exactly one bounded `event usage` control message.
//
// Grammar:
//
//	whalerein/1
//	event usage
//	epoch <16 hex>
//	flush <sequence>
//	meter <host|device> <host id|-> <device id|-> <conn id> <epoch:conn id> <in bytes> <out bytes> <connection seq>
//	...
//	count <meter line count>
//
// Unknown lines are ignored so a future producer field does not break
// metering. Malformed known lines, a truncated event and an exceeded bound are
// rejected without panicking. A control event that carries another `event`
// value returns ErrNotUsage.
func ParseEvent(payload []byte) (Event, error) {
	if len(payload) == 0 {
		return Event{}, errors.New("meter: empty usage event")
	}
	if len(payload) > MaxEventBytes {
		return Event{}, fmt.Errorf("meter: usage event exceeds %d bytes", MaxEventBytes)
	}
	lines := strings.Split(string(payload), "\n")
	if len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	if len(lines) == 0 || strings.TrimSuffix(lines[0], "\r") != "whalerein/1" {
		return Event{}, errors.New("meter: usage event has no whalerein/1 banner")
	}

	event := Event{}
	var (
		sawEvent, sawEpoch, sawFlush, sawCount bool
		declaredCount                          uint64
	)
	for index, rawLine := range lines[1:] {
		line := strings.TrimSuffix(rawLine, "\r")
		if strings.TrimSpace(line) == "" {
			continue
		}
		fields := strings.Fields(line)
		switch fields[0] {
		case "event":
			if len(fields) != 2 {
				return Event{}, fmt.Errorf("meter: malformed event line %d", index+2)
			}
			if fields[1] != "usage" {
				return Event{}, ErrNotUsage
			}
			if sawEvent {
				return Event{}, errors.New("meter: duplicate event line")
			}
			sawEvent = true
		case "epoch":
			if sawEpoch || len(fields) != 2 || !validEpoch(fields[1]) {
				return Event{}, fmt.Errorf("meter: malformed epoch line %d", index+2)
			}
			event.Epoch = fields[1]
			sawEpoch = true
		case "flush":
			if sawFlush || len(fields) != 2 {
				return Event{}, fmt.Errorf("meter: malformed flush line %d", index+2)
			}
			value, err := strconv.ParseUint(fields[1], 10, 64)
			if err != nil {
				return Event{}, fmt.Errorf("meter: malformed flush line %d", index+2)
			}
			event.Flush = value
			sawFlush = true
		case "meter":
			if !sawEpoch {
				return Event{}, fmt.Errorf("meter: line %d precedes the epoch", index+2)
			}
			sample, err := parseSample(fields, event.Epoch)
			if err != nil {
				return Event{}, fmt.Errorf("meter: line %d: %w", index+2, err)
			}
			if len(event.Samples) >= MaxMeterLines {
				return Event{}, fmt.Errorf("meter: more than %d meter lines", MaxMeterLines)
			}
			event.Samples = append(event.Samples, sample)
		case "count":
			if sawCount || len(fields) != 2 {
				return Event{}, fmt.Errorf("meter: malformed count line %d", index+2)
			}
			value, err := strconv.ParseUint(fields[1], 10, 64)
			if err != nil {
				return Event{}, fmt.Errorf("meter: malformed count line %d", index+2)
			}
			declaredCount = value
			sawCount = true
		default:
			// Unknown lines are ignored for forward compatibility.
		}
	}
	if !sawEvent || !sawEpoch || !sawFlush || !sawCount {
		return Event{}, errors.New("meter: usage event is missing a required header")
	}
	if declaredCount != uint64(len(event.Samples)) {
		return Event{}, fmt.Errorf("meter: count %d does not match %d meter lines", declaredCount, len(event.Samples))
	}
	return event, nil
}

func parseSample(fields []string, eventEpoch string) (Sample, error) {
	if len(fields) != 9 {
		return Sample{}, errors.New("meter line needs 8 fields")
	}
	kind := fields[1]
	if kind != KindHost && kind != KindDevice {
		return Sample{}, fmt.Errorf("unknown principal kind %q", kind)
	}
	hostID, err := parseIdentity(fields[2])
	if err != nil {
		return Sample{}, err
	}
	deviceID, err := parseIdentity(fields[3])
	if err != nil {
		return Sample{}, err
	}
	if kind == KindHost && hostID == "" {
		return Sample{}, errors.New("host principal needs a host id")
	}
	if kind == KindDevice && deviceID == "" {
		return Sample{}, errors.New("device principal needs a device id")
	}
	connID, err := strconv.ParseUint(fields[4], 10, 64)
	if err != nil {
		return Sample{}, errors.New("invalid connection id")
	}
	refEpoch, refID, ok := parseReference(fields[5])
	if !ok {
		return Sample{}, errors.New("invalid connection reference")
	}
	if refEpoch != eventEpoch {
		return Sample{}, errors.New("connection reference epoch does not match the event epoch")
	}
	if refID != connID {
		return Sample{}, errors.New("connection reference id does not match the connection id")
	}
	inBytes, err := strconv.ParseUint(fields[6], 10, 64)
	if err != nil {
		return Sample{}, errors.New("invalid in bytes")
	}
	outBytes, err := strconv.ParseUint(fields[7], 10, 64)
	if err != nil {
		return Sample{}, errors.New("invalid out bytes")
	}
	connSeq, err := strconv.ParseUint(fields[8], 10, 64)
	if err != nil || connSeq == 0 {
		return Sample{}, errors.New("invalid connection flush sequence")
	}
	return Sample{
		Kind: kind, HostID: hostID, DeviceID: deviceID, ConnID: connID,
		Epoch: refEpoch, InBytes: inBytes, OutBytes: outBytes, ConnSeq: connSeq,
		Reference: fields[5],
	}, nil
}

func parseIdentity(value string) (string, error) {
	if value == "-" {
		return "", nil
	}
	if value == "" || len(value) > maxIdentityLen || strings.ContainsAny(value, " \t\r\n") {
		return "", errors.New("invalid principal id")
	}
	return value, nil
}

func parseReference(value string) (string, uint64, bool) {
	epoch, id, found := strings.Cut(value, ":")
	if !found || !validEpoch(epoch) {
		return "", 0, false
	}
	parsed, err := strconv.ParseUint(id, 10, 64)
	if err != nil {
		return "", 0, false
	}
	return epoch, parsed, true
}

func validEpoch(value string) bool {
	if len(value) != 16 {
		return false
	}
	for _, r := range value {
		if (r < '0' || r > '9') && (r < 'a' || r > 'f') && (r < 'A' || r > 'F') {
			return false
		}
	}
	return true
}
