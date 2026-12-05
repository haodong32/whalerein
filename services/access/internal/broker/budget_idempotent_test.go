package broker

import (
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/config"
)

func TestHostAdvertisementRegistrationIsIdempotentButDeviceIsNot(t *testing.T) {
	route := receiverRoute{kind: "host", hostID: "host-idem"}
	budget := config.DefaultTransportEffective()
	registry := NewReceiverBudgets()
	registry.NoteConnection(route, 42, "host-client", true)
	if !registry.RegisterHost(route, 42, 7, budget) {
		t.Fatal("first host advertisement rejected")
	}
	if !registry.RegisterHost(route, 42, 7, budget) {
		t.Fatal("repeated host advertisement with the same generation rejected")
	}
	if registry.RegisterHost(route, 42, 6, budget) {
		t.Fatal("lower host generation refreshed the entry")
	}
	device := receiverRoute{kind: "device", deviceID: "device-idem"}
	registry.NoteConnection(device, 43, "device-client", true)
	if !registry.Register(device, 43, 7, budget) {
		t.Fatal("first device advertisement rejected")
	}
	if registry.Register(device, 43, 7, budget) {
		t.Fatal("repeated device advertisement was not treated as a replacement")
	}
}
