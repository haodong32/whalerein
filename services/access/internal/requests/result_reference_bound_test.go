package requests

import (
	"bytes"
	"context"
	"errors"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

// A result reference is an alternate carrier for the same result body, so the
// request's admitted result bound applies to it exactly like the inline
// representation. Storing an over-bound reference advertises a body the device
// can never release under that request's bound and leaves the durable row
// claiming WithinResultBound, while the inline path already drops such a body
// and retains the authoritative outcome.
func TestHandleHostResultRefusesOversizedResultReference(t *testing.T) {
	reference := &whalereinv1.PayloadReference{
		ObjectId:        "0123456789abcdef0123456789abcdef",
		OwnerNodeId:     "node-1",
		CiphertextBytes: 5,
		Sha256:          bytes.Repeat([]byte{7}, 32),
		ExpiresAtUnixMs: 1000,
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	for _, tc := range []struct {
		name       string
		limit      int64
		wantStored bool
	}{
		{name: "over bound", limit: 4, wantStored: false},
		{name: "at bound", limit: 5, wantStored: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newFixture(t)
			reference.ExpiresAtUnixMs = f.now.Add(time.Minute).UnixMilli()
			f.store.rows["r1"] = store.Request{
				RequestID: "r1", HostID: "h1", DeviceID: "d1",
				Kind:   whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
				Status: whalereinv1.OnlineStatus_received,
				Stamp:  &store.GrantStamp{GrantGeneration: 1, RevocationGeneration: 1, DeviceRevocationGeneration: 1, ResultLimitBytes: tc.limit},
			}
			result := &whalereinv1.HostResult{
				ProtocolVersion: 1, RelayVersion: RelayEpoch,
				RequestId: "r1", HostId: "h1", DeviceId: "d1",
				Status:          whalereinv1.OnlineStatus_succeeded,
				ResultReference: reference,
			}
			if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
				t.Fatalf("handle host result: %v", err)
			}
			if len(f.store.applyCalls) != 1 {
				t.Fatalf("apply calls = %d, want 1", len(f.store.applyCalls))
			}
			update := f.store.applyCalls[0]
			if update.Status != whalereinv1.OnlineStatus_succeeded {
				t.Fatalf("outcome changed: %s", update.Status)
			}
			if tc.wantStored && len(update.ResultReference) == 0 {
				t.Fatal("in-bound result reference was not stored")
			}
			if !tc.wantStored && len(update.ResultReference) != 0 {
				t.Fatalf("over-bound result reference reached durable storage: %d bytes", len(update.ResultReference))
			}
			rejected := testutil.ToFloat64(f.service.metrics.ResultBoundRejected)
			if tc.wantStored && rejected != 0 {
				t.Fatalf("in-bound reference incremented result rejection count: %v", rejected)
			}
			if !tc.wantStored && rejected != 1 {
				t.Fatalf("over-bound reference rejection count = %v, want 1", rejected)
			}
		})
	}
}

// A durable row written before the reference bound was applied must not
// advertise an over-bound reference on Get/Release. The readable-reference
// filter is the shared lifecycle boundary for both reads.
func TestGetHidesLegacyOversizedResultReference(t *testing.T) {
	f := newFixture(t)
	reference := &whalereinv1.PayloadReference{
		ObjectId:        "0123456789abcdef0123456789abcdef",
		OwnerNodeId:     "node-1",
		CiphertextBytes: 5,
		Sha256:          bytes.Repeat([]byte{7}, 32),
		ExpiresAtUnixMs: f.now.Add(time.Minute).UnixMilli(),
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	encoded, err := proto.Marshal(reference)
	if err != nil {
		t.Fatal(err)
	}
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1",
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		Status:          whalereinv1.OnlineStatus_succeeded,
		ExpiresAt:       f.now.Add(time.Hour),
		ResultReference: encoded,
		Stamp:           &store.GrantStamp{GrantGeneration: 1, RevocationGeneration: 1, DeviceRevocationGeneration: 1, ResultLimitBytes: 4},
	}
	row, err := f.service.Get(context.Background(), "d1", "r1")
	if err != nil {
		t.Fatalf("get terminal result: %v", err)
	}
	if len(row.ResultReference) != 0 {
		t.Fatalf("over-bound legacy reference was advertised: %d bytes", len(row.ResultReference))
	}

	// The same legacy row must not be returned by an authoritative release.
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1",
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		Status:          whalereinv1.OnlineStatus_succeeded,
		ExpiresAt:       f.now.Add(time.Hour),
		ResultReference: encoded,
		Stamp:           &store.GrantStamp{GrantGeneration: 1, RevocationGeneration: 1, DeviceRevocationGeneration: 1, ResultLimitBytes: 4},
	}
	released, err := f.service.Release(context.Background(), "d1", "", "r1", 1<<20)
	if err != nil {
		t.Fatalf("release terminal result: %v", err)
	}
	if len(released.ResultReference) != 0 {
		t.Fatalf("over-bound legacy reference was released: %d bytes", len(released.ResultReference))
	}
}

// An absent payload checker must not hide an over-bound reference behind an
// availability error; the bound is decided from durable metadata first.
func TestOversizedResultReferenceDoesNotRequirePayloadLookup(t *testing.T) {
	f := newFixture(t)
	f.payloads.err = errors.New("payload service unavailable")
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1",
		Kind:   whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		Status: whalereinv1.OnlineStatus_received,
		Stamp:  &store.GrantStamp{GrantGeneration: 1, RevocationGeneration: 1, DeviceRevocationGeneration: 1, ResultLimitBytes: 4},
	}
	result := &whalereinv1.HostResult{
		ProtocolVersion: 1, RelayVersion: RelayEpoch,
		RequestId: "r1", HostId: "h1", DeviceId: "d1",
		Status: whalereinv1.OnlineStatus_succeeded,
		ResultReference: &whalereinv1.PayloadReference{
			ObjectId:        "0123456789abcdef0123456789abcdef",
			OwnerNodeId:     "node-1",
			CiphertextBytes: 5,
			Sha256:          bytes.Repeat([]byte{7}, 32),
			ExpiresAtUnixMs: f.now.Add(time.Minute).UnixMilli(),
			Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		},
	}
	if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
		t.Fatalf("handle host result: %v", err)
	}
	if len(f.store.applyCalls) != 1 || len(f.store.applyCalls[0].ResultReference) != 0 {
		t.Fatal("over-bound reference was stored or the outcome was lost")
	}
}
