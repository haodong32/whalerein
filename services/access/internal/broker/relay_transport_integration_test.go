//go:build integration

package broker

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"testing"
	"time"

	"github.com/eclipse/paho.golang/paho"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"google.golang.org/protobuf/proto"
)

const relayFixtureHost = "relay-host"
const relayFixtureDevice = "relay-device"
const relayFixtureLimit = 64 << 10

// Each subtest owns real MQTT connections but can delay object completion
// deterministically at the same staging boundary the Access service uses.
func TestRelayTransportThroughMosquitto(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(*testing.T, *relayBroker)
	}{
		{"boundaries", relayBoundaries},
		{"large", relayLarge},
		{"receiver-budget", relayReceiverBudget},
		{"second-hop-reference", relaySecondHop},
		{"reference-limit", relayReferenceLimit},
		{"oversize", relayOversize},
		{"legacy-wire", relayLegacyWire},
		{"matched-no-fragments", relayMatched},
		{"bulk-fairness", relayBulkFairness},
		{"live-class", relayLiveClass},
		{"live-inline-and-drop", relayLiveInlineAndDrop},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tc.run(t, openRelayBroker(t))
		})
	}
}

type relayBroker struct {
	ctx      context.Context
	session  *pahoSession
	sender   *paho.Client
	observer *paho.Client
	packets  <-chan *paho.Publish
	stager   *recordingStager
}

func openRelayBroker(t *testing.T) *relayBroker {
	t.Helper()
	url := integrationCredential(t, "WHALEREIN_TEST_MQTT_URL")
	password := integrationCredential(t, "WHALEREIN_TEST_ACCESS_PASSWORD")
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	t.Cleanup(cancel)
	observer, packets := connectIntegrationClient(t, url, "relay-observer", "access", password)
	sender, _ := connectIntegrationClient(t, url, "relay-sender", "access", password)
	local := config.DefaultTransportEffective()
	local.PacketBytes = relayFixtureLimit
	cfg := config.BrokerConfig{URL: url, ClientID: "relay-access", Username: "access", Password: password}
	connector, err := NewPahoConnectorWithTransport(cfg, local, nil, func(Message) {}, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	stager := &recordingStager{}
	connector.(*pahoConnector).SetPayloadStager(stager)
	session, err := connector.Connect(ctx)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = session.Close() })
	return &relayBroker{ctx: ctx, session: session.(*pahoSession), sender: sender, observer: observer, packets: packets, stager: stager}
}

func (b *relayBroker) subscribe(t *testing.T) {
	t.Helper()
	ack, err := b.observer.Subscribe(b.ctx, &paho.Subscribe{
		Subscriptions: []paho.SubscribeOptions{{Topic: "whalerein/v1/h/#", QoS: 1}},
	})
	if err != nil || ack == nil || len(ack.Reasons) != 1 || ack.Reasons[0] != 1 {
		t.Fatal("relay observer subscription was refused")
	}
}

func (b *relayBroker) receive(t *testing.T, topic string) *paho.Publish {
	t.Helper()
	select {
	case published := <-b.packets:
		if published.Topic != topic || bytes.HasPrefix(published.Payload, []byte("WRMQTT2")) {
			t.Fatalf("unexpected topic or legacy framing on %s", topic)
		}
		return published
	case <-b.ctx.Done():
		t.Fatalf("missing publication on %s", topic)
		return nil
	}
}

func (b *relayBroker) assertQuiet(t *testing.T) {
	t.Helper()
	select {
	case <-b.packets:
		t.Fatal("unexpected MQTT publication")
	case <-time.After(100 * time.Millisecond):
	}
	select {
	case <-b.session.Done():
		t.Fatal("relay connection closed")
	default:
	}
}

