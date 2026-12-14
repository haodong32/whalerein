package requestlane

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"google.golang.org/protobuf/proto"
)

const (
	testHost   = "host-1"
	testDevice = "device-1"
	testReq    = "req-1"
)

type fakeAuth struct {
	err      error
	calls    int
	lastHost string
}

func (f *fakeAuth) AuthorizeHost(_ context.Context, _ auth.Identity, hostID string) error {
	f.calls++
	f.lastHost = hostID
	return f.err
}

type fakeRequests struct {
	receipt    *whalereinv1.RequestReceipt
	state      *whalereinv1.RequestState
	host       string
	hostErr    error
	releaseErr error
	renewErr   error
	err        error
	submits    int
	lastInput  requests.SubmitInput
	renewed    int
	released   int
}

func (f *fakeRequests) SubmitReceipt(_ context.Context, input requests.SubmitInput) (*whalereinv1.RequestReceipt, error) {
	f.submits++
	f.lastInput = input
	if f.err != nil {
		return nil, f.err
	}
	return f.receipt, nil
}

func (f *fakeRequests) ReleaseState(_ context.Context, _, _, _ string, _ int64) (*whalereinv1.RequestState, error) {
	f.released++
	if err := firstError(f.releaseErr, f.err); err != nil {
		return nil, err
	}
	return f.state, nil
}

func firstError(primary, fallback error) error {
	if primary != nil {
		return primary
	}
	return fallback
}

func (f *fakeRequests) HostForRequest(_ context.Context, _, _ string) (string, error) {
	if err := firstError(f.hostErr, f.err); err != nil {
		return "", err
	}
	return f.host, nil
}

func (f *fakeRequests) RenewLease(_ context.Context, _, _, _ string) error {
	f.renewed++
	return firstError(f.renewErr, f.err)
}

type fakeQuota struct {
	blocked bool
	err     error
}

func (f *fakeQuota) RelayBlock(context.Context, string, string) (time.Time, bool, error) {
	return time.Time{}, f.blocked, f.err
}

type fakePublisher struct {
	receipts    []*whalereinv1.RequestReceipt
	states      []*whalereinv1.RequestState
	acks        []string
	stateErrors []uint32
	ackStatuses []uint32
	err         error
	lastHost    string
	lastDevice  string
}

func (f *fakePublisher) PublishRequestReceipt(_ context.Context, hostID, deviceID string, receipt *whalereinv1.RequestReceipt) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.receipts = append(f.receipts, receipt)
	return f.err
}

func (f *fakePublisher) PublishRequestState(_ context.Context, hostID, deviceID string, state *whalereinv1.RequestState) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.states = append(f.states, state)
	return f.err
}

func (f *fakePublisher) PublishHeartbeatAck(_ context.Context, hostID, deviceID, requestID string) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.acks = append(f.acks, requestID)
	return f.err
}

func (f *fakePublisher) PublishRequestStateError(_ context.Context, hostID, deviceID, requestID string, errorCode uint32) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.stateErrors = append(f.stateErrors, errorCode)
	return f.err
}

func (f *fakePublisher) PublishHeartbeatAckStatus(_ context.Context, hostID, deviceID, requestID string, errorCode uint32) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.ackStatuses = append(f.ackStatuses, errorCode)
	return f.err
}

func commandMessage(t *testing.T, device string, request *whalereinv1.HostRequest) broker.Message {
	t.Helper()
	payload, err := proto.Marshal(request)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	return broker.Message{
		Topic:     broker.DeviceCommandTopic(testHost, device),
		Payload:   payload,
		Publisher: broker.Publisher{Kind: "device", DeviceID: device, SessionID: "session-1"},
	}
}

func validCommand() *whalereinv1.HostRequest {
	return &whalereinv1.HostRequest{
		RequestId:       testReq,
		CommandId:       "cmd-1",
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1,
		RelayVersion:    broker.RelayEpoch,
		ExpiresAtUnixMs: time.Now().Add(time.Minute).UnixMilli(),
		Body:            []byte("ciphertext"),
		PayloadDigest:   []byte("digest"),
		ChannelId:       "channel-1",
		TraceId:         "trace-1",
		HostId:          testHost,
		DeviceId:        testDevice,
	}
}

func newService(t *testing.T, authn Auth, reqs Requests, quota QuotaChecker, pub Publisher) *Service {
	t.Helper()
	service, err := New(Dependencies{Auth: authn, Requests: reqs, Quota: quota, Publisher: pub, MaxBodyBytes: 1 << 20})
	if err != nil {
		t.Fatalf("new: %v", err)
	}
	return service
}

