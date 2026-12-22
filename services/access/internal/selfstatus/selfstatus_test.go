package selfstatus

import (
	"bytes"
	"context"
	"errors"
	"io"
	"log/slog"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

type fakePresence struct {
	online bool
	known  bool
}

func (f fakePresence) HostPresence(string) (bool, bool) { return f.online, f.known }

// switchingPresence lets a test bring the Host online after a negative answer
// from the same Access service.
type switchingPresence struct {
	mu     sync.Mutex
	online bool
	known  bool
}

func (p *switchingPresence) HostPresence(string) (bool, bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.online, p.known
}

func (p *switchingPresence) set(online, known bool) {
	p.mu.Lock()
	p.online, p.known = online, known
	p.mu.Unlock()
}

type fakePublisher struct {
	mu        sync.Mutex
	messages  []ws.ServerMessage
	onPublish func(ws.ServerMessage)
	err       error
}

func (f *fakePublisher) PublishMessage(_ context.Context, message ws.ServerMessage) error {
	f.mu.Lock()
	f.messages = append(f.messages, message)
	callback := f.onPublish
	err := f.err
	f.mu.Unlock()
	if err != nil {
		return err
	}
	if callback != nil {
		callback(message)
	}
	return nil
}

func (f *fakePublisher) count() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.messages)
}

func (f *fakePublisher) last(t *testing.T) ws.ServerMessage {
	t.Helper()
	f.mu.Lock()
	defer f.mu.Unlock()
	if len(f.messages) == 0 {
		t.Fatal("no published message")
	}
	return f.messages[len(f.messages)-1]
}

