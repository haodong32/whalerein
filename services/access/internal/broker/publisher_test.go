package broker

import (
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// TestMessageFromServerCarriesTheAuthenticatedPublisher proves the connector
// maps the transport publisher into the broker message, so downstream request
// handlers can authorize on the verified identity and never on a channel name.
func TestMessageFromServerCarriesTheAuthenticatedPublisher(t *testing.T) {
	message := messageFromServer(ws.ServerMessage{
		Channel: "host/h/device/d/command",
		Body:    []byte("call"),
		Publisher: ws.Publisher{
			Kind:       ws.KindDevice,
			HostID:     "h",
			DeviceID:   "d",
			SessionID:  "s",
			Connection: ws.Ref{Epoch: "epoch-1", ID: 7},
		},
	}, "host/h/device/d/command")
	if message.Topic != "host/h/device/d/command" || string(message.Payload) != "call" {
		t.Fatalf("message = %+v", message)
	}
	if message.Publisher.Kind != ws.KindDevice || message.Publisher.DeviceID != "d" ||
		message.Publisher.SessionID != "s" || message.Publisher.Connection.Epoch != "epoch-1" ||
		message.Publisher.Connection.ID != 7 {
		t.Fatalf("publisher = %+v", message.Publisher)
	}
	if got := message.Publisher.Connection.String(); got != "epoch-1:7" {
		t.Fatalf("connection ref = %q", got)
	}
}

// TestServerOriginatedMessagesHaveNoPublisher keeps Access-originated traffic
// distinguishable from client ingress.
func TestServerOriginatedMessagesHaveNoPublisher(t *testing.T) {
	message := messageFromServer(ws.ServerMessage{Channel: "host/h/device/d/receipt"}, "host/h/device/d/receipt")
	if message.Publisher != (Publisher{}) {
		t.Fatalf("publisher = %+v", message.Publisher)
	}
}
