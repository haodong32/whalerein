package broker

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

// fakeSession is the in-process transport a unit test drives directly.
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

func newFakeSession() *fakeSession { return &fakeSession{done: make(chan struct{})} }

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
		Config:   config.BrokerConfig{PublishTimeout: config.Duration(time.Second)},
		Presence: presence, Connector: connector,
		Metrics: metrics, Masker: diagnostics.NewMaskerWithKey([]byte("broker")),
		Logger: logger,
	})
	if err != nil {
		t.Fatal(err)
	}
	return service
}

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

func newPresence() *Presence {
	p := NewPresence(50*time.Millisecond, diagnostics.NewMetrics(), slog.New(slog.NewTextHandler(io.Discard, nil)))
	p.SetBrokerEpoch("1111111111111111")
	return p
}
