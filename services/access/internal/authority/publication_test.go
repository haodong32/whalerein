package authority

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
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

func TestTrackerKeepsRenewingGrantAndDropsSupersededRecords(t *testing.T) {
	tracker := NewTracker()
	now := time.Unix(1, 0).UTC()
	a := store.AuthorityScope{HostID: "host-a", DeviceID: "device-a", SessionID: "session-a", GrantGeneration: 1}
	b := store.AuthorityScope{HostID: a.HostID, DeviceID: a.DeviceID, SessionID: "session-b"}
	c := store.AuthorityScope{HostID: a.HostID, DeviceID: "device-b", SessionID: a.SessionID}
	d := store.AuthorityScope{HostID: "host-b", DeviceID: a.DeviceID, SessionID: a.SessionID}
	tracker.Begin(d, now)
	tracker.Begin(c, now)
	tracker.Failed(b, " ", now)
	tracker.Delivered(a, "authority", now)

	tracker.Begin(a, now.Add(time.Second))
	got := tracker.Snapshot()
	if len(got) != 4 || got[0].AuthorityID != "authority" || !got[0].UpdatedAt.Equal(now) ||
		got[1].SessionID != b.SessionID || got[1].Reason != "authority publication failed" ||
		got[2].DeviceID != c.DeviceID || got[3].HostID != d.HostID {
		t.Fatalf("ordered publication snapshot = %+v", got)
	}

	a.GrantGeneration++
	tracker.Begin(a, now.Add(time.Second))
	tracker.Retain([]store.AuthorityScope{a})
	got = tracker.Snapshot()
	if len(got) != 1 || got[0].State != PublicationPending || got[0].GrantGeneration != a.GrantGeneration || got[0].AuthorityID != "" {
		t.Fatalf("replacement grant publication = %+v", got)
	}
}

func TestMissingTrackerNeverReportsDelivery(t *testing.T) {
	var tracker *Tracker
	scope := store.AuthorityScope{HostID: "host", DeviceID: "device", SessionID: "session"}
	now := time.Unix(1, 0).UTC()
	tracker.Begin(scope, now)
	tracker.Delivered(scope, "authority", now)
	tracker.Failed(scope, "unavailable", now)
	tracker.Retain([]store.AuthorityScope{scope})
	if _, ok := tracker.Publication(scope.HostID, scope.DeviceID, scope.SessionID); ok || len(tracker.Snapshot()) != 0 {
		t.Fatal("an absent tracker reported an authority")
	}
}
