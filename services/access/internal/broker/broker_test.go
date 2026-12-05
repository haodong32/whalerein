package broker

import (
	"bytes"
	"context"
	"errors"
	"io"
	"log/slog"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/eclipse/paho.golang/packets"
	"github.com/eclipse/paho.golang/paho"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"google.golang.org/protobuf/proto"
)

func TestTopicHelpersBuildAndParseValidTopics(t *testing.T) {
	cases := []struct {
		topic Topic
		want  string
	}{
		{Topic{HostID: "h1", Kind: KindRequest}, "whalerein/v1/h/h1/request"},
		{Topic{HostID: "h1", Kind: KindResult}, "whalerein/v1/h/h1/result"},
		{Topic{HostID: "h1", Kind: KindEvent}, "whalerein/v1/h/h1/event"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceEvent}, "whalerein/v1/h/h1/d/d1/event"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceNotice}, "whalerein/v1/h/h1/d/d1/notice"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceReady}, "whalerein/v1/h/h1/d/d1/ready"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceQuery}, "whalerein/v1/h/h1/d/d1/query"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceReply}, "whalerein/v1/h/h1/d/d1/reply"},
		{Topic{HostID: "h1", DeviceID: "d1", Kind: KindDeviceLive}, "whalerein/v1/h/h1/d/d1/live"},
	}
	for _, tc := range cases {
		var got string
		switch tc.topic.Kind {
		case KindRequest:
			got = RequestTopic(tc.topic.HostID)
		case KindResult:
			got = ResultTopic(tc.topic.HostID)
		case KindEvent:
			got = EventTopic(tc.topic.HostID)
		case KindDeviceEvent:
			got = DeviceEventTopic(tc.topic.HostID, tc.topic.DeviceID)
		case KindDeviceNotice:
			got = DeviceNoticeTopic(tc.topic.HostID, tc.topic.DeviceID)
		case KindDeviceReady:
			got = DeviceReadyTopic(tc.topic.HostID, tc.topic.DeviceID)
		case KindDeviceQuery:
			got = DeviceQueryTopic(tc.topic.HostID, tc.topic.DeviceID)
		case KindDeviceReply:
			got = DeviceReplyTopic(tc.topic.HostID, tc.topic.DeviceID)
		case KindDeviceLive:
			got = DeviceLiveTopic(tc.topic.HostID, tc.topic.DeviceID)
		}
		if got != tc.want {
			t.Fatalf("got %q want %q", got, tc.want)
		}
		parsed, err := ParseTopic(got)
		if err != nil {
			t.Fatalf("parse %q: %v", got, err)
		}
		if parsed != tc.topic {
			t.Fatalf("parsed = %+v want %+v", parsed, tc.topic)
		}
	}
	for _, bad := range []string{
		"", "whalerein/v1/h/", "whalerein/v1/h/h1", "whalerein/v1/h/h1/other",
		"whalerein/v1/h/h1/d/d1/other", "whalerein/v1/h/h1/d/d1", "whalerein/v1/h/+/live",
		"whalerein/v1/h/h1/d/+/live", "whalerein/v1/h/+/request",
		"whalerein/v1/h/h1/d/+/event", "other/v1/h/h1/request", "whalerein/v1/h/h1/request/",
		"whalerein/v1/h/h1/d/d1/ack",
	} {
		if _, err := ParseTopic(bad); err == nil {
			t.Fatalf("expected parse error for %q", bad)
		}
	}
	if ClientIDForHost("h1") != "whalerein-host-h1" || ClientIDForDevice("d1") != "whalerein-device-d1" {
		t.Fatal("client id helpers")
	}
	if PresenceTopic("h1") != "whalerein/v1/h/h1/presence" {
		t.Fatalf("presence topic = %q", PresenceTopic("h1"))
	}
	parsed, err := ParseTopic(PresenceTopic("h1"))
	if err != nil || parsed.HostID != "h1" || parsed.Kind != KindPresence {
		t.Fatalf("parse presence = %+v %v", parsed, err)
	}
}

func newPresence() *Presence {
	p := NewPresence(50*time.Millisecond, diagnostics.NewMetrics(), slog.New(slog.NewTextHandler(io.Discard, nil)))
	p.SetBrokerEpoch("1111111111111111")
	return p
}

func TestPresenceCacheTracksConnectionCountsAndExpiry(t *testing.T) {
	presence := newPresence()
	now := time.Now()
	if presence.IsHostOnline(context.Background(), "") {
		t.Fatal("empty host")
	}
	if presence.IsHostOnline(context.Background(), "h1") {
		t.Fatal("unknown host")
	}
	presence.SetHostOnline("h1", true, now)
	presence.SetDeviceOnline("d1", true, now)
	if !presence.IsHostOnline(context.Background(), "h1") {
		t.Fatal("host should be online")
	}
	hosts, devices := presence.ConnectedCounts()
	if hosts != 1 || devices != 1 {
		t.Fatalf("counts = %d/%d", hosts, devices)
	}
	presence.SetHostOnline("", true, now)
	presence.SetDeviceOnline("", true, now)
	presence.MarkHostReady("h2", now)
	if !presence.IsHostOnline(context.Background(), "h2") {
		t.Fatal("ready host")
	}
	presence.SetHostOnline("h1", false, now)
	if presence.IsHostOnline(context.Background(), "h1") {
		t.Fatal("host should be offline")
	}
}

