package authority

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/access/internal/store"
)

func TestTrackerExposesEveryPublicationState(t *testing.T) {
	tracker := NewTracker()
	now := time.Unix(1, 0).UTC()
	scope := store.AuthorityScope{
		HostID: "host", DeviceID: "device", SessionID: "session",
		GrantGeneration: 3, ProofPublicKey: make([]byte, 32),
	}
	if _, ok := tracker.Publication("host", "device", "session"); ok {
		t.Fatal("missing publication reported a record")
	}
	tracker.Begin(scope, now)
	pending, ok := tracker.Publication("host", "device", "session")
	if !ok || pending.State != PublicationPending || pending.GrantGeneration != 3 {
		t.Fatalf("pending publication = %+v, ok=%v", pending, ok)
	}
	tracker.Delivered(scope, "authority-1", now)
	delivered, ok := tracker.Publication("host", "device", "session")
	if !ok || delivered.State != PublicationDelivered || delivered.AuthorityID != "authority-1" {
		t.Fatalf("delivered publication = %+v, ok=%v", delivered, ok)
	}
	tracker.Failed(scope, "host rejected the permit", now)
	failed, ok := tracker.Publication("host", "device", "session")
	if !ok || failed.State != PublicationFailed || failed.Reason != "host rejected the permit" {
		t.Fatalf("failed publication = %+v, ok=%v", failed, ok)
	}
	snapshot := tracker.Snapshot()
	if len(snapshot) != 1 || snapshot[0].State != PublicationFailed {
		t.Fatalf("snapshot = %+v", snapshot)
	}
	tracker.Retain(nil)
	if _, ok := tracker.Publication("host", "device", "session"); ok {
		t.Fatal("revoked scope kept a publication record")
	}
}
