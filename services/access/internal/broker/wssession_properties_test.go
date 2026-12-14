package broker

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// A device query carries no response-topic or connection property on the
// WebSocket lane: the adapter must supply both from the channel and the
// authenticated publisher, or the query service rejects every query.
func TestInboundPropertiesBindQueryToChannelAndConnection(t *testing.T) {
	topic, ok := TopicForChannel("host/h1/device/d1/query")
	if !ok {
		t.Fatal("query channel has no topic")
	}
	properties, ok := inboundProperties(ws.ServerMessage{
		Channel:     "host/h1/device/d1/query",
		Correlation: "req-1",
		Deadline:    time.Now().Add(30 * time.Second),
		Publisher: ws.Publisher{
			Kind:       "device",
			DeviceID:   "d1",
			Connection: ws.Ref{Epoch: "42", ID: 7},
		},
	}, topic)
	if !ok {
		t.Fatal("a live deadline was rejected")
	}
	if properties.ResponseTopic != DeviceReplyTopic("h1", "d1") {
		t.Fatalf("response topic = %q", properties.ResponseTopic)
	}
	if got := properties.Get(PropertyConnection); got != "42:7" {
		t.Fatalf("connection property = %q", got)
	}
	if string(properties.CorrelationData) != "req-1" || properties.MessageExpiry == nil {
		t.Fatal("correlation or expiry was not forwarded")
	}
}

// An already expired frame deadline is dropped instead of being delivered with
// a zero expiry.
func TestInboundPropertiesDropAnExpiredDeadline(t *testing.T) {
	topic, _ := TopicForChannel("host/h1/device/d1/query")
	if _, ok := inboundProperties(ws.ServerMessage{
		Channel:  "host/h1/device/d1/query",
		Deadline: time.Now().Add(-time.Second),
	}, topic); ok {
		t.Fatal("an expired deadline was accepted")
	}
}
