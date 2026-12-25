package requestlane

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"math"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"github.com/whalerein/whalerein/services/access/internal/ws"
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
	resetAt time.Time
}

func (f *fakeQuota) RelayBlock(context.Context, string, string) (time.Time, bool, error) {
	return f.resetAt, f.blocked, f.err
}

type fakePublisher struct {
	receipts      []*whalereinv1.RequestReceipt
	receiptErrors []uint32
	states        []*whalereinv1.RequestState
	acks          []string
	stateErrors   []uint32
	ackStatuses   []uint32
	hints         []ws.ReplyHint
	err           error
	lastHost      string
	lastDevice    string
}

func (f *fakePublisher) PublishRequestReceipt(_ context.Context, hostID, deviceID string, receipt *whalereinv1.RequestReceipt) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.receipts = append(f.receipts, receipt)
	return f.err
}

func (f *fakePublisher) PublishRequestReceiptError(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.hints = append(f.hints, hint)
	f.receiptErrors = append(f.receiptErrors, errorCode)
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

func (f *fakePublisher) PublishRequestStateError(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.hints = append(f.hints, hint)
	f.stateErrors = append(f.stateErrors, errorCode)
	return f.err
}

func (f *fakePublisher) PublishHeartbeatAckStatus(_ context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error {
	f.lastHost, f.lastDevice = hostID, deviceID
	f.hints = append(f.hints, hint)
	f.ackStatuses = append(f.ackStatuses, errorCode)
	return f.err
}

func commandMessage(t *testing.T, device string, request *whalereinv1.HostRequest) ws.ServerMessage {
	t.Helper()
	payload, err := proto.Marshal(request)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	return ws.ServerMessage{
		Channel:   ws.DeviceCommandChannel(testHost, device),
		Body:      payload,
		Publisher: ws.Publisher{Kind: "device", DeviceID: device, SessionID: "session-1"},
	}
}

func validCommand() *whalereinv1.HostRequest {
	return &whalereinv1.HostRequest{
		RequestId:       testReq,
		CommandId:       "cmd-1",
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1,
		RelayVersion:    ws.RelayEpoch,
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

func TestSubmitRejectsADedupedReceiptUnderANewRequestIdentity(t *testing.T) {
	reqs := &fakeRequests{receipt: &whalereinv1.RequestReceipt{
		RequestId: "req-old",
		CommandId: "cmd-1",
		Status:    whalereinv1.OnlineStatus_succeeded,
	}}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)
	request := validCommand()
	request.RequestId = "req-new"

	service.Submit(context.Background(), commandMessage(t, testDevice, request))

	if reqs.submits != 1 || len(pub.receipts) != 1 {
		t.Fatalf("submits=%d receipts=%d", reqs.submits, len(pub.receipts))
	}
	if pub.receipts[0].GetRequestId() != "req-new" ||
		pub.receipts[0].GetCommandId() != "cmd-1" ||
		pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
		t.Fatalf("receipt body = %+v", pub.receipts[0])
	}
}

func TestSubmitReturnsTheDurableReceiptForTheSameRequestIdentity(t *testing.T) {
	reqs := &fakeRequests{receipt: &whalereinv1.RequestReceipt{
		RequestId: testReq,
		CommandId: "cmd-1",
		Status:    whalereinv1.OnlineStatus_succeeded,
	}}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)

	service.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))

	if len(pub.receipts) != 1 ||
		pub.receipts[0].GetRequestId() != testReq ||
		pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_succeeded {
		t.Fatalf("receipt = %+v", pub.receipts)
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

func TestSubmitSeparatesDeniedAuthorityFromQuota(t *testing.T) {
	// A lost Host authority stays a terminal rejected receipt, which Core maps
	// to a forbidden error. An active quota block is cost protection and must
	// answer with the retryable receipt status instead, so the client keeps its
	// Device authorization and retries after the block lifts.
	for name, test := range map[string]struct {
		authn       *fakeAuth
		quota       *fakeQuota
		wantReceipt bool
		wantStatus  uint32
	}{
		"authority": {authn: &fakeAuth{err: errors.New("revoked")}, wantReceipt: true},
		"quota":     {authn: &fakeAuth{}, quota: &fakeQuota{blocked: true}, wantStatus: ReplyUnavailable},
	} {
		t.Run(name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, test.authn, reqs, test.quota, pub)
			service.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
			if reqs.submits != 0 {
				t.Fatalf("submits = %d", reqs.submits)
			}
			if test.wantReceipt {
				if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
					t.Fatalf("receipts = %+v", pub.receipts)
				}
				if len(pub.receiptErrors) != 0 {
					t.Fatalf("authority denial published a retryable status: %v", pub.receiptErrors)
				}
				return
			}
			if len(pub.receipts) != 0 {
				t.Fatalf("quota block published a rejected receipt: %+v", pub.receipts)
			}
			if len(pub.receiptErrors) != 1 || pub.receiptErrors[0] != test.wantStatus {
				t.Fatalf("quota receipt status = %v, want [%d]", pub.receiptErrors, test.wantStatus)
			}
		})
	}
}