type fakeSession struct {
	mu            sync.Mutex
	published     []string
	payloads      [][]byte
	subscribed    []string
	subscribedQoS []byte
	publishErr    error
	subscribeErr  error
	done          chan struct{}
	closed        bool
	onPublish     func(string, []byte)
	qos           []byte
}

func newFakeSession() *fakeSession {
	return &fakeSession{done: make(chan struct{})}
}

func (f *fakeSession) Publish(_ context.Context, message Message) error {
	f.mu.Lock()
	f.published = append(f.published, message.Topic)
	f.payloads = append(f.payloads, append([]byte(nil), message.Payload...))
	f.qos = append(f.qos, message.QoS)
	if f.onPublish != nil {
		f.mu.Unlock()
		f.onPublish(message.Topic, message.Payload)
		f.mu.Lock()
	}
	f.mu.Unlock()
	return f.publishErr
}

func (f *fakeSession) Subscribe(_ context.Context, topics []string, qos byte) error {
	f.mu.Lock()
	f.subscribed = append(f.subscribed, topics...)
	for range topics {
		f.subscribedQoS = append(f.subscribedQoS, qos)
	}
	f.mu.Unlock()
	return f.subscribeErr
}

func (f *fakeSession) Done() <-chan struct{} { return f.done }

func (f *fakeSession) Close() error {
	f.mu.Lock()
	f.closed = true
	f.mu.Unlock()
	return nil
}

type fakeConnector struct {
	mu       sync.Mutex
	sessions []*fakeSession
	errs     []error
	connects int
}

func (f *fakeConnector) Connect(context.Context) (Session, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	index := f.connects
	f.connects++
	if index < len(f.errs) && f.errs[index] != nil {
		return nil, f.errs[index]
	}
	if len(f.sessions) == 0 {
		return nil, errors.New("no session")
	}
	if index >= len(f.sessions) {
		return f.sessions[len(f.sessions)-1], nil
	}
	return f.sessions[index], nil
}

func testService(t *testing.T, connector Connector) *Service {
	t.Helper()
	metrics := diagnostics.NewMetrics()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	presence := NewPresence(50*time.Millisecond, metrics, logger)
	service, err := New(Dependencies{
		Config:   config.BrokerConfig{PublishTimeout: config.Duration(time.Second), ReconnectMin: config.Duration(time.Millisecond), ReconnectMax: config.Duration(5 * time.Millisecond)},
		Presence: presence, Connector: connector,
		Metrics: metrics, Masker: diagnostics.NewMaskerWithKey([]byte("broker")),
		Logger: logger,
	})
	if err != nil {
		t.Fatal(err)
	}
	service.SetReadyVerifier(func(context.Context, string, *whalereinv1.HostReady) error { return nil })
	service.SetHostKeyHandler(func(context.Context, string, []byte) error { return nil })
	return service
}

func TestNewRejectsMissingRequiredDependencies(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("expected error")
	}
	if _, err := New(Dependencies{Connector: &fakeConnector{}}); err == nil {
		t.Fatal("expected presence error")
	}
}

func TestBrokerReconnectsAfterFailureAndStopsOnCancellation(t *testing.T) {
	session := newFakeSession()
	connector := &fakeConnector{sessions: []*fakeSession{session}}
	service := testService(t, connector)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- service.Run(ctx) }()
	deadline := time.Now().Add(time.Second)
	for !service.Ready() && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	if !service.Ready() {
		t.Fatal("service not ready")
	}
	session.mu.Lock()
	subscribed := append([]string(nil), session.subscribed...)
	subscribedQoS := append([]byte(nil), session.subscribedQoS...)
	session.mu.Unlock()
	if len(subscribed) != 7 {
		t.Fatalf("subscribed = %v", subscribed)
	}
	if subscribed[2] != DeviceQueryFilter {
		t.Fatalf("device query filter not subscribed: %v", subscribed)
	}
	if subscribed[4] != SelfStatusReplyFilter {
		t.Fatalf("self-status reply filter not subscribed: %v", subscribed)
	}
	for _, qos := range subscribedQoS {
		if qos != 1 {
			t.Fatalf("control subscription used qos %d", qos)
		}
	}
	close(session.done)
	time.Sleep(5 * time.Millisecond)
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("run did not stop")
	}
	if service.Ready() {
		t.Fatal("service still ready")
	}
}

func TestBrokerRetriesConnectionAndSubscriptionErrors(t *testing.T) {
	connector := &fakeConnector{errs: []error{errors.New("dial")}, sessions: []*fakeSession{newFakeSession()}}
	service := testService(t, connector)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if err := service.Run(ctx); err != nil {
		t.Fatal(err)
	}

	badSubscription := newFakeSession()
	badSubscription.subscribeErr = errors.New("denied")
	connector = &fakeConnector{sessions: []*fakeSession{badSubscription}}
	service = testService(t, connector)
	ctx, cancel = context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if err := service.Run(ctx); err != nil {
		t.Fatal(err)
	}
	if !badSubscription.closed {
		t.Fatal("session not closed")
	}

	cancelled, cancelNow := context.WithCancel(context.Background())
	cancelNow()
	if err := service.Run(cancelled); err != nil {
		t.Fatal(err)
	}
}

