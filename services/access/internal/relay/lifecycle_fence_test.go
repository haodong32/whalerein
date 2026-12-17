package relay

import (
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A Host may echo the connection that carried a durable command when it stages
// the result. Reserve and Finish tolerate that echo, but the durable command
// row is authoritative: the stored object must not carry the query-only
// connection_ref, otherwise Fetch classifies it as an unissued query result and
// refuses every download.
func TestAuditOverlayDurableCommandResultWithEchoedConnectionIsFetchable(t *testing.T) {
	service, authority, metadata, payloads := newTestService(t, true)
	grant := testGrant()
	grant.EnrollmentGeneration = 9
	metadata.grant = grant
	req := queryReserveRequest()
	req.ConnectionRef = "0123456789abcdef:7"
	metadata.command = store.Request{
		RequestID: req.RequestID, Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		HostID: req.HostID, DeviceID: req.DeviceID, ChannelID: req.ChannelID,
		DeviceSessionID: "command-login", ExpiresAt: time.UnixMilli(req.ExpiresAtUnixMs),
		Stamp: &store.GrantStamp{GrantGeneration: grant.GrantGeneration,
			RevocationGeneration:       grant.RevocationGeneration,
			DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
			EnrollmentGeneration:       grant.EnrollmentGeneration},
	}
	reservation, err := service.Reserve(context.Background(), req)
	if err != nil {
		t.Fatalf("reserve durable command result: %v", err)
	}
	input := payloads.reserved[0]
	if input.ConnectionRef != "" {
		t.Fatalf("durable command result stored echoed connection_ref %q", input.ConnectionRef)
	}
	if input.AppSession != "command-login" {
		t.Fatalf("durable command login session = %q", input.AppSession)
	}
	if input.EnrollmentGeneration == nil || *input.EnrollmentGeneration != 9 {
		t.Fatalf("durable command enrollment generation = %v, want 9", input.EnrollmentGeneration)
	}

	reserved := testObject()
	reserved.ObjectID = reservation.ObjectID
	reserved.HostID = input.HostID
	reserved.DeviceID = input.DeviceID
	reserved.ChannelID = input.ChannelID
	reserved.AppSession = input.AppSession
	reserved.RequestID = input.RequestID
	reserved.MessageID = ""
	reserved.ConnectionRef = input.ConnectionRef
	reserved.EnrollmentGeneration = input.EnrollmentGeneration
	reserved.State = store.PayloadReserved
	reserved.Length = 4
	reserved.Digest = req.SHA256
	reserved.ExpiresAt = time.UnixMilli(req.ExpiresAtUnixMs)
	reserved.IssuedAt = nil
	metadata.objects[reserved.ObjectID] = reserved
	payloads.object = payload.Object{ObjectID: reserved.ObjectID, OwnerID: "owner-1",
		HostID: reserved.HostID, DeviceID: reserved.DeviceID, AppSession: reserved.AppSession,
		ChannelID: reserved.ChannelID, RequestID: reserved.RequestID, Purpose: reserved.Purpose,
		Length: reserved.Length, Digest: reserved.Digest, ExpiresAt: reserved.ExpiresAt}

	if _, err := service.Finish(context.Background(), FinishRequest{
		ObjectRequest: ObjectRequest{
			ObjectID: reserved.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
		},
		CiphertextBytes: 4,
		SHA256:          req.SHA256,
	}); err != nil {
		t.Fatalf("finish durable command result: %v", err)
	}

	ready := reserved
	ready.State = store.PayloadReady
	metadata.objects[ready.ObjectID] = ready
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "command-login"}
	result, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: ready.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if err != nil {
		t.Fatalf("fetch durable command result = %v, want success", err)
	}
	if result.Body == nil {
		t.Fatal("durable command result fetch returned no body")
	}
	_ = result.Body.Close()
}

// A query-scoped result still binds the admitted connection and remains
// unreleasable until its reply is issued.
func TestQueryResultReservationKeepsConnectionRefAndIssuanceFence(t *testing.T) {
	service, _, metadata, payloads := newTestService(t, true)
	grant := testGrant()
	grant.EnrollmentGeneration = 1
	metadata.grant = grant
	scopes := &fakeQueryScopes{sessionID: "login-session"}
	service.SetQueryScopes(scopes)
	req := queryReserveRequest()
	req.EnrollmentGeneration = 1
	reservation, err := service.Reserve(context.Background(), req)
	if err != nil {
		t.Fatalf("reserve query result: %v", err)
	}
	input := payloads.reserved[0]
	if input.ConnectionRef != req.ConnectionRef || input.AppSession != "login-session" {
		t.Fatalf("query reservation lost its connection binding: %+v", input)
	}
	if input.EnrollmentGeneration == nil || *input.EnrollmentGeneration != 1 {
		t.Fatalf("query enrollment generation = %v, want 1", input.EnrollmentGeneration)
	}

	object := testObject()
	object.ObjectID = reservation.ObjectID
	object.HostID = input.HostID
	object.DeviceID = input.DeviceID
	object.ChannelID = input.ChannelID
	object.AppSession = input.AppSession
	object.RequestID = input.RequestID
	object.MessageID = ""
	object.ConnectionRef = input.ConnectionRef
	object.EnrollmentGeneration = input.EnrollmentGeneration
	object.State = store.PayloadReady
	object.Length = 4
	object.Digest = req.SHA256
	object.ExpiresAt = time.UnixMilli(req.ExpiresAtUnixMs)
	object.IssuedAt = nil
	metadata.objects[object.ObjectID] = object
	if _, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("unissued query result fetch = %v, want ErrForbidden", err)
	}
	issued := testNow.Add(-time.Second)
	object.IssuedAt = &issued
	metadata.objects[object.ObjectID] = object
	if _, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	}); err != nil {
		t.Fatalf("issued query result fetch = %v", err)
	}
}

