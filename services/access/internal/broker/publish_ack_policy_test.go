package broker

import "testing"

// A request topic is durable: Access must wait for the Host delivery ack so a
// reconnect gap cannot silently drop a command or a query. Result, event and
// device-lane topics stay fire-and-forget.
func TestRequestTopicsRequireDeliveryAck(t *testing.T) {
	for _, topic := range []string{RequestTopic("h1")} {
		if !requiresDeliveryAck(topic) {
			t.Fatalf("%s must require a delivery ack", topic)
		}
	}
	for _, topic := range []string{
		ResultTopic("h1"),
		DeviceReplyTopic("h1", "d1"),
		SelfStatusRequestTopic("h1"),
	} {
		if requiresDeliveryAck(topic) {
			t.Fatalf("%s must stay fire-and-forget", topic)
		}
	}
}
