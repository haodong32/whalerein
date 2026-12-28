package store_test

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A query result may be released only by the exact reservation scope that
// admitted it. Recording the issue is idempotent for that scope and a no-op for
// an incomplete or foreign scope, so a stolen object id cannot release bytes.
func TestMarkPayloadIssuedBindsTheIssueScope(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC()
	generation := int64(0)
	reservation := store.PayloadReservation{
		ObjectID: "0123456789abcdef0123456789abcdef",
		NodeID:   "node-1", OwnerID: "node-1",
		HostID: "host-issue", DeviceID: "device-issue", AppSession: "app-session-issue",
		ChannelID: "channel-issue", RequestID: "request-issue", Purpose: "result",
		ConnectionRef: "connection-issue", Length: 16, ReservedBytes: 16,
		Digest: payloadDigest(9), ExpiresAt: now.Add(time.Hour),
		GrantGeneration: &generation, RevocationGeneration: &generation,
		DeviceRevocationGeneration: &generation, EnrollmentGeneration: &generation,
	}
	admission, err := s.ReservePayload(ctx, reservation, payloadLimits())
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve payload = %+v err=%v", admission, err)
	}
	if _, err := s.ConfirmPayloadReady(ctx, reservation.ObjectID, reservation.Length, reservation.Digest, now); err != nil {
		t.Fatalf("confirm payload ready: %v", err)
	}
	scope := store.PayloadIssueScope{
		ObjectID: reservation.ObjectID, HostID: reservation.HostID, DeviceID: reservation.DeviceID,
		AppSession: reservation.AppSession, ChannelID: reservation.ChannelID,
		RequestID: reservation.RequestID, ConnectionRef: reservation.ConnectionRef,
		Purpose: reservation.Purpose,
	}
	if issued, err := s.MarkPayloadIssued(ctx, scope, now); err != nil || !issued {
		t.Fatalf("issue payload = issued=%v err=%v", issued, err)
	}
	// Repeating the same issue keeps the original timestamp and stays true.
	if issued, err := s.MarkPayloadIssued(ctx, scope, now.Add(time.Minute)); err != nil || !issued {
		t.Fatalf("replayed issue = issued=%v err=%v", issued, err)
	}
	// Another connection presenting the same object id must not claim the row.
	foreign := scope
	foreign.ConnectionRef = "connection-other"
	if issued, err := s.MarkPayloadIssued(ctx, foreign, now); err != nil || issued {
		t.Fatalf("foreign connection issue = issued=%v err=%v, want false nil", issued, err)
	}
	// An incomplete scope is a no-op instead of a database write.
	if issued, err := s.MarkPayloadIssued(ctx, store.PayloadIssueScope{}, now); err != nil || issued {
		t.Fatalf("incomplete scope issue = issued=%v err=%v, want false nil", issued, err)
	}
}
