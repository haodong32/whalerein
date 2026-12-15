package query

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

func TestNewRejectsMissingDependenciesAndAppliesDefaults(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("missing dependencies accepted")
	}
	service, err := New(Dependencies{
		Store:       &fakeStore{grants: map[string]store.AdmissionGrant{}},
		Connections: newFakeConnections(),
		Publisher:   &fakePublisher{},
	})
	if err != nil {
		t.Fatal(err)
	}
	if service.config.MaxWaiters == 0 || service.config.MaxWaitersPerConnection == 0 ||
		service.config.MaxTTL == 0 || service.config.Now().IsZero() {
		t.Fatal("defaults were not applied")
	}
}

func TestQueryAdmissionRejectsMalformedEnvelopes(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*whalereinv1.HostRequest, *ws.ServerMessage)
		want   error
	}{
		{
			name: "invalid channel",
			mutate: func(_ *whalereinv1.HostRequest, message *ws.ServerMessage) {
				message.Channel = "invalid/channel"
			},
			want: ErrInvalidChannel,
		},
		{
			name: "unparseable payload",
			mutate: func(_ *whalereinv1.HostRequest, message *ws.ServerMessage) {
				message.Body = []byte{0xff, 0xff}
			},
			want: ErrInvalidChannel,
		},
		{
			name: "wrong protocol version",
			mutate: func(request *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				request.ProtocolVersion = 2
			},
			want: ErrProtocol,
		},
		{
			name: "missing request id",
			mutate: func(request *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				request.RequestId = ""
			},
			want: ErrInvalidBody,
		},
		{
			name: "handshake with a command id",
			mutate: func(request *whalereinv1.HostRequest, message *ws.ServerMessage) {
				request.Kind = whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE
				request.CommandId = "command-1"
				message.Correlation = request.RequestId
			},
			want: ErrInvalidBody,
		},
		{
			name: "handshake with a reference",
			mutate: func(request *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				request.Kind = whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE
				request.BodyReference = &whalereinv1.PayloadReference{ObjectId: "0123456789abcdef0123456789abcdef"}
			},
			want: ErrInvalidBody,
		},
		{
			name: "query with no body",
			mutate: func(request *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				request.Body = nil
			},
			want: ErrInvalidBody,
		},
		{
			name: "zero message deadline",
			mutate: func(_ *whalereinv1.HostRequest, message *ws.ServerMessage) {
				message.Deadline = time.Time{}
			},
			want: ErrMessageExpiry,
		},
		{
			name: "deadline beyond the configured maximum",
			mutate: func(request *whalereinv1.HostRequest, _ *ws.ServerMessage) {
				request.ExpiresAtUnixMs = time.UnixMilli(1_800_000_000_000).Add(time.Hour).UnixMilli()
			},
			want: ErrExpired,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t)
			if err := h.service.Admit(context.Background(), h.queryMessage(t, tc.mutate)); !errors.Is(err, tc.want) {
				t.Fatalf("admit error = %v, want %v", err, tc.want)
			}
		})
	}
}

func TestQueryAdmissionPropagatesStoreFailure(t *testing.T) {
	h := newHarness(t)
	delete(h.store.grants, testHost+"\x00"+testDevice)
	if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); !errors.Is(err, ErrGrant) {
		t.Fatalf("missing grant = %v", err)
	}
}