func TestPublishRoutesRequestsAndDeviceEventsAndRejectsInvalidInputs(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	ctx := context.Background()
	request := &whalereinv1.HostRequest{RequestId: "r1", HostId: "h1", Kind: whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE}
	if err := service.PublishRequest(ctx, "h1", request); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("no session = %v", err)
	}
	session := newFakeSession()
	service.setSession(session, true)
	if err := service.PublishRequest(ctx, "h1", nil); err == nil {
		t.Fatal("nil request")
	}
	if err := service.PublishRequest(ctx, "bad/host", request); !errors.Is(err, ErrInvalidTopic) {
		t.Fatalf("bad host = %v", err)
	}
	if err := service.PublishRequest(ctx, "h1", &whalereinv1.HostRequest{RequestId: "r1", HostId: "h2"}); err == nil {
		t.Fatal("host mismatch")
	}
	if err := service.PublishRequest(ctx, "h1", request); err != nil {
		t.Fatal(err)
	}
	if len(session.published) != 1 || session.published[0] != "whalerein/v1/h/h1/request" || session.qos[0] != 1 {
		t.Fatalf("published = %v qos=%v", session.published, session.qos)
	}
	session.publishErr = errors.New("mqtt down")
	if err := service.PublishRequest(ctx, "h1", request); err == nil {
		t.Fatal("publish error")
	}
	session.publishErr = nil

	eventPayload := mustMarshalEvent(t, "h1", "d1")
	if err := service.PublishDeviceEvent(ctx, "h1", "d1", eventPayload); err != nil {
		t.Fatal(err)
	}
	if session.published[len(session.published)-1] != "whalerein/v1/h/h1/d/d1/event" {
		t.Fatalf("device event topic = %v", session.published)
	}
	if err := service.PublishDeviceEvent(ctx, "h1", "bad/d1", eventPayload); !errors.Is(err, ErrInvalidTopic) {
		t.Fatalf("bad device = %v", err)
	}
	if err := service.PublishDeviceEvent(ctx, "h1", "d1", []byte("event")); err == nil {
		t.Fatal("invalid event envelope accepted")
	}
	if err := service.PublishDeviceEvent(ctx, "h1", "d1", mustMarshalEventVersion(t, 2)); !errors.Is(err, ErrRelayEpoch) {
		t.Fatalf("foreign epoch = %v", err)
	}
	service.setSession(nil, false)
	if err := service.PublishDeviceEvent(ctx, "h1", "d1", eventPayload); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("no session device = %v", err)
	}
}

func TestPublishAndAwaitReturnsMatchingHostResult(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	ctx := context.Background()
	request := &whalereinv1.HostRequest{RequestId: "r1", HostId: "h1"}
	session.onPublish = func(topic string, payload []byte) {
		var sent whalereinv1.HostRequest
		if err := proto.Unmarshal(payload, &sent); err != nil {
			t.Errorf("decode: %v", err)
			return
		}
		result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: sent.GetRequestId(), HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, RelayVersion: RelayEpoch})
		service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	}
	service.SetResultHandler(func(context.Context, string, *whalereinv1.HostResult) error { return nil })
	result, err := service.PublishAndAwait(ctx, "h1", request, time.Second)
	if err != nil || result.GetStatus() != whalereinv1.OnlineStatus_succeeded {
		t.Fatalf("result = %+v err=%v", result, err)
	}
	if _, err := service.PublishAndAwait(ctx, "h1", nil, time.Second); err == nil {
		t.Fatal("nil request")
	}
	if _, err := service.PublishAndAwait(ctx, "h1", &whalereinv1.HostRequest{}, time.Second); err == nil {
		t.Fatal("empty request id")
	}
	session.onPublish = nil
	if _, err := service.PublishAndAwait(ctx, "h1", &whalereinv1.HostRequest{RequestId: "timeout", HostId: "h1"}, 10*time.Millisecond); !errors.Is(err, ErrTimeout) {
		t.Fatalf("timeout = %v", err)
	}
	session.publishErr = errors.New("mqtt down")
	if _, err := service.PublishAndAwait(ctx, "h1", &whalereinv1.HostRequest{RequestId: "pubfail", HostId: "h1"}, time.Second); err == nil {
		t.Fatal("publish error")
	}
	session.publishErr = nil
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := service.PublishAndAwait(cancelled, "h1", &whalereinv1.HostRequest{RequestId: "cancel", HostId: "h1"}, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel = %v", err)
	}
}