func TestAttachmentAndEventReservationsBindEnrollmentGeneration(t *testing.T) {
	for _, tc := range []struct {
		name    string
		purpose whalereinv1.PayloadPurpose
		partID  string
	}{
		{name: "attachment", purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART, partID: "part-1"},
		{name: "event", purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT},
	} {
		t.Run(tc.name, func(t *testing.T) {
			service, _, metadata, payloads := newTestService(t, true)
			grant := testGrant()
			grant.EnrollmentGeneration = 11
			metadata.grant = grant
			req := validReserveRequest()
			req.Purpose = tc.purpose
			req.PartID = tc.partID
			req.RequestID = ""
			if _, err := service.Reserve(context.Background(), req); err != nil {
				t.Fatalf("reserve %s: %v", tc.name, err)
			}
			input := payloads.reserved[0]
			if input.EnrollmentGeneration == nil || *input.EnrollmentGeneration != 11 {
				t.Fatalf("%s enrollment generation = %v, want 11", tc.name, input.EnrollmentGeneration)
			}
		})
	}
}

// The WebSocket staging adapter uses the same rule: a request/result object
// freezes the request row's enrollment generation and an event uses the live
// admission grant's generation.
func TestStagerReservationsBindEnrollmentGeneration(t *testing.T) {
	service, state, payloads := stagerFixture(t)
	state.request.Stamp.EnrollmentGeneration = 5
	state.grant.EnrollmentGeneration = 5
	if _, err := service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT, Ciphertext: []byte("sealed"),
	}); err != nil {
		t.Fatalf("stage result: %v", err)
	}
	if input := payloads.inputs[0]; input.EnrollmentGeneration == nil || *input.EnrollmentGeneration != 5 {
		t.Fatalf("staged result enrollment generation = %v, want 5", input.EnrollmentGeneration)
	}

	state.grant.EnrollmentGeneration = 6
	if _, err := service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", MessageID: "event-1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT, Ciphertext: []byte("event"),
	}); err != nil {
		t.Fatalf("stage event: %v", err)
	}
	if input := payloads.inputs[1]; input.EnrollmentGeneration == nil || *input.EnrollmentGeneration != 6 {
		t.Fatalf("staged event enrollment generation = %v, want 6", input.EnrollmentGeneration)
	}
}

func TestCheckPayloadRejectsSupersededEnrollment(t *testing.T) {
	service, state, _ := stagerFixture(t)
	ciphertext := []byte("sealed result")
	digest := sha256.Sum256(ciphertext)
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "node-1",
		CiphertextBytes: uint64(len(ciphertext)), Sha256: digest[:],
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	grantGeneration, revocation, deviceRevocation := int64(7), int64(3), int64(2)
	oldEnrollment := int64(5)
	state.object = store.PayloadObject{
		ObjectID: reference.ObjectId, OwnerID: "node-1", HostID: "h1", DeviceID: "d1",
		AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
		State:   store.PayloadReady, Length: int64(len(ciphertext)), Digest: digest[:],
		ExpiresAt:       time.UnixMilli(1_700_000_100_000),
		GrantGeneration: &grantGeneration, RevocationGeneration: &revocation,
		DeviceRevocationGeneration: &deviceRevocation, EnrollmentGeneration: &oldEnrollment,
	}
	state.grant.EnrollmentGeneration = 9
	scope := store.PayloadCheckScope{
		HostID: "h1", DeviceID: "d1", AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("CheckPayload superseded enrollment = %v, want ErrForbidden", err)
	}
}

// A legacy NULL enrollment generation matches only the standalone generation 0
// or the initial managed enrollment 1; a later superseded generation fences it.
func TestLegacyNullEnrollmentFailsClosedAfterReenrollment(t *testing.T) {
	service, _, metadata, _ := newTestService(t, true)
	metadata.grant = testGrant()
	metadata.grant.EnrollmentGeneration = 1
	if err := service.checkGrant(context.Background(), testObject()); err != nil {
		t.Fatalf("legacy initial enrollment checkGrant = %v, want nil", err)
	}
	metadata.grant.EnrollmentGeneration = 2
	if err := service.checkGrant(context.Background(), testObject()); !errors.Is(err, ErrForbidden) {
		t.Fatalf("legacy NULL enrollment after re-enrollment = %v, want ErrForbidden", err)
	}
}
