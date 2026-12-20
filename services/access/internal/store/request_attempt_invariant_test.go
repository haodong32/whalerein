package store_test

import (
	"bytes"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// ClaimDueRequests increments and returns the current attempt. The first claim
// is 1 and the second is 2; observation code must not add one again.
func TestClaimDueRequestsReturnsOneBasedCurrentAttempt(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("fixture-auth"), now); err != nil {
		t.Fatal(err)
	}
	if _, err := data.CreateRequest(ctx, store.Request{
		RequestID: "attempt-1", HostID: "host", DeviceID: "device", CommandID: "cmd-attempt",
		PayloadDigest: bytes.Repeat([]byte{4}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
		ForwardState: store.ForwardPending, ForwardAfter: now,
		ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
		Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
	}); err != nil {
		t.Fatalf("create request: %v", err)
	}
	first, err := data.ClaimDueRequests(ctx, now, 1, time.Minute)
	if err != nil || len(first) != 1 || first[0].ForwardAttempts != 1 {
		t.Fatalf("first claim = %+v, err=%v, want attempt 1", first, err)
	}
	second, err := data.ClaimDueRequests(ctx, now.Add(2*time.Minute), 1, time.Minute)
	if err != nil || len(second) != 1 || second[0].ForwardAttempts != 2 {
		t.Fatalf("second claim = %+v, err=%v, want attempt 2", second, err)
	}
}