func newTestService(t *testing.T, presence Presence, publisher Publisher, mutate func(*Config)) *Service {
	t.Helper()
	cfg := Config{ExchangeTimeout: 50 * time.Millisecond}
	if mutate != nil {
		mutate(&cfg)
	}
	service, err := New(Dependencies{
		Presence: presence, Publisher: publisher, Config: cfg,
		Metrics: diagnostics.NewMetrics(),
		Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	return service
}

var (
	testHelloFrame = make([]byte, 1216)
	testReplyFrame = []byte{1, 2, 3}
)

func waitPublished(t *testing.T, published <-chan struct{}) {
	t.Helper()
	select {
	case <-published:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for SelfStatus publish")
	}
}

func challenge(seed byte) []byte {
	value := make([]byte, 24)
	for index := range value {
		value[index] = seed + byte(index)
	}
	return value
}

func decodeRequest(t *testing.T, message ws.ServerMessage) *whalereinv1.HostRequest {
	t.Helper()
	var request whalereinv1.HostRequest
	if err := proto.Unmarshal(message.Body, &request); err != nil {
		t.Fatal(err)
	}
	return &request
}

func successResult(t *testing.T, requestID, grantID string, value []byte) *whalereinv1.HostResult {
	t.Helper()
	// Core accepts a SelfStatus only when active != (revoked_at > 0); an active
	// grant is the common valid state and keeps the fixture realistic.
	body, err := proto.Marshal(&whalereinv1.SelfStatus{
		GrantId: grantID, Challenge: value, HandshakeFrame: testReplyFrame,
		Active: true, RevokedAtUnixMs: 0,
	})
	if err != nil {
		t.Fatal(err)
	}
	return &whalereinv1.HostResult{
		RequestId:    requestID,
		HostId:       "h1",
		Status:       whalereinv1.OnlineStatus_succeeded,
		ResultBody:   body,
		RelayVersion: ws.RelayEpoch,
	}
}

func TestSubmitRelaysOneBoundedServiceFrameAndReturnsTheExactHostReply(t *testing.T) {
	value := challenge(1)
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
	publisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		reply := successResult(t, request.GetRequestId(), "g1", value)
		if !service.Complete(context.Background(), "h1", reply) {
			t.Error("exact tuple did not settle the waiter")
		}
		// A duplicate reply after the exchange ended is never a second answer.
		if service.Complete(context.Background(), "h1", reply) {
			t.Error("duplicate reply resolved a second time")
		}
	}
	status, err := service.Submit(context.Background(), Input{
		DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value, Caller: "caller-1",
	})
	if err != nil {
		t.Fatalf("submit: %v", err)
	}
	if status.GetGrantId() != "g1" || !status.GetActive() || status.GetRevokedAtUnixMs() != 0 || !bytes.Equal(status.GetHandshakeFrame(), testReplyFrame) {
		t.Fatalf("status = %+v", status)
	}

	message := publisher.last(t)
	if message.Channel != ws.SelfStatusRequestChannel("h1") {
		t.Fatalf("channel = %q", message.Channel)
	}
	if message.Channel == ws.HostRequestChannel("h1") {
		t.Fatal("self-status used the ordinary Host request channel")
	}
	if message.Correlation == "" {
		t.Fatal("missing correlation data")
	}
	if message.Deadline.IsZero() {
		t.Fatal("missing deadline")
	}
	request := decodeRequest(t, message)
	if request.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_SELF_STATUS {
		t.Fatalf("kind = %v", request.GetKind())
	}
	if request.GetDeviceId() != "" || request.GetCommandId() != "" || request.GetChannelId() != "" ||
		request.GetBodyReference() != nil {
		t.Fatalf("ordinary fields leaked into the service frame: %+v", request)
	}
	if message.Correlation != request.GetRequestId() {
		t.Fatal("correlation data is not the request id")
	}
	var frame whalereinv1.SelfStatusRequest
	if err := proto.Unmarshal(request.GetBody(), &frame); err != nil {
		t.Fatal(err)
	}
	if frame.GetGrantId() != "g1" || !bytes.Equal(frame.GetChallenge(), value) ||
		frame.GetDeviceId() != "d1" || !bytes.Equal(frame.GetHandshakeFrame(), testHelloFrame) {
		t.Fatalf("frame = %+v", &frame)
	}
}

// The wire contract states that Access does not inspect or assert the grant
// state: the SelfStatus grant/challenge/finish fields bind the service frame,
// while the revocation state belongs to the sealed Host-to-Device payload.
// A Host that mirrors that state into the outer envelope must still be relayed
// unchanged for every Core-consistent grant state: active (active=true,
// revoked_at=0) and revoked (active=false, revoked_at>0).
func TestSubmitRelaysOuterGrantStateWithoutAssertingIt(t *testing.T) {
	for _, test := range []struct {
		name    string
		active  bool
		revoked int64
	}{
		{name: "active grant", active: true, revoked: 0},
		{name: "revoked grant", active: false, revoked: 1_900_000_000_000},
	} {
		t.Run(test.name, func(t *testing.T) {
			value := challenge(2)
			publisher := &fakePublisher{}
			service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
			publisher.onPublish = func(message ws.ServerMessage) {
				request := decodeRequest(t, message)
				body, err := proto.Marshal(&whalereinv1.SelfStatus{
					GrantId: "g1", Challenge: value, HandshakeFrame: testReplyFrame,
					Active: test.active, RevokedAtUnixMs: test.revoked,
				})
				if err != nil {
					t.Error(err)
					return
				}
				reply := &whalereinv1.HostResult{
					RequestId: request.GetRequestId(), HostId: "h1",
					Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body, RelayVersion: ws.RelayEpoch,
				}
				if !service.Complete(context.Background(), "h1", reply) {
					t.Error("Access asserted the outer grant state instead of relaying it")
				}
			}
			status, err := service.Submit(context.Background(), Input{
				DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value, Caller: "caller-1",
			})
			if err != nil {
				t.Fatalf("self-status with outer grant state: %v", err)
			}
			if status.GetActive() != test.active || status.GetRevokedAtUnixMs() != test.revoked ||
				!bytes.Equal(status.GetHandshakeFrame(), testReplyFrame) {
				t.Fatalf("status = %+v, want active=%v revoked=%d", status, test.active, test.revoked)
			}
		})
	}
}

func TestSubmitIgnoresForeignTupleRepliesUntilTheBoundedDeadline(t *testing.T) {
	value := challenge(2)
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, func(cfg *Config) {
		cfg.ExchangeTimeout = 40 * time.Millisecond
	})
	publisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		// Correct request id, wrong challenge.
		foreign := successResult(t, request.GetRequestId(), "g1", challenge(99))
		if service.Complete(context.Background(), "h1", foreign) {
			t.Error("foreign challenge resolved the waiter")
		}
		// Correct request id, wrong grant.
		foreign = successResult(t, request.GetRequestId(), "g2", value)
		if service.Complete(context.Background(), "h1", foreign) {
			t.Error("foreign grant resolved the waiter")
		}
		// Correct tuple on the wrong Host channel.
		foreign = successResult(t, request.GetRequestId(), "g1", value)
		if service.Complete(context.Background(), "h2", foreign) {
			t.Error("foreign host resolved the waiter")
		}
	}
	_, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value})
	if !errors.Is(err, ErrTimeout) {
		t.Fatalf("err = %v, want timeout", err)
	}
	// A stale late reply cannot settle an exchange that already ended.
	if service.Complete(context.Background(), "h1", successResult(t, "stale", "g1", value)) {
		t.Fatal("stale reply resolved an ended exchange")
	}
}

