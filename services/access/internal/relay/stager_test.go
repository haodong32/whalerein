package relay

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"io"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

type stagerStore struct {
	request store.Request
	grant   store.AdmissionGrant
	object  store.PayloadObject
	stale   []store.PayloadObject
	err     error
}

func (s *stagerStore) GetRequest(context.Context, string) (store.Request, error) {
	return s.request, s.err
}
func (s *stagerStore) AdmissionGrantFor(context.Context, string, string) (store.AdmissionGrant, error) {
	return s.grant, s.err
}
func (s *stagerStore) GetPayload(context.Context, string) (store.PayloadObject, error) {
	return s.object, s.err
}
func (s *stagerStore) StalePayloadScopes(context.Context, int) ([]store.PayloadObject, error) {
	return s.stale, s.err
}

type stagerPayloads struct {
	reserveErr error
	writeErr   error
	finishErr  error
	cancelErr  error
	inputs     []payload.ReserveInput
	written    []byte
	cancelled  []payload.Ref
}

func (p *stagerPayloads) Reserve(_ context.Context, input payload.ReserveInput) (payload.Object, error) {
	p.inputs = append(p.inputs, input)
	// The real payload service admits exactly one parent identity
	// (payload.validateReserve); encode that contract here so a stager that
	// supplies two parents cannot pass through this seam.
	if count := boolInt(input.RequestID != "") + boolInt(input.MessageID != "") + boolInt(input.EventID != ""); count != 1 {
		return payload.Object{}, payload.ErrInvalid
	}
	if p.reserveErr != nil {
		return payload.Object{}, p.reserveErr
	}
	return payload.Object{
		ObjectID: "0123456789abcdef0123456789abcdef", OwnerID: "node-1",
		HostID: input.HostID, DeviceID: input.DeviceID, AppSession: input.AppSession,
		ChannelID: input.ChannelID, RequestID: input.RequestID,
		Purpose: input.Purpose, Length: input.Length, Reserved: input.Length,
		Digest: input.Digest, ExpiresAt: time.UnixMilli(1_700_000_100_000),
	}, nil
}

func (p *stagerPayloads) Write(_ context.Context, _ payload.Ref, body io.Reader) error {
	data, _ := io.ReadAll(body)
	p.written = data
	return p.writeErr
}

func (p *stagerPayloads) Finish(_ context.Context, _ payload.Ref) (payload.Object, error) {
	if p.finishErr != nil {
		return payload.Object{}, p.finishErr
	}
	input := p.inputs[len(p.inputs)-1]
	return payload.Object{
		ObjectID: "0123456789abcdef0123456789abcdef", OwnerID: "node-1",
		Length: input.Length, Digest: input.Digest, ExpiresAt: time.UnixMilli(1_700_000_100_000),
	}, nil
}

func (p *stagerPayloads) Cancel(_ context.Context, ref payload.Ref) error {
	p.cancelled = append(p.cancelled, ref)
	return p.cancelErr
}

// Stat satisfies the local Payloads seam used by the shared backend adapter;
// staging never verifies an object.
func (p *stagerPayloads) Stat(context.Context, payload.Ref) (payload.StatResult, error) {
	return payload.StatResult{}, nil
}

// Open satisfies the local Payloads seam used by the shared backend adapter;
// staging never reads an object.
func (p *stagerPayloads) Open(context.Context, payload.Ref) (io.ReadCloser, payload.Object, error) {
	return io.NopCloser(strings.NewReader("body")), payload.Object{}, nil
}

func boolInt(value bool) int {
	if value {
		return 1
	}
	return 0
}