func TestHandleMessageRoutesResultsAndEvents(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	var results []string
	service.SetResultHandler(func(_ context.Context, hostID string, result *whalereinv1.HostResult) error {
		results = append(results, hostID+":"+result.GetRequestId())
		return nil
	})
	var events []string
	service.SetEventHandler(func(_ context.Context, hostID string, payload []byte) error {
		events = append(events, hostID+":"+string(payload))
		return nil
	})
	service.HandleMessage(Message{Topic: "bogus/topic", Payload: nil})
	service.HandleMessage(Message{Topic: RequestTopic("h1"), Payload: nil})
	result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "r1", HostId: "h1", RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	// A missing or foreign relay epoch is rejected before business handling.
	foreign, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "foreign", HostId: "h1"})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: foreign})
	if len(results) != 1 || results[0] != "h1:r1" {
		t.Fatalf("results = %v", results)
	}
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: []byte("bad")})
	mismatch, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "r2", HostId: "h2", RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: mismatch})
	eventPayload := mustMarshalEvent(t, "h1", "d1")
	service.HandleMessage(Message{Topic: EventTopic("h1"), Payload: eventPayload})
	if len(events) != 1 || events[0] != "h1:"+string(eventPayload) {
		t.Fatalf("events = %v", events)
	}
	service.HandleMessage(Message{Topic: EventTopic("h1"), Payload: []byte("event")})
	if len(events) != 1 {
		t.Fatal("malformed event entered business handling")
	}
	service.SetEventHandler(func(context.Context, string, []byte) error { return errors.New("route failed") })
	service.HandleMessage(Message{Topic: EventTopic("h1"), Payload: eventPayload})

	// Transient results take precedence over the permanent handler.
	channel := make(chan *whalereinv1.HostResult, 1)
	service.transient["transient"] = channel
	transient, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "transient", HostId: "h1", RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: transient})
	select {
	case result := <-channel:
		if result.GetRequestId() != "transient" {
			t.Fatal("wrong transient")
		}
	default:
		t.Fatal("transient not delivered")
	}

	// No permanent handler is a routing error, not a panic.
	service.SetResultHandler(nil)
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	service.SetEventHandler(nil)
	service.HandleMessage(Message{Topic: EventTopic("h1"), Payload: eventPayload})
}

func TestHostReadyRegistersHostAndUpdatesPresence(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	// The line readiness hook establishes broker state before host traffic.
	service.Presence().ApplySnapshot(nil, 0)
	ready := make(chan string, 1)
	service.SetReadyHandler(func(_ context.Context, hostID string, _ *whalereinv1.HostReady) error {
		ready <- hostID
		return errors.New("replay failed")
	})
	var storedKey []byte
	service.SetHostKeyHandler(func(_ context.Context, hostID string, publicKey []byte) error {
		if hostID != "h1" {
			t.Fatalf("key host = %q", hostID)
		}
		storedKey = append([]byte(nil), publicKey...)
		return nil
	})
	key := bytes.Repeat([]byte{7}, 1984)
	body := mustMarshalHostReady(t, "h1")
	body, _ = proto.Marshal(&whalereinv1.HostReady{HostId: "h1", IdentityEd25519PublicKey: key[:32], IdentityPqPublicKey: key[32:], Receive: testAdvertisement(1), RelayVersion: RelayEpoch})
	result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	select {
	case host := <-ready:
		if host != "h1" {
			t.Fatalf("ready = %q", host)
		}
	case <-time.After(time.Second):
		t.Fatal("ready handler not called")
	}
	if !service.Presence().IsHostOnline(context.Background(), "h1") {
		t.Fatal("presence not marked")
	}
	if !bytes.Equal(storedKey, key) {
		t.Fatal("authorization key was not stored")
	}
	// Non-succeeded ready is rejected.
	failed, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_failed, ResultBody: body, RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: failed})
	// Malformed ready body is rejected.
	bad, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: []byte("bad"), RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: bad})
	// A foreign relay epoch is rejected before presence.
	foreignBody := mustMarshalHostReadyVersion(t, "h1", 2)
	foreign, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: foreignBody, RelayVersion: 2})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: foreign})
	// Ready host id must match the topic.
	mismatchBody := mustMarshalHostReady(t, "h2")
	mismatch, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: mismatchBody, RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: mismatch})
}

func mustMarshalHostReady(t *testing.T, hostID string) []byte {
	t.Helper()
	data, err := proto.Marshal(&whalereinv1.HostReady{HostId: hostID, IdentityEd25519PublicKey: make([]byte, 32), IdentityPqPublicKey: make([]byte, 1952), Receive: testAdvertisement(1), RelayVersion: RelayEpoch})
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func mustMarshalHostReadyVersion(t *testing.T, hostID string, version uint32) []byte {
	t.Helper()
	data, err := proto.Marshal(&whalereinv1.HostReady{HostId: hostID, IdentityEd25519PublicKey: make([]byte, 32), IdentityPqPublicKey: make([]byte, 1952), Receive: testAdvertisement(1), RelayVersion: version})
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func mustMarshalEvent(t *testing.T, hostID, deviceID string) []byte {
	t.Helper()
	return mustMarshalEventVersion(t, RelayEpoch)
}

func mustMarshalEventVersion(t *testing.T, version uint32) []byte {
	t.Helper()
	data, err := proto.Marshal(&whalereinv1.EventEnvelope{HostId: "h1", DeviceId: "d1", ChannelId: "c1", Nonce: []byte("nonce"), Ciphertext: []byte("event"), RelayVersion: version})
	if err != nil {
		t.Fatal(err)
	}
	return data
}

// testAdvertisement is one internally consistent peer receive budget bound to
// the supplied broker connection generation.
func testAdvertisement(generation uint64) *whalereinv1.ReceiveAdvertisement {
	return &whalereinv1.ReceiveAdvertisement{
		Profile: whalereinv1.TransportProfile_TRANSPORT_PROFILE_DEFAULT,
		Budget: &whalereinv1.TransportBudget{
			PacketBytes: 65536, EnvelopeBytes: 16 << 20,
			BulkConcurrency: 4, ReservedBytes: 32 << 20, TransferTimeoutMs: 120000,
		},
		ConnectionGeneration: generation,
		RelayVersion:         RelayEpoch,
	}
}

func TestPahoConnectorRejectsInvalidConfiguration(t *testing.T) {
	dispatch := func(Message) {}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "bad://host"}, dispatch, nil); err == nil {
		t.Fatal("bad scheme")
	}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "tcp://"}, dispatch, nil); err == nil {
		t.Fatal("empty host")
	}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "tls://host"}, nil, nil); err == nil {
		t.Fatal("nil dispatch")
	}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "tls://127.0.0.1:8883", CAFile: filepath.Join(t.TempDir(), "missing")}, dispatch, nil); err == nil {
		t.Fatal("missing CA")
	}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "tls://127.0.0.1"}, dispatch, nil); err != nil {
		t.Fatalf("default port: %v", err)
	}
	if _, err := NewPahoConnector(config.BrokerConfig{URL: "mqtts://[::1]"}, dispatch, nil); err != nil {
		t.Fatalf("ipv6: %v", err)
	}
}