func TestSubmitMapsHostRejectionToTheInaccessibleAnswer(t *testing.T) {
	value := challenge(3)
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
	publisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		service.Complete(context.Background(), "h1", &whalereinv1.HostResult{
			RequestId: request.GetRequestId(), HostId: "h1",
			Status: whalereinv1.OnlineStatus_rejected, RelayVersion: ws.RelayEpoch,
		})
	}
	_, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value})
	if !errors.Is(err, ErrInaccessible) {
		t.Fatalf("err = %v, want inaccessible", err)
	}
}

func TestSubmitReturnsPendingWhenTheHostIsOfflineOrPresenceIsUnreconciled(t *testing.T) {
	value := challenge(4)
	publisher := &fakePublisher{}
	offline := newTestService(t, fakePresence{known: true}, publisher, nil)
	if _, err := offline.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value}); !errors.Is(err, ErrHostOffline) {
		t.Fatalf("offline err = %v", err)
	}
	unreconciled := newTestService(t, fakePresence{}, publisher, nil)
	if _, err := unreconciled.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value}); !errors.Is(err, ErrHostUnavailable) {
		t.Fatalf("unreconciled err = %v, want pending", err)
	}
	if publisher.count() != 0 {
		t.Fatal("an unavailable Host received a publish")
	}
}

// A frame that never reached the Host must not consume its challenge: an
// offline Host and an unreconciled presence view refuse (or make pending) the
// exchange without publishing it. Retrying the same step once the Host is
// reachable must therefore be admitted instead of refused as a replay.
func TestSubmitDoesNotConsumeChallengeWhenTheFrameNeverReachedTheHost(t *testing.T) {
	for _, tc := range []struct {
		name   string
		known  bool
		online bool
		want   error
	}{
		{"offline host", true, false, ErrHostOffline},
		{"unreconciled presence", false, false, ErrHostUnavailable},
	} {
		t.Run(tc.name, func(t *testing.T) {
			value := challenge(9)
			publisher := &fakePublisher{}
			presence := &switchingPresence{known: tc.known, online: tc.online}
			service := newTestService(t, presence, publisher, nil)
			input := Input{
				DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1",
				GrantID: "g1", Challenge: value,
			}
			if _, err := service.Submit(context.Background(), input); !errors.Is(err, tc.want) {
				t.Fatalf("first submit = %v, want %v", err, tc.want)
			}
			if publisher.count() != 0 {
				t.Fatal("an unreachable Host received a publish")
			}
			presence.set(true, true)
			publisher.onPublish = func(message ws.ServerMessage) {
				request := decodeRequest(t, message)
				if !service.Complete(context.Background(), "h1", successResult(t, request.GetRequestId(), "g1", value)) {
					t.Error("exact tuple did not settle the waiter")
				}
			}
			if _, err := service.Submit(context.Background(), input); err != nil {
				t.Fatalf("retry once the Host is reachable = %v, want success", err)
			}
		})
	}
}