func TestSubmitPublishesReceiptForTheOwnDeviceLane(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{receipt: &whalereinv1.RequestReceipt{RequestId: testReq, Status: whalereinv1.OnlineStatus_received}}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)

	service.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))

	if reqs.submits != 1 {
		t.Fatalf("submits = %d", reqs.submits)
	}
	if reqs.lastInput.DeviceID != testDevice || reqs.lastInput.SessionID != "session-1" || reqs.lastInput.HostID != testHost {
		t.Fatalf("input = %+v", reqs.lastInput)
	}
	if reqs.lastInput.Request.GetHostId() != testHost || reqs.lastInput.Request.GetDeviceId() != testDevice {
		t.Fatalf("request identity = %+v", reqs.lastInput.Request)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetRequestId() != testReq {
		t.Fatalf("receipts = %+v", pub.receipts)
	}
	if pub.lastHost != testHost || pub.lastDevice != testDevice {
		t.Fatalf("published to %q/%q", pub.lastHost, pub.lastDevice)
	}
}

func TestSubmitRejectsForeignPublisherWithoutReply(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)

	message := commandMessage(t, testDevice, validCommand())
	message.Publisher.DeviceID = "other-device"
	service.Submit(context.Background(), message)

	if reqs.submits != 0 || len(pub.receipts) != 0 {
		t.Fatalf("submits=%d receipts=%d", reqs.submits, len(pub.receipts))
	}
}

func TestSubmitRejectsNonCommandKind(t *testing.T) {
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)

	request := validCommand()
	request.Kind = whalereinv1.RequestKind_REQUEST_KIND_QUERY
	service.Submit(context.Background(), commandMessage(t, testDevice, request))

	if reqs.submits != 0 {
		t.Fatalf("submits = %d", reqs.submits)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
		t.Fatalf("receipts = %+v", pub.receipts)
	}
}

func TestSubmitRejectsDeniedAuthorityAndQuota(t *testing.T) {
	for name, test := range map[string]struct {
		authn *fakeAuth
		quota *fakeQuota
	}{
		"authority": {authn: &fakeAuth{err: errors.New("revoked")}},
		"quota":     {authn: &fakeAuth{}, quota: &fakeQuota{blocked: true}},
	} {
		t.Run(name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, test.authn, reqs, test.quota, pub)
			service.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
			if reqs.submits != 0 {
				t.Fatalf("submits = %d", reqs.submits)
			}
			if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
				t.Fatalf("receipts = %+v", pub.receipts)
			}
		})
	}
}

func TestSubmitRejectsOversizedAndMalformedBodies(t *testing.T) {
	for name, message := range map[string]broker.Message{
		"oversized": {Topic: broker.DeviceCommandTopic(testHost, testDevice), Payload: make([]byte, 2<<20),
			Publisher: broker.Publisher{Kind: "device", DeviceID: testDevice}},
		"malformed": {Topic: broker.DeviceCommandTopic(testHost, testDevice), Payload: []byte("not-protobuf"),
			Publisher: broker.Publisher{Kind: "device", DeviceID: testDevice}},
	} {
		t.Run(name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{}, reqs, nil, pub)
			service.Submit(context.Background(), message)
			if reqs.submits != 0 {
				t.Fatalf("submits = %d", reqs.submits)
			}
		})
	}
}

func TestStatePublishesOnlyForTheRequestsOwnHost(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{host: testHost, state: &whalereinv1.RequestState{RequestId: testReq, HostId: testHost}}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)

	service.State(context.Background(), broker.Message{
		Topic:      broker.DeviceReadTopic(testHost, testDevice),
		Publisher:  broker.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Properties: broker.MessageProperties{CorrelationData: []byte(testReq)},
	})
	if len(pub.states) != 1 || pub.states[0].GetRequestId() != testReq {
		t.Fatalf("states = %+v", pub.states)
	}

	// A request that belongs to another host must not be answered through this
	// host's lane.
	reqs.host = "other-host"
	reqs.state = &whalereinv1.RequestState{RequestId: testReq}
	service.State(context.Background(), broker.Message{
		Topic:      broker.DeviceReadTopic(testHost, testDevice),
		Publisher:  broker.Publisher{Kind: "device", DeviceID: testDevice},
		Properties: broker.MessageProperties{CorrelationData: []byte(testReq)},
	})
	if len(pub.states) != 1 {
		t.Fatalf("states leaked = %+v", pub.states)
	}
	if len(pub.stateErrors) != 1 || pub.stateErrors[0] != ReplyNotFound {
		t.Fatalf("foreign host read status = %+v, want a generic not-found", pub.stateErrors)
	}
}