func TestSubmitPreservesRetryableAuthorityAndStoreFailures(t *testing.T) {
	for name, test := range map[string]struct {
		authn      *fakeAuth
		reqs       *fakeRequests
		wantSubmit int
	}{
		"authority unavailable": {
			authn:      &fakeAuth{err: &auth.AuthorityDenial{StatusCode: 503}},
			reqs:       &fakeRequests{},
			wantSubmit: 0,
		},
		"request store unavailable": {
			authn:      &fakeAuth{},
			reqs:       &fakeRequests{err: requests.ErrUnavailable},
			wantSubmit: 1,
		},
	} {
		t.Run(name, func(t *testing.T) {
			pub := &fakePublisher{}
			service := newService(t, test.authn, test.reqs, nil, pub)
			service.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
			if test.reqs.submits != test.wantSubmit {
				t.Fatalf("submits = %d, want %d", test.reqs.submits, test.wantSubmit)
			}
			if len(pub.receipts) != 0 {
				t.Fatalf("retryable failure published a rejected receipt: %+v", pub.receipts)
			}
			if len(pub.receiptErrors) != 1 || pub.receiptErrors[0] != ReplyUnavailable {
				t.Fatalf("receipt errors = %v, want [%d]", pub.receiptErrors, ReplyUnavailable)
			}
		})
	}
}

func TestSubmitRejectsOversizedAndMalformedBodies(t *testing.T) {
	for name, message := range map[string]ws.ServerMessage{
		"oversized": {Channel: ws.DeviceCommandChannel(testHost, testDevice), Body: make([]byte, 2<<20),
			Publisher: ws.Publisher{Kind: "device", DeviceID: testDevice}},
		"malformed": {Channel: ws.DeviceCommandChannel(testHost, testDevice), Body: []byte("not-protobuf"),
			Publisher: ws.Publisher{Kind: "device", DeviceID: testDevice}},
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

func TestResourceIdentifiersUseTheSharedPrintableASCIIContract(t *testing.T) {
	for _, value := range []string{
		"req-1",
		"cmd_1",
		"req@=+~!#$%&'()*,-.;:/?[]^_{}",
		strings.Repeat("a", 128),
	} {
		if !validResourceID(value) {
			t.Fatalf("validResourceID(%q) = false, want true", value)
		}
	}
	for _, value := range []string{
		"",
		"bad|id",
		"bad id",
		"bad\tid",
		"bad\nid",
		"bad\x00id",
		"bad\x7fid",
		"caf\u00e9",
		strings.Repeat("a", 129),
	} {
		if validResourceID(value) {
			t.Fatalf("validResourceID(%q) = true, want false", value)
		}
	}
}

func TestSubmitAcceptsPunctuatedIDsAndKeepsMalformedIDReplies(t *testing.T) {
	requestID := "req@=+~!#$%&'()*,-.;:/?[]^_{}"
	commandID := "cmd@=+~!#$%&'()*,-.;:/?[]^_{}"
	request := validCommand()
	request.RequestId = requestID
	request.CommandId = commandID
	reqs := &fakeRequests{receipt: &whalereinv1.RequestReceipt{RequestId: requestID, Status: whalereinv1.OnlineStatus_received}}
	pub := &fakePublisher{}
	service := newService(t, &fakeAuth{}, reqs, nil, pub)
	service.Submit(context.Background(), commandMessage(t, testDevice, request))
	if reqs.submits != 1 {
		t.Fatalf("punctuated IDs must reach the store, submits = %d", reqs.submits)
	}
	if reqs.lastInput.Request.GetRequestId() != requestID || reqs.lastInput.Request.GetCommandId() != commandID {
		t.Fatalf("stored IDs = %+v", reqs.lastInput.Request)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_received {
		t.Fatalf("receipts = %+v", pub.receipts)
	}

	for name, requestID := range map[string]string{
		"empty":     "",
		"pipe":      "bad|request",
		"control":   "bad\x01request",
		"129 bytes": strings.Repeat("r", 129),
	} {
		t.Run("malformed-request/"+name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{}, reqs, nil, pub)
			request := validCommand()
			request.RequestId = requestID
			service.Submit(context.Background(), commandMessage(t, testDevice, request))
			if reqs.submits != 0 {
				t.Fatal("malformed request ID reached the store")
			}
			if len(pub.receipts) != 0 {
				t.Fatalf("unaddressable request ID must be dropped, receipts = %+v", pub.receipts)
			}
		})
	}

	for name, commandID := range map[string]string{
		"pipe":      "bad|command",
		"control":   "bad\x01command",
		"129 bytes": strings.Repeat("c", 129),
	} {
		t.Run("malformed-command/"+name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{}, reqs, nil, pub)
			request := validCommand()
			request.CommandId = commandID
			service.Submit(context.Background(), commandMessage(t, testDevice, request))
			if reqs.submits != 0 {
				t.Fatal("malformed command ID reached the store")
			}
			if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
				t.Fatalf("rejection receipt = %+v", pub.receipts)
			}
		})
	}
}