func TestPahoConnectorDistinguishesDialAndHandshakeFailures(t *testing.T) {
	listener, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	connector, err := NewPahoConnector(config.BrokerConfig{
		URL: "tcp://" + listener.Addr().String(), ClientID: "test-client",
	}, func(Message) {}, nil)
	if err != nil {
		t.Fatal(err)
	}

	cancelled, cancel := context.WithCancel(t.Context())
	cancel()
	if session, err := connector.Connect(cancelled); session != nil || !errors.Is(err, context.Canceled) ||
		!strings.HasPrefix(err.Error(), "broker dial:") {
		t.Fatalf("expected cancelled dial, got %v", err)
	}

	ctx, stop := context.WithTimeout(t.Context(), 5*time.Second)
	defer stop()
	deadline, _ := ctx.Deadline()
	if err := listener.SetDeadline(deadline); err != nil {
		t.Fatal(err)
	}
	server := make(chan error, 1)
	go func() {
		conn, err := listener.AcceptTCP()
		if err != nil {
			server <- err
			return
		}
		defer conn.Close()
		if err := conn.SetReadDeadline(deadline); err != nil {
			server <- err
			return
		}
		packet, err := packets.ReadPacket(conn)
		if err == nil && packet.Type != packets.CONNECT {
			err = errors.New("expected MQTT CONNECT")
		}
		server <- err
	}()
	if session, err := connector.Connect(ctx); session != nil || err == nil ||
		!strings.HasPrefix(err.Error(), "broker connect:") {
		t.Fatalf("expected failed handshake, got %v", err)
	}
	if err := <-server; err != nil {
		t.Fatal(err)
	}
}

func TestHandleReadyIgnoresMissingResultHandler(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: mustMarshalHostReady(t, "h1"), RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
}

func TestBrokerDefaultsToFiveSecondPublishAndFifteenSecondPresenceTTL(t *testing.T) {
	presence := newPresence()
	service, err := New(Dependencies{Connector: &fakeConnector{}, Presence: presence})
	if err != nil {
		t.Fatal(err)
	}
	if service.Ready() {
		t.Fatal("new service should not be ready")
	}
	presence.SetHostOnline("h1", true, time.Now())
	if !service.IsHostOnline(context.Background(), "h1") {
		t.Fatal("IsHostOnline should delegate")
	}
	if service.Presence() != presence {
		t.Fatal("presence accessor")
	}
	if service.publishTimeout() != 5*time.Second {
		t.Fatalf("default publish timeout = %v", service.publishTimeout())
	}
	if service.baseContext() == nil {
		t.Fatal("base context")
	}
	empty := NewPresence(0, nil, nil)
	if empty.cacheTTL != 15*time.Second {
		t.Fatalf("cache ttl = %v", empty.cacheTTL)
	}
	empty.SetHostOnline("h1", true, time.Now())
}

func TestPublishAndAwaitUsesDefaultTimeoutAndRejectsDuplicateOutstandingRequestID(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	session.onPublish = func(string, []byte) {
		result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "r1", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, RelayVersion: RelayEpoch})
		service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	}
	if _, err := service.PublishAndAwait(context.Background(), "h1", &whalereinv1.HostRequest{RequestId: "r1", HostId: "h1"}, 0); err != nil {
		t.Fatal(err)
	}
	service.transient["dup"] = make(chan *whalereinv1.HostResult, 1)
	if _, err := service.PublishAndAwait(context.Background(), "h1", &whalereinv1.HostRequest{RequestId: "dup", HostId: "h1"}, time.Second); err == nil {
		t.Fatal("expected duplicate transient error")
	}
}

func TestHandleResultFillsMissingHostIDFromTopic(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	var gotHost string
	service.SetResultHandler(func(_ context.Context, hostID string, result *whalereinv1.HostResult) error {
		gotHost = hostID
		if result.GetHostId() != "h1" {
			t.Errorf("result host = %q", result.GetHostId())
		}
		return nil
	})
	data, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "r1", RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: data})
	if gotHost != "h1" {
		t.Fatalf("host = %q", gotHost)
	}
}