func relayResult(t *testing.T, topic, id string, length int, properties MessageProperties) Message {
	t.Helper()
	route, err := ParseTopic(topic)
	if err != nil {
		t.Fatal("invalid fixture result topic")
	}
	payload, err := proto.Marshal(&whalereinv1.HostResult{
		HostId: route.HostID, DeviceId: relayFixtureDevice, RequestId: id, ResultBody: bytes.Repeat([]byte{7}, length),
		RelayVersion: RelayEpoch, ProtocolVersion: config.MinSupportedProtocolVersion,
		Status: whalereinv1.OnlineStatus_succeeded,
	})
	if err != nil {
		t.Fatal("cannot encode fixture result")
	}
	return Message{Topic: topic, QoS: 1, Payload: payload, Properties: properties}
}

func wireSize(t *testing.T, message *paho.Publish) int {
	t.Helper()
	count, err := message.Packet().WriteTo(io.Discard)
	if err != nil {
		t.Fatal("cannot encode fixture MQTT packet")
	}
	return int(count)
}

func wireSizeWithoutBrokerProps(t *testing.T, message *paho.Publish) int {
	t.Helper()
	if message.Properties == nil || len(message.Properties.User) == 0 {
		return wireSize(t, message)
	}
	clone := *message
	props := *message.Properties
	filtered := make([]paho.UserProperty, 0, len(props.User))
	for _, prop := range props.User {
		if prop.Key == "whalerein-connection" || prop.Key == "whalerein-managed-origin" {
			continue
		}
		filtered = append(filtered, prop)
	}
	props.User = filtered
	clone.Properties = &props
	return wireSize(t, &clone)
}

func assertResult(t *testing.T, sent Message, received *paho.Publish, reference bool, limit int) {
	t.Helper()
	var original, decoded whalereinv1.HostResult
	wire := wireSizeWithoutBrokerProps(t, received)
	if proto.Unmarshal(sent.Payload, &original) != nil || proto.Unmarshal(received.Payload, &decoded) != nil ||
		decoded.GetRequestId() != original.GetRequestId() || decoded.GetHostId() != original.GetHostId() ||
		decoded.GetDeviceId() != original.GetDeviceId() || decoded.GetStatus() != original.GetStatus() ||
		decoded.GetRelayVersion() != RelayEpoch || received.QoS != 1 || wire > limit {
		t.Fatalf("result identity, QoS, epoch or packet budget changed: qos=%d epoch=%d wire=%d limit=%d ref=%v", received.QoS, decoded.GetRelayVersion(), wire, limit, reference)
	}
	if reference {
		ref := decoded.GetResultReference()
		if ref == nil || len(decoded.GetResultBody()) != 0 ||
			ref.GetPurpose() != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT ||
			ref.GetCiphertextBytes() != uint64(len(original.GetResultBody())) ||
			!bytes.Equal(ref.GetSha256(), sha256Of(original.GetResultBody())) {
			t.Fatal("reference does not bind the exact original ciphertext")
		}
	} else if decoded.GetResultReference() != nil || !bytes.Equal(decoded.GetResultBody(), original.GetResultBody()) {
		t.Fatal("inline ciphertext changed representation or contents")
	}
}

func relayBoundaries(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	lengths := make([]int, 0, 2)
	for _, topic := range []string{ResultTopic(relayFixtureHost), ResultTopic(relayFixtureHost + "-wide")} {
		lengths = append(lengths, checkRelayBoundary(t, b, topic, relayFixtureLimit))
	}
	if lengths[0]-lengths[1] != 2*len("-wide") {
		t.Fatal("the boundary did not count the longer topic and encoded host ID")
	}
	if len(b.stager.requests) != 2 {
		t.Fatal("only the result above the limit on each topic should stage")
	}
	b.assertQuiet(t)
}

