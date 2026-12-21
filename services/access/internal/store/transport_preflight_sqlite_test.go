package store_test

import (
	"bytes"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A TransportPreflight rejection is an Access-local deterministic fact, so a
// first, never-published attempt may record it as terminal rejected. A retried
// or already-published row may already have delivered the frame, so the store
// must degrade the same result to unknown/unavailable and let a later Host
// result settle it. This is the UA-7 ambiguity invariant.
func TestTransportPreflightRejectionRespectsForwardProvenance(t *testing.T) {
	now := time.Now().UTC().Truncate(time.Millisecond)
	for _, tc := range []struct {
		name          string
		attempts      int
		publishedOnce bool
		wantStatus    whalereinv1.OnlineStatus
		wantCode      whalereinv1.ErrorCode
	}{
		{
			name:       "first never-published attempt is terminal rejected",
			attempts:   1,
			wantStatus: whalereinv1.OnlineStatus_rejected,
			wantCode:   whalereinv1.ErrorCode_expired,
		},
		{
			name:       "retried attempt is ambiguous",
			attempts:   2,
			wantStatus: whalereinv1.OnlineStatus_unknown,
			wantCode:   whalereinv1.ErrorCode_unavailable,
		},
		{
			name:          "already-published row is ambiguous",
			attempts:      1,
			publishedOnce: true,
			wantStatus:    whalereinv1.OnlineStatus_unknown,
			wantCode:      whalereinv1.ErrorCode_unavailable,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			data, ctx := openSQLite(t)
			seedDevice(t, data, "host", "device")
			if _, err := data.CreateRequest(ctx, store.Request{
				RequestID: "preflight", HostID: "host", DeviceID: "device", CommandID: "cmd-preflight",
				PayloadDigest: bytes.Repeat([]byte{4}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
				ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
				ForwardState: store.ForwardNone, ForwardAttempts: tc.attempts, PublishedOnce: tc.publishedOnce,
				ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
				Stamp: currentStamp(t, data, "host", "device", 1<<20),
			}); err != nil {
				t.Fatalf("create request: %v", err)
			}

			applied, err := data.ApplyHostResult(ctx, store.HostResultUpdate{
				RequestID: "preflight", HostID: "host", DeviceID: "device",
				Status: whalereinv1.OnlineStatus_rejected, TransportPreflight: true,
				ErrorCode: whalereinv1.ErrorCode_expired, At: now,
			})
			if err != nil || !applied {
				t.Fatalf("apply preflight result: applied=%v err=%v", applied, err)
			}
			row, err := data.GetRequest(ctx, "preflight")
			if err != nil {
				t.Fatalf("get request: %v", err)
			}
			if row.Status != tc.wantStatus || row.ErrorCode != tc.wantCode {
				t.Fatalf("status/code = %s/%s, want %s/%s",
					store.StatusName(row.Status), row.ErrorCode.String(),
					store.StatusName(tc.wantStatus), tc.wantCode.String())
			}
			if tc.wantStatus == whalereinv1.OnlineStatus_rejected {
				return
			}

			// An ambiguous preflight result is not terminal: the real Host
			// outcome must still be able to settle the row.
			settled, err := data.ApplyHostResult(ctx, store.HostResultUpdate{
				RequestID: "preflight", HostID: "host", DeviceID: "device",
				Status: whalereinv1.OnlineStatus_succeeded, ErrorCode: whalereinv1.ErrorCode_internal,
				At: now.Add(time.Minute),
			})
			if err != nil || !settled {
				t.Fatalf("settle ambiguous row: settled=%v err=%v", settled, err)
			}
			row, err = data.GetRequest(ctx, "preflight")
			if err != nil {
				t.Fatalf("get settled request: %v", err)
			}
			if row.Status != whalereinv1.OnlineStatus_succeeded {
				t.Fatalf("settled status = %s, want succeeded", store.StatusName(row.Status))
			}
		})
	}
}