func TestPublishDeviceEventReturnsBrokerFailure(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	session.publishErr = errors.New("mqtt down")
	if err := service.PublishDeviceEvent(context.Background(), "h1", "d1", mustMarshalEvent(t, "h1", "d1")); err == nil {
		t.Fatal("expected publish error")
	}
}

func TestReadyUsesBaseContextWhenRequestContextIsNil(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	ready := make(chan struct{}, 1)
	service.SetReadyHandler(func(context.Context, string, *whalereinv1.HostReady) error {
		ready <- struct{}{}
		return nil
	})
	result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion, RequestId: "", HostId: "h1", Status: whalereinv1.OnlineStatus_succeeded, ResultBody: mustMarshalHostReady(t, "h1"), RelayVersion: RelayEpoch})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	select {
	case <-ready:
	case <-time.After(time.Second):
		t.Fatal("ready handler not called")
	}
}

type fakeMQTTClient struct {
	publishResponse   *paho.PublishResponse
	publishErr        error
	suback            *paho.Suback
	subscribeErr      error
	disconnectErr     error
	done              chan struct{}
	publishTopic      string
	publishQoS        byte
	publishPayload    []byte
	publishProperties *paho.PublishProperties
	subscribeQoS      []byte
	subscribeTopics   []string
}

func (f *fakeMQTTClient) Publish(_ context.Context, publish *paho.Publish) (*paho.PublishResponse, error) {
	f.publishTopic = publish.Topic
	f.publishQoS = publish.QoS
	f.publishPayload = append([]byte(nil), publish.Payload...)
	f.publishProperties = publish.Properties
	return f.publishResponse, f.publishErr
}

func (f *fakeMQTTClient) Subscribe(_ context.Context, subscribe *paho.Subscribe) (*paho.Suback, error) {
	for _, subscription := range subscribe.Subscriptions {
		f.subscribeTopics = append(f.subscribeTopics, subscription.Topic)
		f.subscribeQoS = append(f.subscribeQoS, subscription.QoS)
	}
	return f.suback, f.subscribeErr
}

func (f *fakeMQTTClient) Done() <-chan struct{} {
	if f.done == nil {
		f.done = make(chan struct{})
	}
	return f.done
}

func (f *fakeMQTTClient) Disconnect(*paho.Disconnect) error { return f.disconnectErr }

// newRelayTestSession builds one pahoSession with the packaged default budget,
// a queue and no registered receiver advertisement.
func newRelayTestSession(client *fakeMQTTClient) *pahoSession {
	local := config.DefaultTransportEffective()
	publish := func(ctx context.Context, message Message) error {
		response, err := client.Publish(ctx, &paho.Publish{Topic: message.Topic, QoS: 1, Payload: message.Payload})
		if err != nil {
			return err
		}
		if response != nil && response.ReasonCode >= 0x80 {
			return errors.New("mqtt publish rejected")
		}
		return nil
	}
	return &pahoSession{
		client:      client,
		publisher:   newPublisher(publish, local, nil),
		peers:       &sync.Map{},
		budget:      local,
		brokerLimit: whalereinv1.BrokerPacketLimitBytes,
		receivers:   NewReceiverBudgets(),
		stager:      &stagerRef{},
	}
}