func stagerFixture(t *testing.T) (*Stager, *stagerStore, *stagerPayloads) {
	t.Helper()
	request := store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1", DeviceSessionID: "s1",
		ChannelID: "c1", ExpiresAt: time.UnixMilli(1_700_000_200_000),
		Stamp: &store.GrantStamp{GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2},
	}
	state := &stagerStore{request: request, grant: store.AdmissionGrant{
		HostID: "h1", DeviceID: "d1", Active: true,
		GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
	}}
	payloads := &stagerPayloads{}
	service, err := NewStagerWithBackend(state, NewAccessHTTPBackend(payloads), StagerConfig{
		Enabled: true, NodeID: "node-1", Retention: time.Hour,
	})
	if err != nil {
		t.Fatal(err)
	}
	service.now = func() time.Time { return time.UnixMilli(1_700_000_000_000) }
	return service, state, payloads
}

func TestStagerStagesRequestWithDurableScope(t *testing.T) {
	service, _, payloads := stagerFixture(t)
	ciphertext := []byte("sealed command")
	reference, err := service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", RequestID: "r1", MessageID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST, Ciphertext: ciphertext,
	})
	if err != nil {
		t.Fatal(err)
	}
	if reference.GetOwnerNodeId() != "node-1" || reference.GetCiphertextBytes() != uint64(len(ciphertext)) {
		t.Fatalf("reference = %+v", reference)
	}
	digest := sha256.Sum256(ciphertext)
	if !bytes.Equal(reference.GetSha256(), digest[:]) {
		t.Fatal("reference digest mismatch")
	}
	if len(payloads.inputs) != 1 {
		t.Fatal("reserve not called")
	}
	input := payloads.inputs[0]
	// One parent identity only: the real payload service rejects a reservation
	// that names both a request and a message (payload.validateReserve).
	if input.MessageID != "" {
		t.Fatalf("request staging carried a second parent identity: %+v", input)
	}
	if input.AppSession != "s1" || input.RequestID != "r1" || input.ChannelID != "c1" ||
		input.GrantGeneration == nil || *input.GrantGeneration != 7 || !input.ParentDeadline.Equal(storeRequestDeadline()) {
		t.Fatalf("staged scope = %+v", input)
	}
	if !bytes.Equal(payloads.written, ciphertext) {
		t.Fatal("written ciphertext changed")
	}
}

func storeRequestDeadline() time.Time { return time.UnixMilli(1_700_000_200_000) }

func TestStagerFailsExplicitlyWhenDisabledOrRefused(t *testing.T) {
	disabled, _ := NewStagerWithBackend(nil, nil, StagerConfig{})
	if _, err := disabled.Stage(context.Background(), StageRequest{Ciphertext: []byte("x")}); !errors.Is(err, ErrStagingUnavailable) {
		t.Fatalf("disabled = %v", err)
	}
	service, _, payloads := stagerFixture(t)
	payloads.reserveErr = payload.ErrTooLarge
	_, err := service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST, Ciphertext: []byte("x"),
	})
	if !errors.Is(err, ws.ErrMessageBudget) {
		t.Fatalf("refused = %v", err)
	}
	payloads.reserveErr = nil
	payloads.writeErr = errors.New("disk full")
	_, err = service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT, Ciphertext: []byte("x"),
	})
	if err == nil || !errors.Is(err, ws.ErrPeerTransportUnsupported) {
		t.Fatalf("write failure = %v", err)
	}
	if len(payloads.cancelled) != 1 {
		t.Fatal("failed staging was not cancelled")
	}
}

