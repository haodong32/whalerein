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
	case parsed.Kind == ChannelHost && parsed.Verb == VerbAlerts:
		var signal whalereinv1.SessionAlertSignal
		if err := proto.Unmarshal(body, &signal); err != nil {
			return transportReject(transportCodeHeader, ErrShortFrame)
		}
		if err := validateRelayEpoch(signal.GetRelayVersion()); err != nil {
			return err
		}
		// The host id is not authority here; it must agree exactly with the
		// authenticated Host channel the frame arrived on. A mismatch (or an
		// omitted id) is a channel violation, never something Access fills in.
		if signal.GetHostId() == "" || signal.GetHostId() != parsed.HostID {
			return transportReject(transportCodeChannel, ErrInvalidChannel)
		}
		if !validSessionAlertBody(&signal) {
			return transportReject(transportCodeHeader, ErrShortFrame)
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

// validSessionAlertBody reports whether one alert signal is structurally
// complete. Access never derives authority from it; it only refuses an
// unusable body before acknowledging the reliable publish.
func validSessionAlertBody(signal *whalereinv1.SessionAlertSignal) bool {
	if !isTruncatedHex(signal.GetRouteKey()) || !isTruncatedHex(signal.GetEventId()) {
		return false
	}
	switch signal.GetPhase() {
	case whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_RUNNING,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_APPROVAL,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_AWAITING_QUESTION,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_COMPLETED,
		whalereinv1.SessionAlertPhase_SESSION_ALERT_PHASE_FAILED:
		return true
	default:
		return false
	}
}

// isTruncatedHex reports the 32-lowercase-hex opaque id shape shared by the
// route key and event id.
func isTruncatedHex(value string) bool {
	if len(value) != 32 {
		return false
	}
	for _, char := range value {
		if (char < '0' || char > '9') && (char < 'a' || char > 'f') {
			return false
		}
	}
	return true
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