func TestPahoSessionPublishesInlineAndReportsBrokerRejections(t *testing.T) {
	ctx := context.Background()
	client := &fakeMQTTClient{publishResponse: &paho.PublishResponse{ReasonCode: 0}, suback: &paho.Suback{Reasons: []byte{0}}}
	session := newRelayTestSession(client)
	payload, _ := proto.Marshal(&whalereinv1.HostRequest{RequestId: "r1", HostId: "h1", Body: []byte("x"), RelayVersion: RelayEpoch})
	if err := session.Publish(ctx, Message{Topic: RequestTopic("h1"), Payload: payload, QoS: 1}); err != nil || client.publishTopic != RequestTopic("h1") || client.publishQoS != 1 || !bytes.Equal(client.publishPayload, payload) {
		t.Fatalf("publish err=%v topic=%q", err, client.publishTopic)
	}
	client.publishResponse = &paho.PublishResponse{ReasonCode: 0x80}
	if err := session.Publish(ctx, Message{Topic: RequestTopic("h1"), Payload: payload, QoS: 1}); err == nil {
		t.Fatal("expected publish rejection")
	}
	client.publishResponse = &paho.PublishResponse{ReasonCode: 0}
	client.publishErr = errors.New("network")
	if err := session.Publish(ctx, Message{Topic: RequestTopic("h1"), Payload: payload, QoS: 1}); err == nil {
		t.Fatal("expected publish error")
	}
	client.publishErr = nil
	if err := session.Publish(ctx, Message{Topic: "topic", Payload: []byte("x"), QoS: 1}); err == nil {
		t.Fatal("invalid topic accepted")
	}
	if err := session.Publish(ctx, Message{Topic: RequestTopic("h1"), Payload: nil, QoS: 1}); err == nil {
		t.Fatal("empty packet accepted")
	}
	if err := session.Subscribe(ctx, []string{"a", "b"}, 1); err != nil || len(client.subscribeTopics) != 2 || client.subscribeTopics[0] != "a" || client.subscribeTopics[1] != "b" || !bytes.Equal(client.subscribeQoS, []byte{1, 1}) {
		t.Fatalf("subscribe err=%v topics=%v", err, client.subscribeTopics)
	}
	client.subscribeErr = errors.New("denied")
	if err := session.Subscribe(ctx, []string{"a"}, 1); err == nil {
		t.Fatal("expected subscribe error")
	}
	client.subscribeErr = nil
	client.suback = nil
	if err := session.Subscribe(ctx, []string{"a"}, 1); err == nil {
		t.Fatal("expected empty suback error")
	}
	client.suback = &paho.Suback{Reasons: []byte{0x80}}
	if err := session.Subscribe(ctx, []string{"a"}, 1); err == nil {
		t.Fatal("expected rejected subscription")
	}
	if session.Done() == nil {
		t.Fatal("done channel")
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	client.disconnectErr = errors.New("connection lost")
	if err := session.Close(); err != nil {
		t.Fatalf("connection lost should be ignored: %v", err)
	}
	if err := (&pahoSession{}).Close(); err != nil {
		t.Fatal(err)
	}
}

func TestPahoSessionPublishesPresenceJsonAsRawMqtt(t *testing.T) {
	client := &fakeMQTTClient{publishResponse: &paho.PublishResponse{ReasonCode: 0}}
	session := newRelayTestSession(client)
	payload := []byte(`{"event":"device_offline","device_id":"d1","reason":"will","observed_at":"2026-11-13T12:00:00Z"}`)
	if err := session.Publish(context.Background(), Message{Topic: PresenceTopic("h1"), Payload: payload, QoS: 1}); err != nil {
		t.Fatal(err)
	}
	if client.publishTopic != "whalerein/v1/h/h1/presence" || client.publishQoS != 1 || !bytes.Equal(client.publishPayload, payload) {
		t.Fatalf("publish topic=%q qos=%d payload=%q", client.publishTopic, client.publishQoS, client.publishPayload)
	}
}

func TestReadyHandlerRunsOnlyForAnEmptyRequestIDHostReady(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	service.Presence().ApplySnapshot(nil, 0)
	ready := make(chan string, 2)
	service.SetReadyHandler(func(_ context.Context, hostID string, _ *whalereinv1.HostReady) error {
		ready <- hostID
		return nil
	})
	service.SetResultHandler(func(context.Context, string, *whalereinv1.HostResult) error { return nil })
	// A normal request result carries a request id and is never readiness,
	// even when its body happens to be a HostReady message.
	body, _ := proto.Marshal(&whalereinv1.HostReady{HostId: "h1"})
	normal, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion,
		RequestId: "request-1", HostId: "h1",
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, RelayVersion: RelayEpoch,
	})
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: normal})
	select {
	case host := <-ready:
		t.Fatalf("a request result advanced readiness for %q", host)
	default:
	}
	// The empty-request-id HostReady path still advances readiness.
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: mustHostReadyResult(t, "h1")})
	select {
	case host := <-ready:
		if host != "h1" {
			t.Fatalf("ready host = %q", host)
		}
	case <-time.After(time.Second):
		t.Fatal("HostReady did not advance readiness")
	}
}

func mustHostReadyResult(t *testing.T, hostID string) []byte {
	t.Helper()
	body, err := proto.Marshal(&whalereinv1.HostReady{HostId: hostID, IdentityEd25519PublicKey: make([]byte, 32), IdentityPqPublicKey: make([]byte, 1952), Receive: testAdvertisement(1), RelayVersion: RelayEpoch})
	if err != nil {
		t.Fatal(err)
	}
	result, err := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion,
		RequestId: "", HostId: hostID,
		Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, RelayVersion: RelayEpoch,
	})
	if err != nil {
		t.Fatal(err)
	}
	return result
}