func TestStagerCheckPayloadBindsScopeAndGrantRevision(t *testing.T) {
	service, state, _ := stagerFixture(t)
	ciphertext := []byte("sealed result")
	digest := sha256.Sum256(ciphertext)
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "node-1",
		CiphertextBytes: uint64(len(ciphertext)), Sha256: digest[:],
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	grant, revocation, deviceRevocation := int64(7), int64(3), int64(2)
	state.object = store.PayloadObject{
		ObjectID: reference.ObjectId, OwnerID: "node-1", HostID: "h1", DeviceID: "d1",
		AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
		State:   store.PayloadReady, Length: int64(len(ciphertext)), Digest: digest[:],
		ExpiresAt:       time.UnixMilli(1_700_000_100_000),
		GrantGeneration: &grant, RevocationGeneration: &revocation, DeviceRevocationGeneration: &deviceRevocation,
	}
	scope := store.PayloadCheckScope{
		HostID: "h1", DeviceID: "d1", AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	if err := service.CheckPayload(context.Background(), reference, scope); err != nil {
		t.Fatalf("valid reference = %v", err)
	}
	scope.ChannelID = "other"
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("foreign channel = %v", err)
	}
	scope.ChannelID = "c1"
	state.grant.RevocationGeneration = 4
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("re-granted reference = %v", err)
	}
}

func TestStagerCheckPayloadRequiresTheParentRequestForAResult(t *testing.T) {
	service, state, _ := stagerFixture(t)
	ciphertext := []byte("sealed result")
	digest := sha256.Sum256(ciphertext)
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "node-1",
		CiphertextBytes: uint64(len(ciphertext)), Sha256: digest[:],
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	grant, revocation, deviceRevocation := int64(7), int64(3), int64(2)
	ready := store.PayloadObject{
		ObjectID: reference.ObjectId, OwnerID: "node-1", HostID: "h1", DeviceID: "d1",
		AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
		State:   store.PayloadReady, Length: int64(len(ciphertext)), Digest: digest[:],
		ExpiresAt:       time.UnixMilli(1_700_000_100_000),
		GrantGeneration: &grant, RevocationGeneration: &revocation, DeviceRevocationGeneration: &deviceRevocation,
	}
	scope := store.PayloadCheckScope{
		HostID: "h1", DeviceID: "d1", AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}

	state.object = ready
	if err := service.CheckPayload(context.Background(), reference, scope); err != nil {
		t.Fatalf("parent-bound result reference = %v", err)
	}

	// A result can be reserved without a parent request id. It must not then
	// satisfy a request-scoped result reference check.
	unparented := ready
	unparented.RequestID = ""
	state.object = unparented
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("unparented result object accepted as a result reference: err = %v", err)
	}

	foreign := ready
	foreign.RequestID = "other-request"
	state.object = foreign
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("foreign result object accepted as a result reference: err = %v", err)
	}
}

// A reference is only a lifecycle question for a caller whose identity, digest
// and parent scope already match the stored object. payload.Check and the relay
// object routes establish that binding before reporting expiry or not-ready,
// and WIRE classifies foreign scope as 403 forbidden while a fixed expiry is
// 410. CheckPayload must not reveal a foreign object's state or turn a foreign
// still-uploading object into a retryable not-ready result.
func TestStagerCheckPayloadRejectsForeignScopeBeforeLifecycle(t *testing.T) {
	service, state, _ := stagerFixture(t)
	ciphertext := []byte("sealed result")
	digest := sha256.Sum256(ciphertext)
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "node-1",
		CiphertextBytes: uint64(len(ciphertext)), Sha256: digest[:],
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	grant, revocation, deviceRevocation := int64(7), int64(3), int64(2)
	ready := store.PayloadObject{
		ObjectID: reference.ObjectId, OwnerID: "node-1", HostID: "h1", DeviceID: "d1",
		AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
		State:   store.PayloadReady, Length: int64(len(ciphertext)), Digest: digest[:],
		ExpiresAt:       time.UnixMilli(1_700_000_100_000),
		GrantGeneration: &grant, RevocationGeneration: &revocation, DeviceRevocationGeneration: &deviceRevocation,
	}
	scope := store.PayloadCheckScope{
		HostID: "h1", DeviceID: "d1", AppSession: "s1", ChannelID: "c1", RequestID: "r1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	expired := ready
	expired.ExpiresAt = time.UnixMilli(1_699_999_999_000)
	stillUploading := ready
	stillUploading.State = store.PayloadReserved
	cases := []struct {
		name   string
		object store.PayloadObject
		scope  func(*store.PayloadCheckScope)
	}{
		{"foreign host on expired object", expired, func(s *store.PayloadCheckScope) { s.HostID = "other-host" }},
		{"foreign device on still-uploading object", stillUploading, func(s *store.PayloadCheckScope) { s.DeviceID = "other-device" }},
		{"foreign request parent on expired object", expired, func(s *store.PayloadCheckScope) { s.RequestID = "other-request" }},
		{"mismatched channel on expired object", expired, func(s *store.PayloadCheckScope) { s.ChannelID = "other" }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			state.object = tc.object
			checkScope := scope
			tc.scope(&checkScope)
			if err := service.CheckPayload(context.Background(), reference, checkScope); !errors.Is(err, payload.ErrForbidden) {
				t.Fatalf("CheckPayload = %v, want ErrForbidden", err)
			}
		})
	}
}