func checkRelayBoundary(t *testing.T, b *relayBroker, topic string, limit int) int {
	t.Helper()
	expiry := uint32(300)
	props := MessageProperties{MessageExpiry: &expiry, CorrelationData: []byte("packet-boundary")}
	// Use the MQTT library encoder as the independent sizing oracle.
	at := limit - wireSize(t, pahoPublish(relayResult(t, topic, "edge", limit, props))) + limit
	for _, delta := range []int{-1, 0, 1} {
		message := relayResult(t, topic, "edge", at+delta, props)
		if wireSize(t, pahoPublish(message)) != limit+delta {
			t.Fatal("fixture did not reach the exact wire boundary")
		}
		if err := b.session.Publish(b.ctx, message); err != nil {
			t.Fatal("boundary publication failed")
		}
		packet := b.receive(t, topic)
		assertResult(t, message, packet, delta > 0, limit)
		if packet.Properties == nil || !bytes.Equal(packet.Properties.CorrelationData, props.CorrelationData) {
			t.Fatal("correlation property changed across the relay")
		}
	}
	return at
}

func relayReceiverBudget(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	local := config.DefaultTransportEffective()
	local.PacketBytes = 8192
	route := receiverRoute{kind: "host", hostID: relayFixtureHost}
	if !b.session.receivers.RegisterHost(route, 0, 1, local) {
		t.Fatal("receiver budget was not registered")
	}
	topic := RequestTopic(relayFixtureHost)
	for _, length := range []int{4096, 9000} {
		body := bytes.Repeat([]byte{5}, length)
		request := &whalereinv1.HostRequest{
			RequestId: "receiver-budget", HostId: relayFixtureHost, DeviceId: relayFixtureDevice,
			RelayVersion: RelayEpoch, Body: body,
		}
		payload, err := proto.Marshal(request)
		if err != nil || b.session.Publish(b.ctx, Message{Topic: topic, QoS: 1, Payload: payload}) != nil {
			t.Fatal("receiver-budget publication failed")
		}
		packet := b.receive(t, topic)
		var result whalereinv1.HostRequest
		if proto.Unmarshal(packet.Payload, &result) != nil || result.GetRequestId() != request.GetRequestId() || wireSize(t, packet) > int(local.PacketBytes) {
			t.Fatal("outgoing request exceeded the smaller receiver budget or changed identity")
		}
		if length > int(local.PacketBytes) {
			if len(result.GetBody()) != 0 || !bytes.Equal(result.GetBodyReference().GetSha256(), sha256Of(body)) {
				t.Fatal("the second publication did not carry the correct reference")
			}
		} else if !bytes.Equal(result.GetBody(), body) || result.GetBodyReference() != nil {
			t.Fatal("the first publication did not stay inline")
		}
	}
	b.assertQuiet(t)
}

func relaySecondHop(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	budget := config.DefaultTransportEffective()
	budget.PacketBytes = 32768
	route := receiverRoute{kind: "device", deviceID: relayFixtureDevice}
	if !b.session.receivers.Register(route, 0, 1, budget) {
		t.Fatal("device budget was not registered")
	}
	event := &whalereinv1.EventEnvelope{
		HostId: relayFixtureHost, DeviceId: relayFixtureDevice, ChannelId: "second-hop",
		Ciphertext: bytes.Repeat([]byte{11}, 48<<10), RelayVersion: RelayEpoch,
	}
	origin := EventTopic(relayFixtureHost)
	publishProto(t, b.sender, origin, event)
	first := b.receive(t, origin)
	var decoded whalereinv1.EventEnvelope
	if proto.Unmarshal(first.Payload, &decoded) != nil || !proto.Equal(event, &decoded) || wireSize(t, first) > relayFixtureLimit {
		t.Fatal("first hop did not preserve the inline event")
	}
	target := DeviceEventTopic(relayFixtureHost, relayFixtureDevice)
	if err := b.session.Publish(b.ctx, Message{Topic: target, QoS: 1, Payload: first.Payload}); err != nil {
		t.Fatal("second hop publication failed")
	}
	second := b.receive(t, target)
	decoded.Reset()
	if proto.Unmarshal(second.Payload, &decoded) != nil || decoded.GetChannelId() != event.GetChannelId() ||
		decoded.GetDeviceId() != event.GetDeviceId() || len(decoded.GetCiphertext()) != 0 ||
		!bytes.Equal(decoded.GetPayloadReference().GetSha256(), sha256Of(event.GetCiphertext())) ||
		wireSize(t, second) > int(budget.PacketBytes) {
		t.Fatal("second hop did not preserve the event identity and reference the complete body")
	}
	b.assertQuiet(t)
}