func TestStatePublishesOnlyForTheRequestsOwnHost(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{host: testHost, state: &whalereinv1.RequestState{RequestId: testReq, HostId: testHost}}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)

	service.State(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceReadChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Correlation: testReq,
	})
	if len(pub.states) != 1 || pub.states[0].GetRequestId() != testReq {
		t.Fatalf("states = %+v", pub.states)
	}

	// A request that belongs to another host must not be answered through this
	// host's lane.
	reqs.host = "other-host"
	reqs.state = &whalereinv1.RequestState{RequestId: testReq}
	service.State(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceReadChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
		Correlation: testReq,
	})
	if len(pub.states) != 1 {
		t.Fatalf("states leaked = %+v", pub.states)
	}
	if len(pub.stateErrors) != 1 || pub.stateErrors[0] != ReplyNotFound {
		t.Fatalf("foreign host read status = %+v, want a generic not-found", pub.stateErrors)
	}
}

func TestStateRejectsARequestReadAfterHostAuthorityIsLost(t *testing.T) {
	for _, tc := range []struct {
		name string
		err  error
		want uint32
	}{
		{name: "revoked host", err: errors.New("revoked"), want: ReplyForbidden},
		{name: "authority unavailable", err: auth.ErrUnavailable, want: ReplyUnavailable},
		{name: "authority store unavailable", err: &auth.AuthorityDenial{
			StatusCode: 503,
			Cause:      errors.New("db down"),
		}, want: ReplyUnavailable},
	} {
		t.Run(tc.name, func(t *testing.T) {
			authn := &fakeAuth{err: tc.err}
			reqs := &fakeRequests{host: testHost, state: &whalereinv1.RequestState{RequestId: testReq}}
			pub := &fakePublisher{}
			service := newService(t, authn, reqs, nil, pub)

			service.State(context.Background(), ws.ServerMessage{
				Channel:     ws.DeviceReadChannel(testHost, testDevice),
				Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
				Correlation: testReq,
			})

			if len(pub.states) != 0 {
				t.Fatalf("unauthorized read leaked state: %+v", pub.states)
			}
			if len(pub.stateErrors) != 1 || pub.stateErrors[0] != tc.want {
				t.Fatalf("read status = %+v, want %d", pub.stateErrors, tc.want)
			}
			if reqs.released != 0 {
				t.Fatalf("unauthorized read released state %d times", reqs.released)
			}
		})
	}
}

