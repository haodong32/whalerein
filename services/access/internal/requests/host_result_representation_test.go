package requests

import (
	"bytes"
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A durable HostResult transition must leave exactly one representation in the
// stored status copy. A Host that first reports an uncertain result by
// reference and later confirms it inline (an allowed unknown -> succeeded
// transition) must not leave the old reference advertised next to the inline
// body: RequestState would carry both and Core rejects that contradiction.
func TestHostResultTransitionReplacesTheStoredRepresentation(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
		},
	}}
	relay := &fakeRelay{}
	service := newRealStoreRequestsService(t, data, relay,
		&fakePresence{online: map[string]bool{"h1": true}}, grants, now)
	service.payloads = &fakePayloadChecker{}

	request := validRequest(now, "c1")
	row, created, err := service.Submit(ctx, input(request))
	if err != nil || !created {
		t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
	}
	reference := &whalereinv1.PayloadReference{
		ObjectId:        "0123456789abcdef0123456789abcdef",
		OwnerNodeId:     "node-1",
		CiphertextBytes: 5,
		Sha256:          bytes.Repeat([]byte{7}, 32),
		ExpiresAtUnixMs: now.Add(time.Minute).UnixMilli(),
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	base := func(status whalereinv1.OnlineStatus) *whalereinv1.HostResult {
		return &whalereinv1.HostResult{
			ProtocolVersion: 1, RelayVersion: RelayEpoch,
			RequestId: row.RequestID, HostId: "h1", DeviceId: "d1", CommandId: "c1",
			ChannelId: "channel-1", Status: status,
		}
	}
	uncertain := base(whalereinv1.OnlineStatus_unknown)
	uncertain.ResultReference = reference
	if err := service.HandleHostResult(ctx, "h1", uncertain); err != nil {
		t.Fatalf("apply referenced unknown result: %v", err)
	}
	confirmed := base(whalereinv1.OnlineStatus_succeeded)
	confirmed.ResultBody = []byte("inline-final")
	if err := service.HandleHostResult(ctx, "h1", confirmed); err != nil {
		t.Fatalf("apply inline terminal result: %v", err)
	}

	stored, err := service.Get(ctx, "d1", row.RequestID)
	if err != nil {
		t.Fatalf("get request: %v", err)
	}
	if string(stored.ResultBody) != "inline-final" {
		t.Fatalf("stored body = %q, want the inline terminal body", stored.ResultBody)
	}
	if len(stored.ResultReference) != 0 {
		t.Fatalf("stored reference = %q after an inline terminal result, want none", stored.ResultReference)
	}
}