func relayReferenceLimit(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	b.session.budget.PacketBytes = 100
	topic := ResultTopic(relayFixtureHost)
	result := &whalereinv1.HostResult{
		HostId: relayFixtureHost, RequestId: "reference", RelayVersion: RelayEpoch,
		ResultReference: &whalereinv1.PayloadReference{
			ObjectId: "1234567890abcdef01234567890abcde", OwnerNodeId: "fixture",
			CiphertextBytes: 1024, Sha256: make([]byte, 32), ExpiresAtUnixMs: time.Now().Add(time.Minute).UnixMilli(),
		},
	}
	payload, err := proto.Marshal(result)
	if err != nil {
		t.Fatal("cannot encode fixture reference")
	}
	err = b.session.Publish(b.ctx, Message{Topic: topic, QoS: 1, Payload: payload})
	if !errors.Is(err, ErrReferenceTooLarge) || len(b.stager.requests) != 0 {
		t.Fatal("unfittable reference was accepted or restaged")
	}
	b.assertQuiet(t)
}

func relayOversize(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	b.session.budget.EnvelopeBytes = 4096
	message := relayResult(t, ResultTopic(relayFixtureHost), "oversize", 5000, MessageProperties{})
	if err := b.session.Publish(b.ctx, message); !errors.Is(err, ErrMessageBudget) || len(b.stager.requests) != 0 {
		t.Fatal("oversized envelope was accepted or staged")
	}
	b.assertQuiet(t)
}

func relayMatched(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	topic := ResultTopic(relayFixtureHost)
	for index := range 6 {
		message := relayResult(t, topic, fmt.Sprint(index), 64+index, MessageProperties{})
		if err := b.session.Publish(b.ctx, message); err != nil {
			t.Fatal("inline publication failed")
		}
		assertResult(t, message, b.receive(t, topic), false, relayFixtureLimit)
	}
	if len(b.stager.requests) != 0 {
		t.Fatal("inline results were staged")
	}
	b.assertQuiet(t)
}

func relayLarge(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	topic := ResultTopic(relayFixtureHost)
	message := relayResult(t, topic, "large", 2<<20, MessageProperties{})
	if err := b.session.Publish(b.ctx, message); err != nil {
		t.Fatal("large result publication failed")
	}
	assertResult(t, message, b.receive(t, topic), true, relayFixtureLimit)
	if len(b.stager.requests) != 1 || !bytes.Equal(b.stager.requests[0].Ciphertext, bytes.Repeat([]byte{7}, 2<<20)) {
		t.Fatal("the relay did not stage exactly one complete two MiB body")
	}
	b.assertQuiet(t)
}

func relayBulkFairness(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	release, started := make(chan struct{}), make(chan struct{}, 1)
	defer func() {
		select {
		case <-release:
		default:
			close(release)
		}
	}()
	b.stager.release, b.stager.started = release, started
	bulkTopic, smallTopic := ResultTopic(relayFixtureHost), ResultTopic(relayFixtureHost+"-small")
	bulk := relayResult(t, bulkTopic, "bulk", 70000, MessageProperties{})
	small := relayResult(t, smallTopic, "small", 32, MessageProperties{})
	result := make(chan error, 1)
	go func() { result <- b.session.Publish(b.ctx, bulk) }()
	select {
	case <-started:
	case <-b.ctx.Done():
		t.Fatal("bulk object did not reach staging")
	}
	if err := b.session.Publish(b.ctx, small); err != nil {
		t.Fatal("small publication could not pass blocked staging on the other route")
	}
	assertResult(t, small, b.receive(t, smallTopic), false, relayFixtureLimit)
	close(release)
	if err := <-result; err != nil {
		t.Fatal("bulk reference publication failed after staging")
	}
	assertResult(t, bulk, b.receive(t, bulkTopic), true, relayFixtureLimit)
	b.assertQuiet(t)
}