func TestStagerSweepCancelsRevokedScopes(t *testing.T) {
	service, state, payloads := stagerFixture(t)
	state.stale = []store.PayloadObject{{
		ObjectID: "0123456789abcdef0123456789abcdef", HostID: "h1", DeviceID: "d1",
		AppSession: "s1", ChannelID: "c1", Purpose: "PAYLOAD_PURPOSE_RESULT",
	}}
	cancelled, err := service.SweepRevoked(context.Background())
	if err != nil || cancelled != 1 {
		t.Fatalf("sweep = %d err=%v", cancelled, err)
	}
	if len(payloads.cancelled) != 1 || payloads.cancelled[0].AppSession != "s1" {
		t.Fatal("revoked scope was not cancelled with its exact session")
	}
}

func requestStage(requestID string) StageRequest {
	return StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", RequestID: requestID,
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST, Ciphertext: []byte("sealed"),
	}
}

func TestStagerStageRejectsIncompleteScopes(t *testing.T) {
	cases := []struct {
		name    string
		mutate  func(*Stager, *stagerStore, *stagerPayloads, *StageRequest)
		want    error
		minimal bool
	}{
		{"empty ciphertext", func(_ *Stager, _ *stagerStore, _ *stagerPayloads, r *StageRequest) {
			r.Ciphertext = nil
		}, ErrStagingFailed, false},
		{"missing request identity", func(_ *Stager, _ *stagerStore, _ *stagerPayloads, r *StageRequest) {
			r.RequestID = ""
		}, ErrStagingFailed, false},
		{"request lookup failure", func(_ *Stager, s *stagerStore, _ *stagerPayloads, _ *StageRequest) {
			s.err = errors.New("db down")
		}, ws.ErrPeerTransportUnsupported, false},
		{"request host mismatch", func(_ *Stager, s *stagerStore, _ *stagerPayloads, _ *StageRequest) {
			s.request.HostID = "other"
		}, ErrStagingFailed, false},
		{"missing grant stamp", func(_ *Stager, s *stagerStore, _ *stagerPayloads, _ *StageRequest) {
			s.request.Stamp = nil
		}, ErrStagingFailed, false},
		{"channel mismatch", func(_ *Stager, s *stagerStore, _ *stagerPayloads, r *StageRequest) {
			r.ChannelID = "other"
		}, ErrStagingFailed, false},
		{"unsupported purpose", func(_ *Stager, _ *stagerStore, _ *stagerPayloads, r *StageRequest) {
			r.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART
		}, ErrStagingFailed, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			service, state, payloads := stagerFixture(t)
			request := requestStage("r1")
			tc.mutate(service, state, payloads, &request)
			if _, err := service.Stage(context.Background(), request); !errors.Is(err, tc.want) {
				t.Fatalf("err = %v, want %v", err, tc.want)
			}
		})
	}
}