func TestQueryCompleteIgnoresMalformedAndForeignResults(t *testing.T) {
	h := newHarness(t)
	if h.service.Complete(context.Background(), testHost, ws.ServerMessage{Body: []byte{0xff}}) {
		t.Fatal("malformed result was consumed")
	}
	if h.service.Complete(context.Background(), testHost, ws.ServerMessage{Body: mustMarshal(t, &whalereinv1.HostResult{RelayVersion: ws.RelayEpoch})}) {
		t.Fatal("result without a request id was consumed")
	}
	if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); err != nil {
		t.Fatal(err)
	}
	foreign := &whalereinv1.HostResult{
		RequestId: "request-1", HostId: testHost, DeviceId: "d2", RelayVersion: ws.RelayEpoch,
	}
	if h.service.Complete(context.Background(), testHost, ws.ServerMessage{Body: mustMarshal(t, foreign)}) {
		t.Fatal("foreign device result was consumed")
	}
	if _, ok := h.service.waiterFor(testHost, testDevice, "request-1"); !ok {
		t.Fatal("foreign result removed the waiter")
	}
	// A result that omits device_id still resolves the single waiter.
	anonymous := &whalereinv1.HostResult{
		RequestId: "request-1", HostId: testHost, RelayVersion: ws.RelayEpoch,
	}
	if !h.service.Complete(context.Background(), testHost, ws.ServerMessage{Body: mustMarshal(t, anonymous)}) {
		t.Fatal("anonymous result was not consumed")
	}
	if len(h.publisher.snapshot()) != 2 {
		t.Fatal("anonymous result did not publish a reply")
	}
}

func TestQueryResultWithoutDeviceRequiresAUniqueWaiter(t *testing.T) {
	h := newHarness(t)
	for _, deviceID := range []string{"device-a", "device-b"} {
		key := waiterKey{testHost, deviceID, "shared-request"}
		h.service.waiters[key] = &waiter{waiterKey: key}
	}
	result := &whalereinv1.HostResult{RequestId: "shared-request"}
	if w, matched := h.service.takeResultWaiter(testHost, result, ws.ServerMessage{}); w != nil || matched || h.service.waiterCount() != 2 {
		t.Fatal("ambiguous reply consumed a waiter")
	}
	result.DeviceId = "device-b"
	if w, matched := h.service.takeResultWaiter(testHost, result, ws.ServerMessage{}); w == nil || !matched || w.DeviceID != "device-b" {
		t.Fatal("addressed reply did not resolve its waiter")
	}
	result.DeviceId = ""
	if w, matched := h.service.takeResultWaiter(testHost, result, ws.ServerMessage{}); w == nil || !matched || w.DeviceID != "device-a" {
		t.Fatal("anonymous reply did not resolve the remaining waiter")
	}
}

func TestQueryCompleteDropsAChangedGrant(t *testing.T) {
	h := newHarness(t)
	if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); err != nil {
		t.Fatal(err)
	}
	grant := h.store.grants[testHost+"\x00"+testDevice]
	grant.RevocationGeneration++
	h.store.grants[testHost+"\x00"+testDevice] = grant
	result := &whalereinv1.HostResult{
		RequestId: "request-1", HostId: testHost, DeviceId: testDevice,
		Status: whalereinv1.OnlineStatus_succeeded, RelayVersion: ws.RelayEpoch,
	}
	if !h.service.Complete(context.Background(), testHost, ws.ServerMessage{Body: mustMarshal(t, result)}) {
		t.Fatal("changed-grant result was not consumed")
	}
	if len(h.publisher.snapshot()) != 1 {
		t.Fatal("changed-grant result was published")
	}
}