func TestMessagePropertiesReachSessionPublishAndDispatch(t *testing.T) {
	client := &fakeMQTTClient{done: make(chan struct{})}
	local := config.DefaultTransportEffective()
	session := &pahoSession{
		client: client,
		publisher: newPublisher(func(ctx context.Context, message Message) error {
			_, err := client.Publish(ctx, pahoPublish(message))
			return err
		}, local, nil),
		budget: local, brokerLimit: uint64(local.PacketBytes), receivers: NewReceiverBudgets(),
	}
	expiry := uint32(42)
	message := Message{
		Topic: RequestTopic("h1"), Payload: []byte("payload"), QoS: 1,
		Properties: MessageProperties{
			CorrelationData: []byte("request-1"),
			ResponseTopic:   ResultTopic("h1"),
			MessageExpiry:   &expiry,
			UserProperties:  []UserProperty{{Key: PropertyTarget, Value: "epoch:7"}},
		},
	}
	if err := session.Publish(context.Background(), message); err != nil {
		t.Fatal(err)
	}
	if client.publishProperties == nil ||
		string(client.publishProperties.CorrelationData) != "request-1" ||
		client.publishProperties.ResponseTopic != ResultTopic("h1") ||
		client.publishProperties.MessageExpiry == nil || *client.publishProperties.MessageExpiry != 42 ||
		client.publishProperties.User.Get(PropertyTarget) != "epoch:7" {
		t.Fatalf("outbound properties = %+v", client.publishProperties)
	}

	inbound := messageFromPacket(&paho.Publish{
		Topic: DeviceQueryTopic("h1", "d1"), Payload: []byte("query"), QoS: 1,
		Properties: &paho.PublishProperties{
			CorrelationData: []byte("request-1"),
			ResponseTopic:   DeviceReplyTopic("h1", "d1"),
			MessageExpiry:   &expiry,
			User:            paho.UserProperties{{Key: PropertyConnection, Value: "epoch:7"}},
		},
	})
	if inbound.Topic != DeviceQueryTopic("h1", "d1") || inbound.QoS != 1 ||
		string(inbound.Properties.CorrelationData) != "request-1" ||
		inbound.Properties.ResponseTopic != DeviceReplyTopic("h1", "d1") ||
		inbound.Properties.MessageExpiry == nil || *inbound.Properties.MessageExpiry != 42 ||
		inbound.Properties.Get(PropertyConnection) != "epoch:7" {
		t.Fatalf("inbound message = %+v", inbound)
	}
}

type fakeQueryHandler struct {
	admits    int
	completes int
	canceled  []ConnectionRef
	all       int
	handled   bool
}

func (f *fakeQueryHandler) Admit(context.Context, Message) error {
	f.admits++
	return nil
}

func (f *fakeQueryHandler) Complete(context.Context, string, Message) bool {
	f.completes++
	return f.handled
}

func (f *fakeQueryHandler) CancelConnection(ref ConnectionRef) {
	f.canceled = append(f.canceled, ref)
}

func (f *fakeQueryHandler) CancelAll() { f.all++ }

func TestBrokerRoutesQueryAndCompletesOnlyThroughTheQueryHandler(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	service.setSession(session, true)
	handler := &fakeQueryHandler{}
	service.SetQueryHandler(handler)

	service.HandleMessage(Message{Topic: DeviceQueryTopic("h1", "d1"), Payload: []byte("query")})
	if handler.admits != 1 {
		t.Fatalf("query admissions = %d", handler.admits)
	}

	var durable int
	service.SetResultHandler(func(context.Context, string, *whalereinv1.HostResult) error {
		durable++
		return nil
	})
	result, _ := proto.Marshal(&whalereinv1.HostResult{ProtocolVersion: config.MinSupportedProtocolVersion,
		RequestId: "request-1", HostId: "h1", DeviceId: "d1", RelayVersion: RelayEpoch,
	})
	handler.handled = true
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	if durable != 0 {
		t.Fatal("query result also reached the durable command path")
	}
	handler.handled = false
	service.HandleMessage(Message{Topic: ResultTopic("h1"), Payload: result})
	if durable != 1 {
		t.Fatalf("command fall-through durable calls = %d", durable)
	}
	if handler.completes != 2 {
		t.Fatalf("query completions = %d", handler.completes)
	}
}

func TestNewBrokerEpochInvalidatesAdvertisementsBeforeConnectionNumberReuse(t *testing.T) {
	service := testService(t, &fakeConnector{})
	presence := service.Presence()
	presence.SetBrokerEpoch("1111111111111111")
	receivers := service.Receivers()
	host := receiverRoute{kind: "host", hostID: "h1"}
	install := func() bool {
		receivers.NoteConnection(host, 7, "host-client", true)
		return receivers.Register(host, 7, 1, config.DefaultTransportEffective())
	}
	if !install() {
		t.Fatal("first advertisement was refused")
	}
	service.advertised["h1"] = "sent"
	presence.SetBrokerEpoch("1111111111111111")
	if _, ok := receivers.Lookup(RequestTopic("h1")); !ok || service.advertised["h1"] == "" {
		t.Fatal("snapshot of the same epoch discarded the live advertisement")
	}
	presence.SetBrokerEpoch("2222222222222222")
	if _, ok := receivers.Lookup(RequestTopic("h1")); ok || service.advertised["h1"] != "" {
		t.Fatal("new broker inherited an obsolete receive budget")
	}
	if !install() {
		t.Fatal("reused connection number was rejected in the new epoch")
	}
}

func TestBrokerCancelsWaitersOnDeviceDisconnect(t *testing.T) {
	service := testService(t, &fakeConnector{sessions: []*fakeSession{newFakeSession()}})
	handler := &fakeQueryHandler{}
	service.SetQueryHandler(handler)
	service.Presence().SetBrokerEpoch("0123456789abcdef")
	service.handleNotification(&Notification{Sequence: 1, Event: "connected", Kind: "device", DeviceID: "d1", ConnID: 7, Epoch: "0123456789abcdef"})
	service.handleNotification(&Notification{
		Sequence: 2, Event: "disconnected", Kind: "device", DeviceID: "d1",
		ConnID: 7, Epoch: "0123456789abcdef",
	})
	if len(handler.canceled) != 1 || handler.canceled[0] != (ConnectionRef{Epoch: "0123456789abcdef", ID: 7}) {
		t.Fatalf("cancelled = %+v", handler.canceled)
	}
}
