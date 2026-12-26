package ws

import (
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"google.golang.org/protobuf/proto"
)

// WIRE's authenticated receive advertisement is the only exchange of receive
// limits. It carries a named profile and a validated budget, including a
// positive transfer timeout; every advertised relation must pass the same
// checker as the local transport configuration before a peer is treated as
// ready. Access's own advertisement must satisfy that contract because the Host
// records it as the Host-to-Access budget.
func TestAccessReceiveAdvertisementCarriesTheContractFields(t *testing.T) {
	advertisement := accessReceiveAdvertisement(config.DefaultTransportEffective(), 5)
	if advertisement.GetProfile() != whalereinv1.TransportProfile_TRANSPORT_PROFILE_DEFAULT {
		t.Fatalf("advertisement profile = %s, want the configured default profile",
			advertisement.GetProfile())
	}
	budget := advertisement.GetBudget()
	if budget == nil {
		t.Fatal("advertisement has no budget")
	}
	if budget.GetTransferTimeoutMs() != 120_000 {
		t.Fatalf("advertisement transfer timeout = %d ms, want 120000 ms", budget.GetTransferTimeoutMs())
	}
	// The zero effective value selects the packaged default budget; the
	// generated advertisement must still be complete.
	fallback := accessReceiveAdvertisement(config.TransportEffective{}, 0)
	if fallback.GetProfile() != whalereinv1.TransportProfile_TRANSPORT_PROFILE_DEFAULT ||
		fallback.GetBudget().GetTransferTimeoutMs() != 120_000 ||
		fallback.GetConnectionGeneration() != 1 {
		t.Fatalf("fallback advertisement = %+v", fallback)
	}
	if _, _, err := validateAdvertisement(advertisement); err != nil {
		t.Fatalf("Access's own advertisement was rejected: %v", err)
	}
}

// A peer budget that violates the transport relations must fail closed before
// readiness. The frame ceiling, positive transfer timeout and named profile are
// part of the advertised contract; accepting them would let an invalid peer
// budget be registered as a ready Host.
func TestAdvertisementValidationRejectsContractViolations(t *testing.T) {
	base := accessReceiveAdvertisement(config.DefaultTransportEffective(), 2)
	for _, tc := range []struct {
		name   string
		mutate func(*whalereinv1.ReceiveAdvertisement)
	}{
		{"packet above frame ceiling", func(advertisement *whalereinv1.ReceiveAdvertisement) {
			advertisement.Budget.PacketBytes = uint32(MaxFrameSize) + 1
		}},
		{"zero transfer timeout", func(advertisement *whalereinv1.ReceiveAdvertisement) {
			advertisement.Budget.TransferTimeoutMs = 0
		}},
		{"missing profile", func(advertisement *whalereinv1.ReceiveAdvertisement) {
			advertisement.Profile = whalereinv1.TransportProfile_TRANSPORT_PROFILE_UNSPECIFIED
		}},
		{"unknown profile", func(advertisement *whalereinv1.ReceiveAdvertisement) {
			advertisement.Profile = whalereinv1.TransportProfile(99)
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			advertisement := proto.Clone(base).(*whalereinv1.ReceiveAdvertisement)
			tc.mutate(advertisement)
			_, _, err := validateAdvertisement(advertisement)
			if !errors.Is(err, ErrPeerTransportUnsupported) {
				t.Fatalf("advertisement accepted: %v", err)
			}
			if code := transportCodeOf(err); code != transportCodeBudgetBad {
				t.Fatalf("transport code = %q, want %q", code, transportCodeBudgetBad)
			}
		})
	}
}
