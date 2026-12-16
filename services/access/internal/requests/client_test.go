package requests

import (
	"context"
	"errors"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestClientRequestViewsAndLease(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	request := validRequest(f.now, "command")
	receipt, err := f.service.SubmitReceipt(ctx, input(request))
	if err != nil || receipt.GetRequestId() != request.GetRequestId() ||
		receipt.GetCommandId() != request.GetCommandId() || receipt.GetExpiresAtUnixMs() != request.GetExpiresAtUnixMs() {
		t.Fatalf("receipt = %v, err = %v", receipt, err)
	}
	host, err := f.service.HostForRequest(ctx, "d1", receipt.GetRequestId())
	if err != nil || host != "h1" {
		t.Fatalf("request host = %q, err = %v", host, err)
	}
	if err := f.service.RenewLease(ctx, "d1", "", receipt.GetRequestId()); err != nil {
		t.Fatal(err)
	}
	row := f.store.rows[receipt.GetRequestId()]
	row.Status = whalereinv1.OnlineStatus_succeeded
	reference := testReference(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT, []byte("fixture result"))
	row.ResultReference = mustMarshal(t, reference)
	f.store.rows[receipt.GetRequestId()] = row
	state, err := f.service.ReleaseState(ctx, "d1", "", receipt.GetRequestId(), 1<<20)
	if err != nil || state.GetHostId() != host || state.GetRequestId() != receipt.GetRequestId() ||
		state.GetStatus() != whalereinv1.OnlineStatus_succeeded || state.GetResultReference().GetObjectId() != reference.GetObjectId() {
		t.Fatalf("request state = %v, err = %v", state, err)
	}
	if len(f.store.heartbeatCalls) != 1 {
		t.Fatalf("a status read renewed a lease: %v", f.store.heartbeatCalls)
	}
}

func TestClientRequestRefusalsAreTyped(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	if receipt, err := f.service.SubmitReceipt(ctx, SubmitInput{}); receipt != nil || !errors.Is(err, ErrInvalidRequest) {
		t.Fatalf("invalid submission = %v, err = %v", receipt, err)
	}
	if state, err := f.service.ReleaseState(ctx, "d1", "", "missing", 1<<20); state != nil || !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing request = %v, err = %v", state, err)
	}
	for _, failure := range []struct {
		storage, want error
	}{
		{store.ErrConflict, ErrConflict},
		{store.ErrNotFound, ErrNotFound},
		{store.ErrUnavailable, ErrUnavailable},
		{store.ErrStorageFull, ErrUnavailable},
	} {
		f.store.heartbeatErr = failure.storage
		if err := f.service.RenewLease(ctx, "d1", "", "request"); !errors.Is(err, failure.want) {
			t.Fatalf("renewal error = %v, want %v", err, failure.want)
		}
	}
}
