package requestlookup

import (
	"context"
	"errors"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeStore struct {
	outcome store.ReleaseOutcome
	err     error
	scope   store.ReleaseScope
}

func (f *fakeStore) ReleaseRequest(_ context.Context, scope store.ReleaseScope) (store.ReleaseOutcome, error) {
	f.scope = scope
	return f.outcome, f.err
}

type fakePayloads struct {
	err    error
	called bool
}

func (f *fakePayloads) CheckPayload(context.Context, *whalereinv1.PayloadReference, store.PayloadCheckScope) error {
	f.called = true
	return f.err
}

func allowedOutcome(kind whalereinv1.RequestKind) store.ReleaseOutcome {
	return store.ReleaseOutcome{
		Request: store.Request{
			RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
			Kind: kind, Status: whalereinv1.OnlineStatus_succeeded,
			PayloadDigest: []byte("digest"), ResultBody: []byte("ciphertext"),
			ExpiresAt: time.UnixMilli(10), UpdatedAt: time.UnixMilli(20),
			ChannelID: "ch1", DeviceSessionID: "s1",
		},
		SessionValid: true, StampPresent: true, GrantActive: true, StampCurrent: true,
		WithinResultBound: true, WithinDelivery: true,
	}
}

func TestReleaseStateReturnsAuthorizedState(t *testing.T) {
	db := &fakeStore{outcome: allowedOutcome(whalereinv1.RequestKind_REQUEST_KIND_COMMAND)}
	service := New(db, nil, "rev")
	state, err := service.ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20)
	if err != nil {
		t.Fatal(err)
	}
	if state.GetRequestId() != "r1" || state.GetHostId() != "h1" || state.GetDeviceId() != "d1" ||
		string(state.GetResultBody()) != "ciphertext" || state.GetCommandId() != "c1" {
		t.Fatalf("unexpected state: %v", state)
	}
	if db.scope.DeviceID != "d1" || db.scope.SessionID != "s1" || db.scope.RequestID != "r1" {
		t.Fatalf("release scope = %+v", db.scope)
	}
}

func TestReleaseStateRejectsForeignSession(t *testing.T) {
	outcome := allowedOutcome(whalereinv1.RequestKind_REQUEST_KIND_COMMAND)
	outcome.SessionValid = false
	_, err := New(&fakeStore{outcome: outcome}, nil, "rev").
		ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20)
	if !errors.Is(err, ErrForbidden) {
		t.Fatalf("err = %v, want forbidden", err)
	}
}

func TestReleaseStateExpiresAnUnresolvedRequest(t *testing.T) {
	outcome := allowedOutcome(whalereinv1.RequestKind_REQUEST_KIND_COMMAND)
	outcome.Request.Status = whalereinv1.OnlineStatus_host_accepted
	outcome.Request.ExpiresAt = time.UnixMilli(1)
	service := New(&fakeStore{outcome: outcome}, nil, "rev")
	service.now = func() time.Time { return time.UnixMilli(2) }
	if _, err := service.ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20); !errors.Is(err, ErrExpired) {
		t.Fatalf("err = %v, want expired", err)
	}
}

func TestReleaseStateFencesAnUnfencedQuery(t *testing.T) {
	outcome := allowedOutcome(whalereinv1.RequestKind_REQUEST_KIND_QUERY)
	outcome.GrantActive = false
	if _, err := New(&fakeStore{outcome: outcome}, nil, "rev").
		ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20); !errors.Is(err, ErrForbidden) {
		t.Fatalf("err = %v, want forbidden", err)
	}
}

func TestReleaseStateWithholdsAnUnreadableReference(t *testing.T) {
	reference, err := proto.Marshal(&whalereinv1.PayloadReference{ObjectId: "obj"})
	if err != nil {
		t.Fatal(err)
	}
	outcome := allowedOutcome(whalereinv1.RequestKind_REQUEST_KIND_COMMAND)
	outcome.Request.ResultReference = reference
	payloads := &fakePayloads{err: errors.New("unreadable")}
	state, err := New(&fakeStore{outcome: outcome}, payloads, "rev").
		ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20)
	if err != nil {
		t.Fatal(err)
	}
	if !payloads.called {
		t.Fatal("payload check was not consulted")
	}
	if state.GetResultReference() != nil {
		t.Fatalf("unreadable reference advertised: %v", state.GetResultReference())
	}
}

func TestReleaseStateNotFound(t *testing.T) {
	_, err := New(&fakeStore{err: store.ErrNotFound}, nil, "rev").
		ReleaseState(context.Background(), "d1", "s1", "r1", 1<<20)
	if !errors.Is(err, ErrNotFound) {
		t.Fatalf("err = %v, want not found", err)
	}
}