func TestRenewRequiresAuthorityAndPublishesAck(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{host: testHost}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)
	message := broker.Message{
		Topic:      broker.DeviceHeartbeatTopic(testHost, testDevice),
		Publisher:  broker.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Properties: broker.MessageProperties{CorrelationData: []byte(testReq)},
	}
	service.Renew(context.Background(), message)
	if reqs.renewed != 1 || len(pub.acks) != 1 || pub.acks[0] != testReq {
		t.Fatalf("renewed=%d acks=%+v", reqs.renewed, pub.acks)
	}

	authn.err = errors.New("revoked")
	service.Renew(context.Background(), message)
	if reqs.renewed != 1 || len(pub.acks) != 1 {
		t.Fatalf("denied renewal renewed=%d acks=%+v", reqs.renewed, pub.acks)
	}
	if len(pub.ackStatuses) != 1 || pub.ackStatuses[0] != ReplyForbidden {
		t.Fatalf("denied renewal status = %+v", pub.ackStatuses)
	}
}

func TestReadAndHeartbeatReplyWithTerminalAndRetryableStatuses(t *testing.T) {
	cases := []struct {
		name       string
		host       string
		hostErr    error
		releaseErr error
		renewErr   error
		wantCode   uint32
	}{
		{name: "unknown request", hostErr: requests.ErrNotFound, wantCode: ReplyNotFound},
		{name: "transient lookup", hostErr: errors.New("db down"), wantCode: ReplyUnavailable},
		{name: "transient release", host: testHost, releaseErr: errors.New("db down"), wantCode: ReplyUnavailable},
		{name: "terminal release", host: testHost, releaseErr: requests.ErrConflict, wantCode: ReplyConflict},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			reqs := &fakeRequests{host: tc.host, hostErr: tc.hostErr, releaseErr: tc.releaseErr, state: &whalereinv1.RequestState{RequestId: testReq}}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{}, reqs, nil, pub)
			service.State(context.Background(), broker.Message{
				Topic:      broker.DeviceReadTopic(testHost, testDevice),
				Publisher:  broker.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
				Properties: broker.MessageProperties{CorrelationData: []byte(testReq)},
			})
			if len(pub.states) != 0 {
				t.Fatalf("unexpected state reply: %+v", pub.states)
			}
			if len(pub.stateErrors) != 1 || pub.stateErrors[0] != tc.wantCode {
				t.Fatalf("state status = %+v, want %d", pub.stateErrors, tc.wantCode)
			}
		})
	}

	// Heartbeat: a transient store failure is retryable, an unavailable
	// authority check is retryable, and an unknown request is terminal.
	for _, tc := range []struct {
		name     string
		host     string
		hostErr  error
		renewErr error
		authErr  error
		want     uint32
	}{
		{name: "unknown request", hostErr: requests.ErrNotFound, want: ReplyNotFound},
		{name: "transient renew", host: testHost, renewErr: errors.New("db down"), want: ReplyUnavailable},
		{name: "authority unavailable", host: testHost, authErr: auth.ErrUnavailable, want: ReplyUnavailable},
		{name: "authority denied", host: testHost, authErr: auth.ErrForbidden, want: ReplyForbidden},
	} {
		t.Run("heartbeat/"+tc.name, func(t *testing.T) {
			reqs := &fakeRequests{host: tc.host, hostErr: tc.hostErr, renewErr: tc.renewErr}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{err: tc.authErr}, reqs, nil, pub)
			service.Renew(context.Background(), broker.Message{
				Topic:      broker.DeviceHeartbeatTopic(testHost, testDevice),
				Publisher:  broker.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
				Properties: broker.MessageProperties{CorrelationData: []byte(testReq)},
			})
			if len(pub.acks) != 0 {
				t.Fatalf("unexpected ack: %+v", pub.acks)
			}
			if len(pub.ackStatuses) != 1 || pub.ackStatuses[0] != tc.want {
				t.Fatalf("heartbeat status = %+v, want %d", pub.ackStatuses, tc.want)
			}
		})
	}
}
