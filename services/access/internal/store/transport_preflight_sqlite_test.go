package store_test

import (
	"bytes"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A deterministic TransportPreflight rejection (an expired reference here) is
// an Access-local fact, so a first, never-published attempt may record it as
// terminal rejected. A retried or already-published row may already have
// delivered the frame, so the store must degrade the same result to
// unknown/unavailable and let a later Host result settle it. This is the UA-7
// ambiguity invariant.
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

// A transient store/payload outage while checking a referenced body is not a
// deterministic fact about the reference. The worker therefore defers it
// through MarkPublishFailure instead of applying a TransportPreflight
// rejection: the first attempt keeps the row received/pending for a retry, and
// only the exhausted retry budget records the unconfirmed unknown/unavailable
// outcome. Terminal rejected is reserved for deterministic classes.
func TestTransientPreflightFailureDefersAndExhaustsToUnknown(t *testing.T) {
	now := time.Now().UTC().Truncate(time.Millisecond)
	retryAfter := 5 * time.Second
	maxAttempts := 3
	data, ctx := openSQLite(t)
	seedDevice(t, data, "host", "device")
	if _, err := data.CreateRequest(ctx, store.Request{
		RequestID: "preflight", HostID: "host", DeviceID: "device", CommandID: "cmd-preflight",
		PayloadDigest: bytes.Repeat([]byte{4}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
		ForwardState: store.ForwardNone, ForwardAttempts: 1,
		ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
		Stamp: currentStamp(t, data, "host", "device", 1<<20),
	}); err != nil {
		t.Fatalf("create request: %v", err)
	}

	// First claimed attempt: the transient check failure defers, it does not
	// terminalize the request as rejected.
	if err := data.MarkPublishFailure(ctx, "preflight", now, retryAfter, maxAttempts); err != nil {
		t.Fatalf("mark first publish failure: %v", err)
	}
	row, err := data.GetRequest(ctx, "preflight")
	if err != nil {
		t.Fatalf("get deferred request: %v", err)
	}
	if row.Status != whalereinv1.OnlineStatus_received || row.ForwardState != store.ForwardPending ||
		row.ForwardAttempts != 1 || row.ErrorCode != whalereinv1.ErrorCode_error_code_unspecified {
		t.Fatalf("deferred state = status:%s state:%q attempts:%d code:%s, want received/pending attempt 1 unspecified",
			store.StatusName(row.Status), row.ForwardState, row.ForwardAttempts, row.ErrorCode)
	}

	// The retry budget is exhausted through the same claim/failure loop the
	// worker uses; the final attempt records the unconfirmed outcome.
	for attempt := 2; attempt <= maxAttempts; attempt++ {
		now = now.Add(retryAfter + time.Second)
		claimed, err := data.ClaimDueRequests(ctx, now, 10, time.Minute)
		if err != nil {
			t.Fatalf("claim attempt %d: %v", attempt, err)
		}
		if len(claimed) != 1 || claimed[0].ForwardAttempts != attempt {
			t.Fatalf("claimed attempts = %+v, want one row at attempt %d", claimed, attempt)
		}
		if err := data.MarkPublishFailure(ctx, "preflight", now, retryAfter, maxAttempts); err != nil {
			t.Fatalf("mark publish failure attempt %d: %v", attempt, err)
		}
		row, err = data.GetRequest(ctx, "preflight")
		if err != nil {
			t.Fatalf("get request attempt %d: %v", attempt, err)
		}
		if attempt < maxAttempts {
			if row.Status != whalereinv1.OnlineStatus_received || row.ForwardState != store.ForwardPending {
				t.Fatalf("retry %d state = status:%s state:%q, want received/pending",
					attempt, store.StatusName(row.Status), row.ForwardState)
			}
		}
	}
	if row.Status != whalereinv1.OnlineStatus_unknown ||
		row.ErrorCode != whalereinv1.ErrorCode_unavailable || row.ForwardState != store.ForwardNone {
		t.Fatalf("exhausted transient preflight = status:%s code:%s state:%q, want unknown/unavailable/none",
			store.StatusName(row.Status), row.ErrorCode, row.ForwardState)
	}
}
