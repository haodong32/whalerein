package ws

import (
	"strings"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

// validatePublishedBody parses and validates one client-origin relay body
// before the PUBLISH is acknowledged. Access must not ACK a frame with status 0
// and then discover that its epoch or structure is unusable.
//
// The body type follows the channel, never a client-supplied field. Bodies that
// an authorized channel does not carry at all are left opaque here; the
// application handler remains responsible for semantics.
func (s *Server) validatePublishedBody(parsed ParsedChannel, body []byte, correlation string) error {
	if s != nil && uint64(len(body)) > s.relay.transport.EnvelopeBytes {
		return transportReject(transportCodeEnvelope, ErrMessageBudget)
	}
	switch {
	case parsed.Kind == ChannelHost && (parsed.Verb == VerbResult || parsed.Verb == VerbSelfStatusReply):
		var result whalereinv1.HostResult
		if err := proto.Unmarshal(body, &result); err != nil {
			return transportReject(transportCodeHeader, ErrShortFrame)
		}
		if err := validateRelayEpoch(result.GetRelayVersion()); err != nil {
			return err
		}
		if result.GetHostId() != "" && result.GetHostId() != parsed.HostID {
			return transportReject(transportCodeChannel, ErrInvalidChannel)
		}
	case parsed.Kind == ChannelHost && parsed.Verb == VerbEvent:
		return validateEventBody(body, parsed.HostID, "")
	case parsed.Kind == ChannelDevice && isHostDeviceData(parsed.Verb):
		return validateEventBody(body, parsed.HostID, parsed.DeviceID)
	case parsed.Kind == ChannelDevice && (parsed.Verb == VerbRead || parsed.Verb == VerbHeartbeat):
		// WIRE specifies read and heartbeat carry no body; correlation is the request id.
		if len(body) != 0 || strings.TrimSpace(correlation) == "" {
			return transportReject(transportCodeHeader, ErrShortFrame)
		}
	case parsed.Kind == ChannelDevice && isDeviceOrigin(parsed.Verb):
		var request whalereinv1.HostRequest
		if err := proto.Unmarshal(body, &request); err != nil {
			return transportReject(transportCodeHeader, ErrShortFrame)
		}
		if err := validateRelayEpoch(request.GetRelayVersion()); err != nil {
			return err
		}
		if request.GetHostId() != "" && request.GetHostId() != parsed.HostID {
			return transportReject(transportCodeChannel, ErrInvalidChannel)
		}
		if request.GetDeviceId() != "" && request.GetDeviceId() != parsed.DeviceID {
			return transportReject(transportCodeChannel, ErrInvalidChannel)
		}
	}
	return nil
}

func validateEventBody(body []byte, hostID, deviceID string) error {
	var event whalereinv1.EventEnvelope
	if err := proto.Unmarshal(body, &event); err != nil {
		return transportReject(transportCodeHeader, ErrShortFrame)
	}
	if err := validateRelayEpoch(event.GetRelayVersion()); err != nil {
		return err
	}
	if hostID != "" && event.GetHostId() != "" && event.GetHostId() != hostID {
		return transportReject(transportCodeChannel, ErrInvalidChannel)
	}
	if deviceID != "" && event.GetDeviceId() != "" && event.GetDeviceId() != deviceID {
		return transportReject(transportCodeChannel, ErrInvalidChannel)
	}
	return nil
}
