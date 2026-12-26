package ws

import (
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
)

// RelayEpoch is the complete-message relay epoch supported by this Access
// binary. Peers must advertise the same epoch; older or newer epochs fail
// explicitly before any delivery.
const RelayEpoch uint32 = 6

// Sentinel errors returned by relay publish and validation paths.
var (
	ErrPeerTransportUnsupported = errors.New("ws: peer transport is unsupported")
	ErrMessageBudget            = errors.New("ws: message exceeds negotiated transport budget")
	ErrRelayEpoch               = errors.New("ws: incompatible relay epoch")
	ErrTimeout                  = errors.New("ws: request timed out")
	ErrInvalidChannel           = errors.New("ws: invalid channel")
	ErrPublishNotAcknowledged   = errors.New("ws: reliable publish was not acknowledged")
)

const (
	transportCodeHeader    = "transport_header_invalid"
	transportCodeChannel   = "transport_channel_invalid"
	transportCodeEnvelope  = "transport_envelope_exceeded"
	transportCodeBudget    = "transport_budget_missing"
	transportCodeBudgetBad = "transport_budget_invalid"
	transportCodeEpoch     = "transport_relay_epoch_mismatch"
)

// TransportError carries a bounded reason code for metrics and diagnostics.
type TransportError struct {
	Code string
	Err  error
}

func (e *TransportError) Error() string {
	if e == nil {
		return ""
	}
	return fmt.Sprintf("%s: %v", e.Code, e.Err)
}

func (e *TransportError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Err
}

func transportReject(code string, err error) error {
	return &TransportError{Code: code, Err: err}
}

func transportCodeOf(err error) string {
	var typed *TransportError
	if errors.As(err, &typed) && typed.Code != "" {
		return typed.Code
	}
	switch {
	case errors.Is(err, ErrRelayEpoch):
		return transportCodeEpoch
	case errors.Is(err, ErrMessageBudget):
		return transportCodeEnvelope
	case errors.Is(err, ErrPeerTransportUnsupported):
		return transportCodeBudgetBad
	default:
		return "transport_error"
	}
}

func validateRelayEpoch(version uint32) error {
	if version != RelayEpoch {
		return transportReject(transportCodeEpoch, ErrRelayEpoch)
	}
	return nil
}

func validateAdvertisement(advertisement *whalereinv1.ReceiveAdvertisement) (config.TransportEffective, uint64, error) {
	if advertisement == nil {
		return config.TransportEffective{}, 0, transportReject(transportCodeBudget, ErrPeerTransportUnsupported)
	}
	if err := validateRelayEpoch(advertisement.GetRelayVersion()); err != nil {
		return config.TransportEffective{}, 0, err
	}
	profile := advertisement.GetProfile()
	if _, ok := whalereinv1.TransportProfile_name[int32(profile)]; !ok ||
		profile == whalereinv1.TransportProfile_TRANSPORT_PROFILE_UNSPECIFIED {
		return config.TransportEffective{}, 0, transportReject(transportCodeBudgetBad, ErrPeerTransportUnsupported)
	}
	generation := advertisement.GetConnectionGeneration()
	if generation == 0 {
		return config.TransportEffective{}, 0, transportReject(transportCodeBudgetBad, ErrPeerTransportUnsupported)
	}
	wire := advertisement.GetBudget()
	if wire == nil {
		return config.TransportEffective{}, 0, transportReject(transportCodeBudget, ErrPeerTransportUnsupported)
	}
	budget := config.TransportEffective{
		PacketBytes:     wire.GetPacketBytes(),
		EnvelopeBytes:   wire.GetEnvelopeBytes(),
		BulkConcurrency: wire.GetBulkConcurrency(),
		ReservedBytes:   wire.GetReservedBytes(),
		TransferTimeout: time.Duration(wire.GetTransferTimeoutMs()) * time.Millisecond,
	}
	// The advertised budget obeys the same transport relations as local
	// configuration: frame ceiling, positive and representable transfer
	// timeout, and the packet/envelope/reservation ordering. A peer budget
	// that fails this check is never registered as a ready receiver.
	if err := config.ValidateTransportEffective(budget); err != nil {
		return config.TransportEffective{}, 0, transportReject(transportCodeBudgetBad, ErrPeerTransportUnsupported)
	}
	return budget, generation, nil
}

func accessReceiveAdvertisement(budget config.TransportEffective, generation uint64) *whalereinv1.ReceiveAdvertisement {
	if budget.EnvelopeBytes == 0 {
		budget = config.DefaultTransportEffective()
	}
	if budget.TransferTimeout <= 0 {
		budget.TransferTimeout = config.DefaultTransportEffective().TransferTimeout
	}
	if budget.WireProfile == whalereinv1.TransportProfile_TRANSPORT_PROFILE_UNSPECIFIED {
		budget.WireProfile = config.DefaultTransportEffective().WireProfile
	}
	if generation == 0 {
		generation = 1
	}
	return &whalereinv1.ReceiveAdvertisement{
		Profile:              budget.WireProfile,
		RelayVersion:         RelayEpoch,
		ConnectionGeneration: generation,
		Budget: &whalereinv1.TransportBudget{
			PacketBytes:       budget.PacketBytes,
			EnvelopeBytes:     budget.EnvelopeBytes,
			BulkConcurrency:   budget.BulkConcurrency,
			ReservedBytes:     budget.ReservedBytes,
			TransferTimeoutMs: transferTimeoutMillis(budget.TransferTimeout),
		},
	}
}

// transferTimeoutMillis encodes a validated transfer timeout for the wire. The
// local transport validation already rejects zero, negative and
// non-representable values; this clamp only keeps a hand-built test budget from
// wrapping.
func transferTimeoutMillis(timeout time.Duration) uint32 {
	ms := timeout / time.Millisecond
	if ms <= 0 {
		return 0
	}
	if ms > time.Duration(^uint32(0)) {
		return ^uint32(0)
	}
	return uint32(ms)
}