func TestStagerStagesEventUnderCurrentGrant(t *testing.T) {
	service, _, payloads := stagerFixture(t)
	reference, err := service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", MessageID: "event-1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT, Ciphertext: []byte("event"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if reference.GetPurpose() != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT {
		t.Fatalf("reference = %+v", reference)
	}
	if len(payloads.inputs) != 1 || payloads.inputs[0].MessageID != "event-1" || payloads.inputs[0].RequestID != "" {
		t.Fatalf("event scope = %+v", payloads.inputs)
	}
}

func TestStagerStageEventRejectsIncompleteScopeAndInactiveGrant(t *testing.T) {
	service, state, _ := stagerFixture(t)
	base := StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", MessageID: "event-1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT, Ciphertext: []byte("event"),
	}
	missing := base
	missing.MessageID = ""
	if _, err := service.Stage(context.Background(), missing); !errors.Is(err, ErrStagingFailed) {
		t.Fatalf("incomplete event = %v", err)
	}
	state.grant.Active = false
	if _, err := service.Stage(context.Background(), base); !errors.Is(err, ws.ErrPeerTransportUnsupported) {
		t.Fatalf("inactive grant = %v", err)
	}
}

func TestStagerFinishFailureCancelsAndStaysExplicit(t *testing.T) {
	service, _, payloads := stagerFixture(t)
	payloads.finishErr = errors.New("rename failed")
	if _, err := service.Stage(context.Background(), requestStage("r1")); !errors.Is(err, ws.ErrPeerTransportUnsupported) {
		t.Fatalf("finish failure = %v", err)
	}
	if len(payloads.cancelled) != 1 {
		t.Fatal("failed finish was not cancelled")
	}
}

func TestStagerCheckRejectsInvalidReferencesAndExpiredObjects(t *testing.T) {
	service, state, _ := stagerFixture(t)
	scope := store.PayloadCheckScope{Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT}
	if err := service.CheckPayload(context.Background(), nil, scope); !errors.Is(err, payload.ErrInvalid) {
		t.Fatalf("nil reference = %v", err)
	}
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "other",
		CiphertextBytes: 1, Sha256: make([]byte, 32),
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("foreign owner = %v", err)
	}
	reference.OwnerNodeId = "node-1"
	state.object = store.PayloadObject{
		State: store.PayloadReserved, ExpiresAt: time.UnixMilli(1_700_000_100_000),
		Length: 1, Digest: make([]byte, 32), Purpose: "PAYLOAD_PURPOSE_RESULT",
	}
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrNotReady) {
		t.Fatalf("reserved object = %v, want ErrNotReady", err)
	}
	state.object = store.PayloadObject{
		State: store.PayloadReserved, ExpiresAt: time.UnixMilli(1_699_999_999_000),
		Length: 1, Digest: make([]byte, 32), Purpose: "PAYLOAD_PURPOSE_RESULT",
	}
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrExpired) {
		t.Fatalf("expired reservation = %v, want ErrExpired", err)
	}
	state.object = store.PayloadObject{
		State: store.PayloadReady, ExpiresAt: time.UnixMilli(1_700_000_100_000),
		Length: 2, Digest: make([]byte, 32), Purpose: "PAYLOAD_PURPOSE_RESULT",
	}
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("length mismatch = %v", err)
	}
	state.object.Length = 1
	if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, payload.ErrForbidden) {
		t.Fatalf("missing grant stamp = %v", err)
	}
}