func TestRenewRequiresAuthorityAndPublishesAck(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{host: testHost}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)
	message := ws.ServerMessage{
		Channel:     ws.DeviceHeartbeatChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Correlation: testReq,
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

func TestRenewRequiresAuthorityWithoutADeviceSession(t *testing.T) {
	authn := &fakeAuth{err: errors.New("revoked")}
	reqs := &fakeRequests{host: testHost}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)

	service.Renew(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceHeartbeatChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
		Correlation: testReq,
	})

	if reqs.renewed != 0 {
		t.Fatalf("unauthorized heartbeat renewed the lease %d times", reqs.renewed)
	}
	if len(pub.acks) != 0 {
		t.Fatalf("unauthorized heartbeat was acknowledged: %+v", pub.acks)
	}
	if len(pub.ackStatuses) != 1 || pub.ackStatuses[0] != ReplyForbidden {
		t.Fatalf("heartbeat status = %+v, want forbidden", pub.ackStatuses)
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
			service.State(context.Background(), ws.ServerMessage{
				Channel:     ws.DeviceReadChannel(testHost, testDevice),
				Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
				Correlation: testReq,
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
		{name: "authority store unavailable", host: testHost, authErr: &auth.AuthorityDenial{
			StatusCode: 503,
			Cause:      errors.New("db down"),
		}, want: ReplyUnavailable},
	} {
		t.Run("heartbeat/"+tc.name, func(t *testing.T) {
			reqs := &fakeRequests{host: tc.host, hostErr: tc.hostErr, renewErr: tc.renewErr}
			pub := &fakePublisher{}
			service := newService(t, &fakeAuth{err: tc.authErr}, reqs, nil, pub)
			service.Renew(context.Background(), ws.ServerMessage{
				Channel:     ws.DeviceHeartbeatChannel(testHost, testDevice),
				Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
				Correlation: testReq,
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

// TestRequestLaneValidationQuotaAndPublishFailures exercises every refusal and
// logging branch without bypassing the authenticated publisher.
func TestRequestLaneValidationQuotaAndPublishFailures(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("lane without dependencies was built")
	}
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	newLane := func(authn Auth, reqs Requests, quota QuotaChecker, pub Publisher) *Service {
		t.Helper()
		service, err := New(Dependencies{Auth: authn, Requests: reqs, Quota: quota, Publisher: pub, MaxBodyBytes: 1 << 20, Logger: logger})
		if err != nil {
			t.Fatal(err)
		}
		return service
	}

	// A publisher whose bound Host disagrees with the channel is not admitted.
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	lane := newLane(&fakeAuth{}, reqs, nil, pub)
	message := commandMessage(t, testDevice, validCommand())
	message.Publisher.HostID = "other-host"
	lane.Submit(context.Background(), message)
	if reqs.submits != 0 {
		t.Fatal("foreign bound Host reached the request store")
	}

	for name, mutate := range map[string]func(*whalereinv1.HostRequest){
		"foreign host":    func(r *whalereinv1.HostRequest) { r.HostId = "other-host" },
		"foreign device":  func(r *whalereinv1.HostRequest) { r.DeviceId = "other-device" },
		"invalid channel": func(r *whalereinv1.HostRequest) { r.ChannelId = "bad|id" },
		"invalid command": func(r *whalereinv1.HostRequest) { r.CommandId = "bad id" },
	} {
		t.Run("submit/"+name, func(t *testing.T) {
			reqs := &fakeRequests{}
			pub := &fakePublisher{}
			lane := newLane(&fakeAuth{}, reqs, nil, pub)
			request := validCommand()
			mutate(request)
			lane.Submit(context.Background(), commandMessage(t, testDevice, request))
			if reqs.submits != 0 {
				t.Fatal("invalid request reached the store")
			}
			if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected {
				t.Fatalf("rejection receipt = %+v", pub.receipts)
			}
		})
	}

	// A quota read error logs and fails open, while a blocked workspace keeps
	// the request lane retryable instead of denying authority.
	quotaErr := &fakeQuota{err: errors.New("db down")}
	pub = &fakePublisher{}
	lane = newLane(&fakeAuth{}, &fakeRequests{receipt: &whalereinv1.RequestReceipt{RequestId: testReq, Status: whalereinv1.OnlineStatus_received}}, quotaErr, pub)
	lane.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
	if len(pub.receipts) != 1 || pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_received {
		t.Fatalf("quota read error rejected the request: %+v", pub.receipts)
	}
	// A publish failure is logged without panicking.
	pub = &fakePublisher{err: errors.New("peer gone")}
	lane = newLane(&fakeAuth{}, &fakeRequests{receipt: &whalereinv1.RequestReceipt{RequestId: testReq}}, nil, pub)
	lane.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
	if len(pub.receipts) != 1 {
		t.Fatalf("failed receipt publish = %+v", pub.receipts)
	}

	// Read: a malformed correlation is dropped, a blocked workspace is refused
	// retryably, and a failed publisher is logged.
	lane = newLane(&fakeAuth{}, &fakeRequests{}, nil, &fakePublisher{})
	lane.State(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceReadChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
		Correlation: "",
	})
	pub = &fakePublisher{}
	lane = newLane(&fakeAuth{}, &fakeRequests{host: testHost}, &fakeQuota{blocked: true}, pub)
	lane.State(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceReadChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
		Correlation: testReq,
	})
	if len(pub.stateErrors) != 1 || pub.stateErrors[0] != ReplyUnavailable {
		t.Fatalf("blocked read status = %+v", pub.stateErrors)
	}
	pub = &fakePublisher{err: errors.New("peer gone")}
	lane = newLane(&fakeAuth{}, &fakeRequests{host: testHost, state: &whalereinv1.RequestState{RequestId: testReq}}, &fakeQuota{err: errors.New("db down")}, pub)
	lane.State(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceReadChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
		Correlation: testReq,
	})
	if len(pub.states) != 1 {
		t.Fatalf("quota-error read state = %+v", pub.states)
	}

	// Heartbeat: a malformed correlation is dropped and a blocked workspace is
	// refused retryably before the lease is renewed.
	lane = newLane(&fakeAuth{}, &fakeRequests{}, nil, &fakePublisher{})
	lane.Renew(context.Background(), ws.ServerMessage{
		Channel:   ws.DeviceHeartbeatChannel(testHost, testDevice),
		Publisher: ws.Publisher{Kind: "device", DeviceID: testDevice},
	})
	reqs = &fakeRequests{host: testHost}
	pub = &fakePublisher{}
	lane = newLane(&fakeAuth{}, reqs, &fakeQuota{blocked: true}, pub)
	lane.Renew(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceHeartbeatChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Correlation: testReq,
	})
	if reqs.renewed != 0 || len(pub.ackStatuses) != 1 || pub.ackStatuses[0] != ReplyUnavailable {
		t.Fatalf("blocked heartbeat renewed=%d status=%+v", reqs.renewed, pub.ackStatuses)
	}
	pub = &fakePublisher{err: errors.New("peer gone")}
	lane = newLane(&fakeAuth{}, &fakeRequests{host: testHost}, &fakeQuota{err: errors.New("db down")}, pub)
	lane.Renew(context.Background(), ws.ServerMessage{
		Channel:     ws.DeviceHeartbeatChannel(testHost, testDevice),
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
		Correlation: testReq,
	})
	if len(pub.acks) != 1 {
		t.Fatalf("failed heartbeat publish = %+v", pub.acks)
	}

	// Every stable request error maps to a terminal reply; only infrastructure
	// errors are retryable.
	for _, tc := range []struct {
		err  error
		want uint32
	}{
		{requests.ErrForbidden, ReplyForbidden},
		{requests.ErrExpired, ReplyConflict},
		{errors.New("db down"), ReplyUnavailable},
	} {
		reqs := &fakeRequests{host: testHost, releaseErr: tc.err}
		pub := &fakePublisher{}
		lane := newLane(&fakeAuth{}, reqs, nil, pub)
		lane.State(context.Background(), ws.ServerMessage{
			Channel:     ws.DeviceReadChannel(testHost, testDevice),
			Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice},
			Correlation: testReq,
		})
		if len(pub.stateErrors) != 1 || pub.stateErrors[0] != tc.want {
			t.Fatalf("status for %v = %+v, want %d", tc.err, pub.stateErrors, tc.want)
		}
	}
}

// TestQuotaBlockCarriesReasonAndRetryHintOnEveryLane proves that a quota block
// answers 503 with reason=quota_exhausted and the meter reset delta on the
// receipt, state and heartbeat-ack lanes, while lost authority stays a plain
// 403 without any reason.
func TestQuotaBlockCarriesReasonAndRetryHintOnEveryLane(t *testing.T) {
	now := time.Date(2026, 12, 16, 12, 0, 0, 0, time.UTC)
	quota := &fakeQuota{blocked: true, resetAt: now.Add(90 * time.Second)}
	want := ws.ReplyHint{Reason: uint32(whalereinv1.ErrorCode_quota_exhausted), RetryAfterMs: 90_000}
	newLane := func(authn Auth, reqs Requests, q QuotaChecker, pub Publisher) *Service {
		service, err := New(Dependencies{Auth: authn, Requests: reqs, Quota: q, Publisher: pub, MaxBodyBytes: 1 << 20, Now: func() time.Time { return now }})
		if err != nil {
			t.Fatalf("New: %v", err)
		}
		return service
	}
	stateMessage := ws.ServerMessage{Channel: ws.DeviceReadChannel(testHost, testDevice), Publisher: ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"}, Correlation: testReq}
	beatMessage := ws.ServerMessage{Channel: ws.DeviceHeartbeatChannel(testHost, testDevice), Publisher: ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"}, Correlation: testReq}

	lanes := map[string]func(*Service, *fakePublisher) (uint32, ws.ReplyHint){
		"receipt": func(s *Service, pub *fakePublisher) (uint32, ws.ReplyHint) {
			s.Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
			if len(pub.receiptErrors) != 1 {
				t.Fatalf("receipt errors = %v", pub.receiptErrors)
			}
			return pub.receiptErrors[0], pub.hints[0]
		},
		"state": func(s *Service, pub *fakePublisher) (uint32, ws.ReplyHint) {
			s.State(context.Background(), stateMessage)
			if len(pub.stateErrors) != 1 {
				t.Fatalf("state errors = %v", pub.stateErrors)
			}
			return pub.stateErrors[0], pub.hints[0]
		},
		"heartbeat-ack": func(s *Service, pub *fakePublisher) (uint32, ws.ReplyHint) {
			s.Renew(context.Background(), beatMessage)
			if len(pub.ackStatuses) != 1 {
				t.Fatalf("ack statuses = %v", pub.ackStatuses)
			}
			return pub.ackStatuses[0], pub.hints[0]
		},
	}
	for name, run := range lanes {
		t.Run(name+" quota", func(t *testing.T) {
			pub := &fakePublisher{}
			code, hint := run(newLane(&fakeAuth{}, &fakeRequests{host: testHost}, quota, pub), pub)
			if code != ReplyUnavailable || hint != want {
				t.Fatalf("quota reply = %d %+v, want %d %+v", code, hint, ReplyUnavailable, want)
			}
		})
		t.Run(name+" unknown reset", func(t *testing.T) {
			pub := &fakePublisher{}
			code, hint := run(newLane(&fakeAuth{}, &fakeRequests{host: testHost}, &fakeQuota{blocked: true}, pub), pub)
			if code != ReplyUnavailable || hint.Reason != want.Reason || hint.RetryAfterMs != 0 {
				t.Fatalf("unknown-reset reply = %d %+v", code, hint)
			}
		})
	}
	for name, run := range map[string]func(*Service, *fakePublisher){
		"state": func(s *Service, pub *fakePublisher) {
			s.State(context.Background(), stateMessage)
			if len(pub.stateErrors) != 1 || pub.stateErrors[0] != ReplyForbidden || pub.hints[0] != (ws.ReplyHint{}) {
				t.Fatalf("lost authority state = %v %+v", pub.stateErrors, pub.hints)
			}
		},
		"heartbeat-ack": func(s *Service, pub *fakePublisher) {
			s.Renew(context.Background(), beatMessage)
			if len(pub.ackStatuses) != 1 || pub.ackStatuses[0] != ReplyForbidden || pub.hints[0] != (ws.ReplyHint{}) {
				t.Fatalf("lost authority ack = %v %+v", pub.ackStatuses, pub.hints)
			}
		},
	} {
		t.Run(name+" lost authority", func(t *testing.T) {
			pub := &fakePublisher{}
			// Quota is also blocked: authority loss must win and carry no reason.
			run(newLane(&fakeAuth{err: errors.New("revoked")}, &fakeRequests{host: testHost}, quota, pub), pub)
		})
	}
	t.Run("receipt lost authority", func(t *testing.T) {
		pub := &fakePublisher{}
		newLane(&fakeAuth{err: errors.New("revoked")}, &fakeRequests{}, quota, pub).Submit(context.Background(), commandMessage(t, testDevice, validCommand()))
		if len(pub.receiptErrors) != 0 || len(pub.receipts) != 1 || len(pub.hints) != 0 {
			t.Fatalf("lost authority receipt = %+v errors=%v hints=%v", pub.receipts, pub.receiptErrors, pub.hints)
		}
	})
	t.Run("clamps oversized and past resets", func(t *testing.T) {
		huge := &fakeQuota{blocked: true, resetAt: now.Add(100 * 24 * 365 * time.Hour)}
		pub := &fakePublisher{}
		newLane(&fakeAuth{}, &fakeRequests{host: testHost}, huge, pub).State(context.Background(), stateMessage)
		if pub.hints[0].RetryAfterMs != math.MaxUint32 {
			t.Fatalf("oversized hint = %d", pub.hints[0].RetryAfterMs)
		}
		past := &fakeQuota{blocked: true, resetAt: now.Add(-time.Minute)}
		pub = &fakePublisher{}
		newLane(&fakeAuth{}, &fakeRequests{host: testHost}, past, pub).State(context.Background(), stateMessage)
		if pub.hints[0].RetryAfterMs != 0 {
			t.Fatalf("past hint = %d", pub.hints[0].RetryAfterMs)
		}
	})
}

// A command frame that is too large to decode, but still carries the
// submission's correlation, is a denial: the Device must receive the
// documented status=rejected receipt instead of a silent drop that looks like
// an Access timeout (WIRE: "A denial returns status=rejected").
func TestSubmitRejectsAnOversizeFrameOnItsCorrelation(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service, err := New(Dependencies{Auth: authn, Requests: reqs, Publisher: pub, MaxBodyBytes: 8})
	if err != nil {
		t.Fatal(err)
	}
	message := commandMessage(t, testDevice, validCommand())
	message.Correlation = testReq
	service.Submit(context.Background(), message)

	if reqs.submits != 0 {
		t.Fatalf("oversize frame reached the request store: submits = %d", reqs.submits)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetRequestId() != testReq ||
		pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected ||
		pub.receipts[0].GetErrorCode() != whalereinv1.ErrorCode_payload_too_large {
		t.Fatalf("receipts = %+v, want one rejected receipt for %q", pub.receipts, testReq)
	}
}

// An undecodable command body is denied on the caller-provided correlation for
// the same reason: no durable admission happened, and the client needs the
// deterministic rejection instead of waiting for a receipt that never arrives.
func TestSubmitRejectsAnUndecodableFrameOnItsCorrelation(t *testing.T) {
	authn := &fakeAuth{}
	reqs := &fakeRequests{}
	pub := &fakePublisher{}
	service := newService(t, authn, reqs, nil, pub)
	message := ws.ServerMessage{
		Channel:     ws.DeviceCommandChannel(testHost, testDevice),
		Body:        []byte{0xff, 0xfe, 0xfd},
		Correlation: testReq,
		Publisher:   ws.Publisher{Kind: "device", DeviceID: testDevice, SessionID: "session-1"},
	}
	service.Submit(context.Background(), message)

	if reqs.submits != 0 {
		t.Fatalf("undecodable frame reached the request store: submits = %d", reqs.submits)
	}
	if len(pub.receipts) != 1 || pub.receipts[0].GetRequestId() != testReq ||
		pub.receipts[0].GetStatus() != whalereinv1.OnlineStatus_rejected ||
		pub.receipts[0].GetErrorCode() != whalereinv1.ErrorCode_invalid_argument {
		t.Fatalf("receipts = %+v, want one rejected receipt for %q", pub.receipts, testReq)
	}
}