func TestSubmitRejectsAReusedChallenge(t *testing.T) {
	value := challenge(5)
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
	publisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		service.Complete(context.Background(), "h1", successResult(t, request.GetRequestId(), "g1", value))
	}
	if _, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value}); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value}); !errors.Is(err, ErrReplay) {
		t.Fatalf("second submission err = %v, want replay refusal", err)
	}
	if publisher.count() != 1 {
		t.Fatalf("published %d frames, want 1", publisher.count())
	}
	// The same challenge on a different Host is a distinct tuple.
	otherPublisher := &fakePublisher{}
	other := newTestService(t, fakePresence{online: true, known: true}, otherPublisher, nil)
	otherPublisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		reply := successResult(t, request.GetRequestId(), "g1", value)
		reply.HostId = "h2"
		other.Complete(context.Background(), "h2", reply)
	}
	if _, err := other.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h2", GrantID: "g1", Challenge: value}); err != nil {
		t.Fatalf("foreign host challenge err = %v", err)
	}
}

func TestSubmitBoundsPerHostAndPerCallerAdmission(t *testing.T) {
	value := challenge(6)
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, func(cfg *Config) {
		cfg.MaxInflightPerHost = 1
		cfg.MaxInflightPerCaller = 1
		cfg.ExchangeTimeout = 5 * time.Second
	})
	published := make(chan struct{}, 1)
	publisher.onPublish = func(ws.ServerMessage) { published <- struct{}{} }
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := service.Submit(ctx, Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value, Caller: "caller-1"})
		done <- err
	}()
	waitPublished(t, published)
	if _, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g2", Challenge: challenge(7), Caller: "caller-2"}); !errors.Is(err, ErrBusy) {
		t.Fatalf("per-host admission err = %v, want busy", err)
	}
	cancel()
	<-done
}

func TestSubmitRejectsMalformedFramesAndIdentifiers(t *testing.T) {
	publisher := &fakePublisher{}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
	cases := []struct {
		name  string
		input Input
	}{
		{"rejects a missing device id", Input{HostID: "h1", GrantID: "g1", Challenge: challenge(1), HandshakeFrame: testHelloFrame}},
		{"rejects a missing handshake frame", Input{HostID: "h1", GrantID: "g1", Challenge: challenge(1), DeviceID: "d1"}},
		{"rejects a missing grant id", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", Challenge: challenge(1)}},
		{"rejects a wildcard grant id", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g/+", Challenge: challenge(1)}},
		{"rejects a short challenge", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: []byte("short")}},
		{"rejects an oversized challenge", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: make([]byte, MaxChallengeBytes+1)}},
		{"rejects an invalid host id", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h/+", GrantID: "g1", Challenge: challenge(1)}},
		{"rejects a colon host id", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "team:mac", GrantID: "g1", Challenge: challenge(1)}},
		{"rejects a delimiter host id", Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h+1", GrantID: "g1", Challenge: challenge(1)}},
		{"rejects a delimiter device id", Input{DeviceID: "d+1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: challenge(1)}},
		{"rejects a pipe device id", Input{DeviceID: "d|1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: challenge(1)}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := service.Submit(context.Background(), tc.input); !errors.Is(err, ErrInvalid) {
				t.Fatalf("err = %v, want invalid", err)
			}
		})
	}
	if publisher.count() != 0 {
		t.Fatal("invalid frames were published")
	}
}

func TestSubmitRetainsReplayProtectionAfterAPublishFailure(t *testing.T) {
	publisher := &fakePublisher{err: ws.ErrUnavailable}
	service := newTestService(t, fakePresence{online: true, known: true}, publisher, nil)
	value := challenge(8)
	_, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value})
	if !errors.Is(err, ErrHostUnavailable) {
		t.Fatalf("err = %v, want unavailable", err)
	}
	// A transport failure does not establish whether the frame was delivered.
	publisher.mu.Lock()
	publisher.err = nil
	publisher.onPublish = func(message ws.ServerMessage) {
		request := decodeRequest(t, message)
		service.Complete(context.Background(), "h1",
			successResult(t, request.GetRequestId(), "g1", value))
	}
	publisher.mu.Unlock()
	if _, err := service.Submit(context.Background(), Input{DeviceID: "d1", HandshakeFrame: testHelloFrame, HostID: "h1", GrantID: "g1", Challenge: value}); !errors.Is(err, ErrReplay) {
		t.Fatalf("reused challenge after publish failure: %v", err)
	}
}
