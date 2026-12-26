package store_test

import (
	"bytes"
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"google.golang.org/protobuf/proto"
)

// A stored request row carries exactly one result representation. A HostResult
// carries exactly one of result_body and result_reference, and the allowed
// nonterminal -> terminal transitions (unknown -> succeeded/failed) may change
// which representation the authoritative result uses. Merging the two columns
// independently left the earlier representation in place alongside the new
// one, so RequestState reported both and Core rejected the state as
// contradictory (WIRE: "HostResult carries exactly one of result_body and
// result_reference when a body exists"; Core validate_request_state rejects a
// state with both). The new result must replace the representation pair.
func TestApplyHostResultReplacesTheStoredRepresentationPair(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	encodedReference := func(marker byte) []byte {
		reference := &whalereinv1.PayloadReference{
			ObjectId:        "0123456789abcdef0123456789abcdef",
			OwnerNodeId:     "access",
			CiphertextBytes: 5,
			Sha256:          bytes.Repeat([]byte{marker}, 32),
			ExpiresAtUnixMs: now.Add(time.Minute).UnixMilli(),
			Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		}
		encoded, err := proto.Marshal(reference)
		if err != nil {
			t.Fatal(err)
		}
		return encoded
	}
	referenceA := encodedReference(7)
	referenceB := encodedReference(9)

	for _, tc := range []struct {
		name        string
		firstStatus whalereinv1.OnlineStatus
		firstBody   []byte
		firstRef    []byte
		// secondStatus must be reachable from firstStatus through the
		// HostResult transition matrix.
		secondStatus whalereinv1.OnlineStatus
		secondBody   []byte
		secondRef    []byte
		wantBody     []byte
		wantRef      []byte
	}{
		{
			name:         "reference to inline body",
			firstStatus:  whalereinv1.OnlineStatus_unknown,
			firstRef:     referenceA,
			secondStatus: whalereinv1.OnlineStatus_succeeded,
			secondBody:   []byte("inline-final"),
			wantBody:     []byte("inline-final"),
		},
		{
			name:         "reference to representation-free terminal",
			firstStatus:  whalereinv1.OnlineStatus_unknown,
			firstRef:     referenceA,
			secondStatus: whalereinv1.OnlineStatus_failed,
			wantBody:     nil,
			wantRef:      nil,
		},
		{
			name:         "inline body to reference",
			firstStatus:  whalereinv1.OnlineStatus_unknown,
			firstBody:    []byte("uncertain-body"),
			secondStatus: whalereinv1.OnlineStatus_succeeded,
			secondRef:    referenceB,
			wantBody:     nil,
			wantRef:      referenceB,
		},
		{
			name:         "reference replaced by a newer reference",
			firstStatus:  whalereinv1.OnlineStatus_unknown,
			firstRef:     referenceA,
			secondStatus: whalereinv1.OnlineStatus_succeeded,
			secondRef:    referenceB,
			wantBody:     nil,
			wantRef:      referenceB,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, _ := storetest.NewSQLite(t)
			seedDevice(t, s, "host", "device")
			row := relayRequestFixture(t, s, "r1", now)
			if _, err := s.CreateRequest(ctx, row); err != nil {
				t.Fatalf("create request: %v", err)
			}
			if applied, err := s.ApplyHostResult(ctx, store.HostResultUpdate{
				RequestID: "r1", HostID: "host", DeviceID: "device",
				Status: tc.firstStatus, ResultBody: tc.firstBody, ResultReference: tc.firstRef, At: now,
			}); err != nil || !applied {
				t.Fatalf("apply first result: applied=%v err=%v", applied, err)
			}
			if applied, err := s.ApplyHostResult(ctx, store.HostResultUpdate{
				RequestID: "r1", HostID: "host", DeviceID: "device",
				Status: tc.secondStatus, ResultBody: tc.secondBody, ResultReference: tc.secondRef, At: now.Add(time.Second),
			}); err != nil || !applied {
				t.Fatalf("apply second result: applied=%v err=%v", applied, err)
			}
			loaded, err := s.GetRequest(ctx, "r1")
			if err != nil {
				t.Fatalf("get request: %v", err)
			}
			if !bytes.Equal(loaded.ResultBody, tc.wantBody) || !bytes.Equal(loaded.ResultReference, tc.wantRef) {
				t.Fatalf("stored representation = body %q reference %q, want body %q reference %q",
					loaded.ResultBody, loaded.ResultReference, tc.wantBody, tc.wantRef)
			}
			if len(loaded.ResultBody) > 0 && len(loaded.ResultReference) > 0 {
				t.Fatal("stored request carries both result representations")
			}
		})
	}
}
