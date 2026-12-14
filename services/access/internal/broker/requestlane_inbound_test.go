package broker

import (
	"context"
	"sync"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

type fakeRequestLane struct {
	mu        sync.Mutex
	submitted []Message
	states    []Message
	renewed   []Message
}

func (f *fakeRequestLane) Submit(_ context.Context, message Message) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.submitted = append(f.submitted, message)
}

func (f *fakeRequestLane) State(_ context.Context, message Message) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.states = append(f.states, message)
}

func (f *fakeRequestLane) Renew(_ context.Context, message Message) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.renewed = append(f.renewed, message)
}

func (f *fakeRequestLane) counts() (int, int, int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.submitted), len(f.states), len(f.renewed)
}

func TestRequestLaneTopicsParseToTheirOwnKinds(t *testing.T) {
	cases := map[string]TopicKind{
		DeviceCommandTopic("h1", "d1"):      KindDeviceCommand,
		DeviceReadTopic("h1", "d1"):         KindDeviceRead,
		DeviceHeartbeatTopic("h1", "d1"):    KindDeviceHeartbeat,
		DeviceReceiptTopic("h1", "d1"):      KindDeviceReceipt,
		DeviceStateTopic("h1", "d1"):        KindDeviceState,
		DeviceHeartbeatAckTopic("h1", "d1"): KindDeviceHeartbeatAck,
	}
	for topic, want := range cases {
		parsed, err := ParseTopic(topic)
		if err != nil {
			t.Fatalf("parse %q: %v", topic, err)
		}
		if parsed.Kind != want || parsed.HostID != "h1" || parsed.DeviceID != "d1" {
			t.Fatalf("parse %q = %+v", topic, parsed)
		}
	}
}

func TestRequestLaneDispatchUsesTheAuthenticatedPublisher(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	lane := &fakeRequestLane{}
	service.updateHandlers(func(handlers *Handlers) { handlers.RequestLane = lane })

	publisher := Publisher{Kind: "device", DeviceID: "d1", SessionID: "s1"}
	service.HandleMessage(Message{Topic: DeviceCommandTopic("h1", "d1"), Publisher: publisher, Payload: []byte("request")})
	service.HandleMessage(Message{Topic: DeviceReadTopic("h1", "d1"), Publisher: publisher})
	service.HandleMessage(Message{Topic: DeviceHeartbeatTopic("h1", "d1"), Publisher: publisher})

	submitted, states, renewed := lane.counts()
	if submitted != 1 || states != 1 || renewed != 1 {
		t.Fatalf("dispatch = %d/%d/%d", submitted, states, renewed)
	}
	if got := lane.submitted[0].Publisher.DeviceID; got != "d1" {
		t.Fatalf("publisher not carried: %q", got)
	}
}

func TestRequestLaneReplyTopicsAreNotClientInput(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	lane := &fakeRequestLane{}
	service.updateHandlers(func(handlers *Handlers) { handlers.RequestLane = lane })

	for _, topic := range []string{
		DeviceReceiptTopic("h1", "d1"), DeviceStateTopic("h1", "d1"), DeviceHeartbeatAckTopic("h1", "d1"),
	} {
		service.HandleMessage(Message{Topic: topic, Publisher: Publisher{Kind: "device", DeviceID: "d1"}})
	}
	if submitted, states, renewed := lane.counts(); submitted+states+renewed != 0 {
		t.Fatalf("server-only lanes reached the request handler: %d/%d/%d", submitted, states, renewed)
	}
}

func TestPublishRequestReceiptUsesTheDeviceLaneAndCorrelation(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)

	receipt := &whalereinv1.RequestReceipt{RequestId: "req-1", Status: whalereinv1.OnlineStatus_received}
	if err := service.PublishRequestReceipt(context.Background(), "h1", "d1", receipt); err != nil {
		t.Fatalf("publish: %v", err)
	}
	session.mu.Lock()
	defer session.mu.Unlock()
	if len(session.published) != 1 || session.published[0] != DeviceReceiptTopic("h1", "d1") {
		t.Fatalf("published = %+v", session.published)
	}
	var decoded whalereinv1.RequestReceipt
	if err := proto.Unmarshal(session.payloads[0], &decoded); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if decoded.GetRequestId() != "req-1" {
		t.Fatalf("receipt id = %q", decoded.GetRequestId())
	}
}
