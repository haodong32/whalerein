package store_test

import (
	"bytes"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestSQLiteReleaseForwardClaimMakesUnattemptedRowsImmediatelyClaimable proves
// the real SQL contract behind the ForwardDue cancellation fix: a claimed row
// released before any publish attempt becomes due immediately, keeps its
// attempt count unspent, and the release is fenced to the exact claim lease so
// it cannot touch another worker's row or one that was already published.
func TestSQLiteReleaseForwardClaimMakesUnattemptedRowsImmediatelyClaimable(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("fixture-auth"), now); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"r1", "r2", "r3"} {
		if _, err := data.CreateRequest(ctx, store.Request{
			RequestID: id, HostID: "host", DeviceID: "device", CommandID: id,
			PayloadDigest: bytes.Repeat([]byte{3}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
			ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
			ForwardState: store.ForwardPending, ForwardAfter: now,
			ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
			Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
		}); err != nil {
			t.Fatalf("create request %s: %v", id, err)
		}
	}
	const lease = 30 * time.Second
	claimed, err := data.ClaimDueRequests(ctx, now, 10, lease)
	if err != nil || len(claimed) != 3 {
		t.Fatalf("claim = %d rows, %v; want 3", len(claimed), err)
	}
	claimedUntil := claimed[0].ForwardAfter
	if !claimedUntil.Equal(now.Add(lease)) {
		t.Fatalf("claim forward_after = %s, want %s", claimedUntil, now.Add(lease))
	}

	// r2 is released at now+5s: immediately due, attempt increment undone.
	releaseNow := now.Add(5 * time.Second)
	if err := data.ReleaseForwardClaim(ctx, "r2", claimedUntil, releaseNow); err != nil {
		t.Fatal(err)
	}
	r2, err := data.GetRequest(ctx, "r2")
	if err != nil {
		t.Fatal(err)
	}
	if r2.ForwardState != store.ForwardPending || !r2.ForwardAfter.Equal(releaseNow) || r2.ForwardAttempts != 0 {
		t.Fatalf("released r2 = state %q after %s attempts %d; want pending, %s, 0", r2.ForwardState, r2.ForwardAfter, r2.ForwardAttempts, releaseNow)
	}

	// r1 is still claimed: the claim lease is untouched.
	r1, err := data.GetRequest(ctx, "r1")
	if err != nil {
		t.Fatal(err)
	}
	if r1.ForwardState != store.ForwardPending || !r1.ForwardAfter.Equal(claimedUntil) || r1.ForwardAttempts != 1 {
		t.Fatalf("claimed r1 = state %q after %s attempts %d; want pending, %s, 1", r1.ForwardState, r1.ForwardAfter, r1.ForwardAttempts, claimedUntil)
	}

	// r3 is published while still claimed: a release using that old claim lease
	// must be a no-op and cannot rewind a published row.
	if err := data.MarkPublished(ctx, "r3", releaseNow, 10*time.Second); err != nil {
		t.Fatal(err)
	}
	if err := data.ReleaseForwardClaim(ctx, "r3", claimedUntil, releaseNow); err != nil {
		t.Fatal(err)
	}
	r3, err := data.GetRequest(ctx, "r3")
	if err != nil {
		t.Fatal(err)
	}
	if r3.ForwardState != store.ForwardPublished || r3.ForwardAttempts != 1 || !r3.ForwardAfter.Equal(releaseNow.Add(10*time.Second)) {
		t.Fatalf("published r3 changed by release = state %q after %s attempts %d", r3.ForwardState, r3.ForwardAfter, r3.ForwardAttempts)
	}

	// A release fenced to a lease the row does not hold cannot touch r1.
	if err := data.ReleaseForwardClaim(ctx, "r1", claimedUntil.Add(time.Second), releaseNow); err != nil {
		t.Fatal(err)
	}
	r1, err = data.GetRequest(ctx, "r1")
	if err != nil {
		t.Fatal(err)
	}
	if r1.ForwardAttempts != 1 || !r1.ForwardAfter.Equal(claimedUntil) {
		t.Fatalf("r1 changed by a mismatched claim fence: after %s attempts %d", r1.ForwardAfter, r1.ForwardAttempts)
	}

	// Only the released row is reclaimable immediately; its retry still counts
	// as the first attempt because the release returned the unused increment.
	due, err := data.ClaimDueRequests(ctx, releaseNow, 10, lease)
	if err != nil || len(due) != 1 || due[0].RequestID != "r2" {
		t.Fatalf("immediate reclaim = %+v, %v; want only r2", due, err)
	}
	if due[0].ForwardAttempts != 1 || !due[0].ForwardAfter.Equal(releaseNow.Add(lease)) {
		t.Fatalf("reclaimed r2 = attempts %d after %s; want 1, %s", due[0].ForwardAttempts, due[0].ForwardAfter, releaseNow.Add(lease))
	}
}

func TestSQLiteClaimRequestUnclaimableReturnsFalseNil(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("fixture-auth"), now); err != nil {
		t.Fatal(err)
	}
	if _, err := data.CreateRequest(ctx, store.Request{
		RequestID: "r-claim-1", HostID: "host", DeviceID: "device", CommandID: "cmd-claim-1",
		PayloadDigest: bytes.Repeat([]byte{4}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
		ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
		ForwardState: store.ForwardPending, ForwardAfter: now,
		ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
		Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
	}); err != nil {
		t.Fatalf("create request: %v", err)
	}

	// Missing request_id must return (zero, false, nil), not an error.
	if req, ok, err := data.ClaimRequest(ctx, "missing-req", now, 30*time.Second); err != nil || ok || req.RequestID != "" {
		t.Fatalf("ClaimRequest(missing) = (%+v, %v, %v); want (zero, false, nil)", req, ok, err)
	}

	// First claim succeeds.
	claimed, ok, err := data.ClaimRequest(ctx, "r-claim-1", now, 30*time.Second)
	if err != nil || !ok || claimed.RequestID != "r-claim-1" || claimed.ForwardAttempts != 1 {
		t.Fatalf("ClaimRequest(first) = (%+v, %v, %v); want claimed with attempts=1", claimed, ok, err)
	}

	// Second claim while lease is still active (0-row UPDATE ... RETURNING)
	// must return (zero, false, nil), not a wrapped pgx.ErrNoRows error.
	if req, ok, err := data.ClaimRequest(ctx, "r-claim-1", now.Add(time.Second), 30*time.Second); err != nil || ok || req.RequestID != "" {
		t.Fatalf("ClaimRequest(already leased) = (%+v, %v, %v); want (zero, false, nil)", req, ok, err)
	}
}