func relayLiveClass(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	live, control := previewAndControl(t)
	if err := b.session.Publish(b.ctx, live); err != nil {
		t.Fatal("inline preview was not published")
	}
	if got := b.receive(t, live.Topic); got.QoS != 0 || !bytes.Equal(got.Payload, live.Payload) {
		t.Fatal("preview did not arrive as one complete QoS 0 publication")
	}
	b.assertQuiet(t)
	assertControlAfterPreview(t, b, control)
}

func relayLiveInlineAndDrop(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	live, control := previewAndControl(t)
	b.session.budget.PacketBytes = 128
	oversize := live
	oversize.Payload = bytes.Repeat([]byte{42}, 256)
	if err := b.session.Publish(b.ctx, oversize); !errors.Is(err, ErrMessageBudget) {
		t.Fatal("oversized preview was not dropped at the packet budget")
	}
	b.session.budget.PacketBytes = relayFixtureLimit
	b.assertQuiet(t)
	assertControlAfterPreview(t, b, control)
	if len(b.stager.requests) != 0 {
		t.Fatal("an oversized preview attempted to stage a reference")
	}
	if err := b.session.Close(); err != nil {
		t.Fatal("could not close the fixture MQTT connection")
	}
	if err := b.session.Publish(b.ctx, live); err == nil {
		t.Fatal("a closed connection accepted a preview")
	}
}

func previewAndControl(t *testing.T) (Message, Message) {
	t.Helper()
	payload, err := proto.Marshal(&whalereinv1.EventEnvelope{
		HostId: relayFixtureHost, DeviceId: relayFixtureDevice,
		Ciphertext: bytes.Repeat([]byte{9}, 64), RelayVersion: RelayEpoch,
	})
	if err != nil {
		t.Fatal("cannot encode fixture preview")
	}
	return Message{Topic: DeviceLiveTopic(relayFixtureHost, relayFixtureDevice), QoS: 0, Payload: payload},
		Message{Topic: EventTopic(relayFixtureHost), QoS: 1, Payload: payload}
}

func assertControlAfterPreview(t *testing.T, b *relayBroker, control Message) {
	t.Helper()
	if err := b.session.Publish(b.ctx, control); err != nil {
		t.Fatal("control event was not published")
	}
	if got := b.receive(t, control.Topic); got.QoS != 1 || !bytes.Equal(got.Payload, control.Payload) {
		t.Fatal("control event did not arrive as one complete QoS 1 publication")
	}
	b.assertQuiet(t)
}

func relayLegacyWire(t *testing.T, b *relayBroker) {
	b.subscribe(t)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	metrics := diagnostics.NewMetrics()
	cfg := config.Default()
	access, err := New(Dependencies{
		Config: cfg.Broker, Transport: config.DefaultTransportEffective(),
		Connector: &fakeConnector{},
		Presence:  NewPresence(time.Minute, metrics, logger), Metrics: metrics, Logger: logger,
	})
	if err != nil {
		t.Fatal("cannot construct Access result handler")
	}
	delivered := 0
	access.SetResultHandler(func(context.Context, string, *whalereinv1.HostResult) error {
		delivered++
		return nil
	})
	topic := ResultTopic(relayFixtureHost)
	for epoch := uint32(0); epoch <= RelayEpoch; epoch++ {
		result := &whalereinv1.HostResult{
			HostId: relayFixtureHost, RequestId: "epoch", RelayVersion: epoch,
			ProtocolVersion: config.MinSupportedProtocolVersion, Status: whalereinv1.OnlineStatus_succeeded,
		}
		publishProto(t, b.sender, topic, result)
		access.HandleMessage(messageFromPacket(b.receive(t, topic)))
		if epoch < RelayEpoch && delivered != 0 {
			t.Fatal("retired relayed result reached the Access result handler")
		}
	}
	if delivered != 1 {
		t.Fatal("current epoch result did not reach the Access result handler exactly once")
	}
}