// A reference check is the gate before admission, forwarding and notice
// publication. It must report the same lifecycle outcomes as the payload and
// relay-object paths: a still-reserved upload is "not ready" (retryable),
// while an object past its expiry -- ready or still reserved -- or a missing
// object is a permanent expired/not-found outcome. The relay HTTP contract
// maps an incomplete upload to 409 conflict and a fixed expiry to 410 expired,
// never to one another; a caller cannot decide whether to retry from a single
// ErrExpired.
func TestStagerCheckPayloadDistinguishesNotReadyReadyExpiredAndMissing(t *testing.T) {
	service, state, _ := stagerFixture(t)
	scope := store.PayloadCheckScope{Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT}
	reference := &whalereinv1.PayloadReference{
		ObjectId: "0123456789abcdef0123456789abcdef", OwnerNodeId: "node-1",
		CiphertextBytes: 1, Sha256: make([]byte, 32),
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	cases := []struct {
		name   string
		object store.PayloadObject
		store  error
		want   error
	}{
		{"live reserved upload", lifecycleObject(store.PayloadReserved, time.UnixMilli(1_700_000_100_000)), nil, payload.ErrNotReady},
		{"reserved upload past retention", lifecycleObject(store.PayloadReserved, time.UnixMilli(1_699_999_999_000)), nil, payload.ErrExpired},
		{"ready but elapsed", lifecycleObject(store.PayloadReady, time.UnixMilli(1_699_999_999_000)), nil, payload.ErrExpired},
		{"expired state", lifecycleObject(store.PayloadExpired, time.Time{}), nil, payload.ErrExpired},
		{"deleted state", lifecycleObject(store.PayloadDeleted, time.Time{}), nil, payload.ErrExpired},
		{"missing object", store.PayloadObject{}, store.ErrNotFound, payload.ErrNotFound},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			state.object = tc.object
			state.err = tc.store
			if err := service.CheckPayload(context.Background(), reference, scope); !errors.Is(err, tc.want) {
				t.Fatalf("check %s = %v, want %v", tc.name, err, tc.want)
			}
		})
	}
}

// lifecycleObject builds the matching binding fields for one lifecycle fixture
// so the test isolates state and expiry from the reference binding checks.
func lifecycleObject(state string, expiresAt time.Time) store.PayloadObject {
	return store.PayloadObject{
		State: state, ExpiresAt: expiresAt,
		Length: 1, Digest: make([]byte, 32), Purpose: "PAYLOAD_PURPOSE_RESULT",
	}
}

func TestNewStagerValidatesEnabledConfiguration(t *testing.T) {
	if _, err := NewStagerWithBackend(nil, nil, StagerConfig{Enabled: true}); err == nil {
		t.Fatal("missing seams accepted")
	}
	state := &stagerStore{}
	payloads := &stagerPayloads{}
	if _, err := NewStagerWithBackend(state, NewAccessHTTPBackend(payloads), StagerConfig{Enabled: true}); err == nil {
		t.Fatal("missing node accepted")
	}
	if _, err := NewStagerWithBackend(state, NewAccessHTTPBackend(payloads), StagerConfig{Enabled: true, NodeID: "n"}); err == nil {
		t.Fatal("missing retention accepted")
	}
	if _, err := NewStagerWithBackend(state, NewAccessHTTPBackend(payloads), StagerConfig{Enabled: true, NodeID: "n", Retention: time.Hour, OwnerID: "owner"}); err != nil {
		t.Fatal(err)
	}
}

func TestStagerMapsS3ReserveRefusalToTheMessageBudget(t *testing.T) {
	state := &stagerStore{grant: store.AdmissionGrant{
		HostID: "h1", DeviceID: "d1", Active: true,
		GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
	}}
	backend := &fakeBackend{mode: BackendS3, reserveErr: ErrQuota}
	service, err := NewStagerWithBackend(state, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", Retention: time.Hour,
	})
	if err != nil {
		t.Fatal(err)
	}
	service.now = func() time.Time { return time.UnixMilli(1_700_000_000_000) }
	_, err = service.Stage(context.Background(), StageRequest{
		HostID: "h1", DeviceID: "d1", ChannelID: "c1", MessageID: "event-1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT, Ciphertext: []byte("sealed event"),
	})
	if !errors.Is(err, ws.ErrMessageBudget) {
		t.Fatalf("s3 quota refusal = %v, want ErrMessageBudget", err)
	}
}