func TestQueryIssueReferenceRejectsMalformedObjects(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*harness, *store.PayloadObject)
		object *store.PayloadObject
	}{
		{name: "missing object", object: nil},
		{name: "missing grant fence", mutate: func(_ *harness, object *store.PayloadObject) {
			object.GrantGeneration = nil
		}},
		{name: "missing enrollment", mutate: func(_ *harness, object *store.PayloadObject) {
			object.EnrollmentGeneration = nil
		}},
		{name: "missing connection", mutate: func(_ *harness, object *store.PayloadObject) {
			object.ConnectionRef = ""
		}},
		{name: "wrong purpose", mutate: func(_ *harness, object *store.PayloadObject) {
			object.Purpose = whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT)]
		}},
		{name: "issue refused", mutate: func(h *harness, _ *store.PayloadObject) {
			h.store.issueOK = false
		}},
		{name: "issue failed", mutate: func(h *harness, _ *store.PayloadObject) {
			h.store.issueErr = errors.New("db down")
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := newHarness(t)
			objectID := "0123456789abcdef0123456789abcdef"
			enrollment := int64(3)
			grant, revocation, deviceRevocation := int64(7), int64(2), int64(1)
			object := store.PayloadObject{
				ObjectID: objectID, HostID: testHost, DeviceID: testDevice,
				ChannelID: "channel-1", RequestID: "request-1",
				Purpose: whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
				State:   store.PayloadReady, ExpiresAt: h.now.Add(20 * time.Second),
				GrantGeneration: &grant, RevocationGeneration: &revocation,
				DeviceRevocationGeneration: &deviceRevocation,
				EnrollmentGeneration:       &enrollment, ConnectionRef: testRef.String(),
			}
			h.store.issueOK = true
			if tc.mutate != nil {
				tc.mutate(h, &object)
			}
			if tc.object != nil {
				object = *tc.object
			} else if tc.name == "missing object" {
				object = store.PayloadObject{}
			}
			if object.ObjectID != "" {
				h.store.objects[objectID] = object
			}
			if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); err != nil {
				t.Fatal(err)
			}
			result := &whalereinv1.HostResult{
				RequestId: "request-1", HostId: testHost, DeviceId: testDevice,
				Status: whalereinv1.OnlineStatus_succeeded, RelayVersion: ws.RelayEpoch,
				ResultReference: &whalereinv1.PayloadReference{
					ObjectId: objectID,
					Purpose:  whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
				},
			}
			if !h.service.Complete(context.Background(), testHost, ws.ServerMessage{
				Channel: ws.HostResultChannel(testHost), Body: mustMarshal(t, result),
			}) {
				t.Fatal("reference result was not consumed")
			}
			if len(h.store.issued) != 0 || len(h.publisher.snapshot()) != 1 {
				t.Fatal("malformed reference was issued or published")
			}
		})
	}
}

func TestQueryAuthorizeObjectReserveRejectsChangedAuthority(t *testing.T) {
	h := newHarness(t)
	if err := h.service.Admit(context.Background(), h.queryMessage(t, nil)); err != nil {
		t.Fatal(err)
	}
	deadline := h.now.Add(20 * time.Second).UnixMilli()
	if _, err := h.service.AuthorizeObjectReserve(context.Background(), testHost, testDevice, "channel-2", "request-1", testRef.String(), 3, deadline); !errors.Is(err, ErrScope) {
		t.Fatalf("foreign channel = %v", err)
	}
	if _, err := h.service.AuthorizeObjectReserve(context.Background(), testHost, testDevice, "channel-1", "request-1", testRef.String(), 3, h.now.Add(time.Hour).UnixMilli()); !errors.Is(err, ErrExpired) {
		t.Fatalf("object beyond the waiter deadline = %v", err)
	}
	grant := h.store.grants[testHost+"\x00"+testDevice]
	grant.GrantGeneration++
	h.store.grants[testHost+"\x00"+testDevice] = grant
	if _, err := h.service.AuthorizeObjectReserve(context.Background(), testHost, testDevice, "channel-1", "request-1", testRef.String(), 3, deadline); !errors.Is(err, ErrGrant) {
		t.Fatalf("changed grant = %v", err)
	}
}

func TestQueryEffectiveDeadlineCapsAndRejectsElapsed(t *testing.T) {
	now := time.UnixMilli(1_800_000_000_000)
	if value := effectiveDeadline(now.Add(2*time.Second), now, time.Time{}); !value.Equal(now.Add(2 * time.Second)) {
		t.Fatalf("deadline = %v", value)
	}
	if value := effectiveDeadline(now.Add(time.Minute), now, now.Add(time.Second)); !value.Equal(now.Add(time.Second)) {
		t.Fatalf("capped deadline = %v", value)
	}
	if value := effectiveDeadline(now.Add(time.Minute), now, now); !value.IsZero() {
		t.Fatalf("elapsed upstream = %v", value)
	}
	if value := effectiveDeadline(now, now, time.Time{}); !value.IsZero() {
		t.Fatalf("elapsed deadline = %v", value)
	}
}
