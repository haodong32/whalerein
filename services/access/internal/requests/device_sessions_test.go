package requests

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type managedRequestFixture struct {
	ended bool
	err   error
}

func (m *managedRequestFixture) SessionCancellationReason(context.Context, string) (bool, error) {
	return m.ended, m.err
}

func (m *managedRequestFixture) PublishDuringDeviceSession(_ context.Context, _ string, publish func() error) error {
	if m.ended {
		return store.ErrDeviceSessionEnded
	}
	if m.err != nil {
		return m.err
	}
	return publish()
}

// A revoked session cannot publish queued work; the outcome becomes unknown,
// the caller still recovers it, and no cancellation notice is published.
func TestManagedRequestFencePreservesUncertainOutcomeWithoutCancel(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	sessions := &managedRequestFixture{}
	f.service.sessions = sessions
	request := validRequest(f.now, "command")
	input := input(request)
	input.SessionID = "original-session"
	f.store.createErr = store.ErrDeviceSessionEnded
	if _, _, err := f.service.Submit(ctx, input); !errors.Is(err, ErrForbidden) {
		t.Fatalf("submission through ended permit: %v", err)
	}
	f.store.createErr = nil
	row, _, err := f.service.Submit(ctx, input)
	if err != nil || row.DeviceSessionID != input.SessionID {
		t.Fatalf("session scope was not retained: %+v %v", row, err)
	}
	f.store.claimRows = []store.Request{row}
	sessions.ended = true
	if err := f.service.ForwardDue(ctx); err != nil || len(f.relay.published) != 0 {
		t.Fatalf("ended session reached the relay count=%d err=%v", len(f.relay.published), err)
	}
	if recovered, err := f.service.Get(ctx, input.DeviceID, row.RequestID); err != nil ||
		recovered.Status != whalereinv1.OnlineStatus_unknown || recovered.CommandID != "command" {
		t.Fatalf("uncertain execution not preserved: %+v %v", recovered, err)
	}
	if len(f.relay.notices) != 0 {
		t.Fatalf("expiry must not publish a cancel notice: %v", f.relay.notices)
	}
	row.Status = whalereinv1.OnlineStatus_succeeded
	f.store.rows[row.RequestID] = row
	if recovered, err := f.service.Get(ctx, input.DeviceID, row.RequestID); err != nil || recovered.Status != row.Status {
		t.Fatalf("confirmed result discarded: %+v %v", recovered, err)
	}
}
