package store

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"
)

func openNodeSyncStore(t *testing.T) *Store {
	t.Helper()
	ctx := context.Background()
	db, err := Open(ctx, filepath.Join(t.TempDir(), "node-sync.db"))
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatalf("migrate store: %v", err)
	}
	t.Cleanup(db.Close)
	return db
}

func TestNodeSyncMigrationCreatesDurableTables(t *testing.T) {
	db := openNodeSyncStore(t)
	for _, table := range []string{"node_sync_inbox", "node_sync_outbox", "node_sync_applied", "node_sync_cursor"} {
		var name string
		err := db.db.QueryRow(context.Background(),
			`SELECT name FROM sqlite_master WHERE type='table' AND name=$1`, table).Scan(&name)
		if err != nil || name != table {
			t.Fatalf("table %s: err=%v name=%q", table, err, name)
		}
	}
}

func TestNodeSyncCommandIsPersistedThenAppliedThenAcked(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	item := NodeSyncInboxItem{
		ItemID: "cmd-1", Kind: "workspace_block", ResourceID: "ws-1", Revision: 3,
		Payload: []byte(`{"workspaceBlock":{"workspaceId":"ws-1"}}`),
	}
	if err := db.SaveNodeSyncCommand(ctx, item); err != nil {
		t.Fatal(err)
	}
	// A persisted but not-yet-applied command must not be acknowledged: Cloud
	// keeps the outbox row pending and redelivers it after the crash.
	acks, err := db.NodeSyncPendingAcks(ctx, 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(acks) != 0 {
		t.Fatalf("a pending, unapplied command was offered for acknowledgment: %#v", acks)
	}
	if _, ok, err := db.NodeSyncAppliedRevision(ctx, "workspace_block", "ws-1"); err != nil || ok {
		t.Fatalf("revision before apply: ok=%v err=%v", ok, err)
	}
	if err := db.FinishNodeSyncCommand(ctx, "cmd-1", "workspace_block", "ws-1", 3,
		NodeSyncCommandApplied, []byte(`{}`), "", time.Time{}); err != nil {
		t.Fatal(err)
	}
	revision, ok, err := db.NodeSyncAppliedRevision(ctx, "workspace_block", "ws-1")
	if err != nil || !ok || revision != 3 {
		t.Fatalf("applied revision = %d ok=%v err=%v", revision, ok, err)
	}
	acks, err = db.NodeSyncPendingAcks(ctx, 10)
	if err != nil || len(acks) != 1 || acks[0].State != NodeSyncCommandApplied || len(acks[0].Receipt) == 0 {
		t.Fatalf("ack after apply = %#v err=%v", acks, err)
	}
	if err := db.MarkNodeSyncAcksSent(ctx, []string{"cmd-1"}); err != nil {
		t.Fatal(err)
	}
	acks, err = db.NodeSyncPendingAcks(ctx, 10)
	if err != nil || len(acks) != 0 {
		t.Fatalf("acks after send = %#v err=%v", acks, err)
	}
}

func TestNodeSyncRedeliveryMarksAckPendingWithoutReapplying(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	item := NodeSyncInboxItem{ItemID: "cmd-1", Kind: "workspace_block", ResourceID: "ws-1", Revision: 1, Payload: []byte(`{}`)}
	if err := db.SaveNodeSyncCommand(ctx, item); err != nil {
		t.Fatal(err)
	}
	if err := db.FinishNodeSyncCommand(ctx, "cmd-1", "workspace_block", "ws-1", 1, NodeSyncCommandApplied, nil, "", time.Time{}); err != nil {
		t.Fatal(err)
	}
	if err := db.MarkNodeSyncAcksSent(ctx, []string{"cmd-1"}); err != nil {
		t.Fatal(err)
	}
	if err := db.SaveNodeSyncCommand(ctx, item); err != nil {
		t.Fatal(err)
	}
	acks, err := db.NodeSyncPendingAcks(ctx, 10)
	if err != nil || len(acks) != 1 || acks[0].State != NodeSyncCommandApplied {
		t.Fatalf("redelivery ack = %#v err=%v", acks, err)
	}
}

func TestNodeSyncStaleRevisionKeepsTheHigherAppliedRevision(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	if _, err := db.AdvanceNodeSyncApplied(ctx, "device_revocation", "device-a", 5, time.Time{}); err != nil {
		t.Fatal(err)
	}
	if _, err := db.AdvanceNodeSyncApplied(ctx, "device_revocation", "device-a", 4, time.Time{}); err != nil {
		t.Fatal(err)
	}
	revision, ok, err := db.NodeSyncAppliedRevision(ctx, "device_revocation", "device-a")
	if err != nil || !ok || revision != 5 {
		t.Fatalf("revision = %d ok=%v err=%v", revision, ok, err)
	}
	if advanced, err := db.AdvanceNodeSyncApplied(ctx, "device_revocation", "device-b", 1, time.Time{}); err != nil || !advanced {
		t.Fatalf("new resource advanced=%v err=%v", advanced, err)
	}
}

func TestNodeSyncDigestIsDeterministicAcrossReopen(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "digest.db")
	db, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := db.AdvanceNodeSyncApplied(ctx, "workspace_block", "r", 2, time.Time{}); err != nil {
		t.Fatal(err)
	}
	digest, err := db.NodeSyncDigest(ctx, "workspace_block")
	if err != nil {
		t.Fatal(err)
	}
	const want = "f3a1dcf19144cc6de15e2f8ef13e478eaf33e307de96e4a0c88ef87eba04b752"
	if digest != want {
		t.Fatalf("digest = %q, want %q", digest, want)
	}
	second, err := db.NodeSyncDigest(ctx, "workspace_block")
	if err != nil || second != digest {
		t.Fatalf("second digest = %q err=%v", second, err)
	}
	db.Close()
	reopened, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	if err := reopened.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}
	third, err := reopened.NodeSyncDigest(ctx, "workspace_block")
	if err != nil || third != digest {
		t.Fatalf("digest after reopen = %q err=%v", third, err)
	}
	digests, err := reopened.NodeSyncDigests(ctx)
	if err != nil || len(digests) != 1 || digests["workspace_block"] != digest {
		t.Fatalf("digests = %#v err=%v", digests, err)
	}
	empty, err := reopened.NodeSyncDigest(ctx, "unknown_kind")
	if err != nil {
		t.Fatal(err)
	}
	const emptyDigest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
	if empty != emptyDigest {
		t.Fatalf("empty digest = %q", empty)
	}
}

func TestNodeSyncOutboxLifecycle(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Now().UTC()
	event := NodeSyncOutboxItem{EventID: "evt-1", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: now}
	request := NodeSyncOutboxItem{EventID: "req-1", Kind: "authority_renewal", Payload: []byte(`{}`),
		Request: true, Deadline: now.Add(10 * time.Minute), CreatedAt: now.Add(time.Second)}
	for _, item := range []NodeSyncOutboxItem{event, request, event} {
		if err := db.EnqueueNodeSyncOutboxItem(ctx, item); err != nil {
			t.Fatal(err)
		}
	}
	claimed, err := db.ClaimNodeSyncOutbox(ctx, now, 0, true, 10)
	if err != nil || len(claimed) != 2 {
		t.Fatalf("claimed = %#v err=%v", claimed, err)
	}
	if claimed[0].EventID != "evt-1" || claimed[1].EventID != "req-1" {
		t.Fatalf("claim order = %s,%s", claimed[0].EventID, claimed[1].EventID)
	}
	// A crash during send leaves rows sending; recovery makes them pending.
	if err := db.RecoverNodeSyncOutbox(ctx); err != nil {
		t.Fatal(err)
	}
	claimed, err = db.ClaimNodeSyncOutbox(ctx, now, 0, false, 10)
	if err != nil || len(claimed) != 1 || claimed[0].EventID != "evt-1" {
		t.Fatalf("event-only claim = %#v err=%v", claimed, err)
	}
	if err := db.MarkNodeSyncOutboxDelivered(ctx, []string{"evt-1"}, now); err != nil {
		t.Fatal(err)
	}
	if state, err := db.NodeSyncOutboxItemState(ctx, "evt-1"); err != nil || state != NodeSyncOutboxDelivered {
		t.Fatalf("state = %q err=%v", state, err)
	}
	// Before the retry interval neither item is re-claimed.
	claimed, err = db.ClaimNodeSyncOutbox(ctx, now, time.Minute, true, 10)
	if err != nil || len(claimed) != 0 {
		t.Fatalf("claim before retry = %#v err=%v", claimed, err)
	}
	claimed, err = db.ClaimNodeSyncOutbox(ctx, now.Add(2*time.Minute), time.Minute, true, 10)
	if err != nil || len(claimed) != 2 {
		t.Fatalf("retry claim = %#v err=%v", claimed, err)
	}
	if err := db.ReleaseNodeSyncOutbox(ctx, []string{"evt-1"}, now.Add(3*time.Minute), "network"); err != nil {
		t.Fatal(err)
	}
	if state, err := db.NodeSyncOutboxItemState(ctx, "evt-1"); err != nil || state != NodeSyncOutboxPending {
		t.Fatalf("state after release = %q err=%v", state, err)
	}
	if err := db.AckNodeSyncOutbox(ctx, []string{"evt-1", "req-1"}); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"evt-1", "req-1"} {
		if state, err := db.NodeSyncOutboxItemState(ctx, id); err != nil || state != NodeSyncOutboxAcked {
			t.Fatalf("%s state = %q err=%v", id, state, err)
		}
	}
}

func TestNodeSyncRequestsExpireAtTheirDeadline(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Now().UTC()
	expired := NodeSyncOutboxItem{EventID: "req-old", Kind: "authority_renewal", Payload: []byte(`{}`),
		Request: true, Deadline: now.Add(-time.Second), CreatedAt: now.Add(-time.Minute)}
	live := NodeSyncOutboxItem{EventID: "req-live", Kind: "authority_renewal", Payload: []byte(`{}`),
		Request: true, Deadline: now.Add(time.Minute), CreatedAt: now}
	event := NodeSyncOutboxItem{EventID: "evt", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: now}
	for _, item := range []NodeSyncOutboxItem{expired, live, event} {
		if err := db.EnqueueNodeSyncOutboxItem(ctx, item); err != nil {
			t.Fatal(err)
		}
	}
	if err := db.ExpireNodeSyncRequests(ctx, now); err != nil {
		t.Fatal(err)
	}
	if state, err := db.NodeSyncOutboxItemState(ctx, "req-old"); err != nil || state != NodeSyncOutboxExpired {
		t.Fatalf("expired state = %q err=%v", state, err)
	}
	claimed, err := db.ClaimNodeSyncOutbox(ctx, now, 0, true, 10)
	if err != nil || len(claimed) != 2 {
		t.Fatalf("claimed = %#v err=%v", claimed, err)
	}
	for _, item := range claimed {
		if item.EventID == "req-old" {
			t.Fatal("expired request was claimed")
		}
	}
}

func TestNodeSyncStoreRejectsInvalidInput(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	if err := db.SaveNodeSyncCommand(ctx, NodeSyncInboxItem{}); err == nil {
		t.Fatal("empty command was accepted")
	}
	if err := db.FinishNodeSyncCommand(ctx, "missing", "k", "r", 1, NodeSyncCommandApplied, nil, "", time.Time{}); err == nil {
		t.Fatal("finishing a missing command was accepted")
	}
	if err := db.FinishNodeSyncCommand(ctx, "cmd", "k", "r", 1, "bogus", nil, "", time.Time{}); err == nil {
		t.Fatal("invalid command state was accepted")
	}
	if err := db.EnqueueNodeSyncOutboxItem(ctx, NodeSyncOutboxItem{}); err == nil {
		t.Fatal("empty outbox item was accepted")
	}
	if _, err := db.AdvanceNodeSyncApplied(ctx, "", "r", 1, time.Time{}); err == nil {
		t.Fatal("empty kind was accepted")
	}
	if _, err := db.NodeSyncDigest(ctx, ""); err == nil {
		t.Fatal("empty digest kind was accepted")
	}
	if _, err := db.NodeSyncOutboxItemState(ctx, "missing"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing outbox error = %v", err)
	}
	var nilStore *Store
	if err := nilStore.SaveNodeSyncCommand(ctx, NodeSyncInboxItem{ItemID: "i", Kind: "k", ResourceID: "r"}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil store error = %v", err)
	}
	if _, err := nilStore.NodeSyncDigests(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("nil store digest error = %v", err)
	}
}

func TestNodeSyncAppliedEntriesListsEveryKindAndResource(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	for _, item := range []struct {
		kind, resource string
		revision       uint64
	}{
		{"workspace_block", "ws-2", 1},
		{"workspace_block", "ws-1", 4},
		{"device_revocation", "device-1", 2},
	} {
		if _, err := db.AdvanceNodeSyncApplied(ctx, item.kind, item.resource, item.revision, time.Time{}); err != nil {
			t.Fatal(err)
		}
	}
	entries, err := db.NodeSyncAppliedEntries(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 3 {
		t.Fatalf("entries = %#v", entries)
	}
	// The query orders by kind then resource id so the digest and snapshots
	// see one stable sequence.
	want := []NodeSyncApplied{
		{Kind: "device_revocation", ResourceID: "device-1", Revision: 2},
		{Kind: "workspace_block", ResourceID: "ws-1", Revision: 4},
		{Kind: "workspace_block", ResourceID: "ws-2", Revision: 1},
	}
	for i := range want {
		if entries[i] != want[i] {
			t.Fatalf("entry %d = %#v, want %#v", i, entries[i], want[i])
		}
	}
}

func TestNodeSyncStoreReportsFailuresAfterClose(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Now().UTC()
	db.Close()

	if _, err := db.NodeSyncAppliedEntries(ctx); err == nil {
		t.Fatal("applied entries after close succeeded")
	}
	if err := db.MarkNodeSyncAcksSent(ctx, []string{"item"}); err == nil {
		t.Fatal("ack send after close succeeded")
	}
	if err := db.ReleaseNodeSyncOutbox(ctx, []string{"item"}, now, "failed"); err == nil {
		t.Fatal("release after close succeeded")
	}
	if err := db.MarkNodeSyncOutboxDelivered(ctx, []string{"item"}, now); err == nil {
		t.Fatal("delivered after close succeeded")
	}
	if err := db.AckNodeSyncOutbox(ctx, []string{"item"}); err == nil {
		t.Fatal("ack after close succeeded")
	}
	if err := db.ExpireNodeSyncRequests(ctx, now); err == nil {
		t.Fatal("expire after close succeeded")
	}
	if err := db.RecoverNodeSyncOutbox(ctx); err == nil {
		t.Fatal("recover after close succeeded")
	}
	if _, err := db.ClaimNodeSyncOutbox(ctx, now, 0, true, 1); err == nil {
		t.Fatal("claim after close succeeded")
	}
	if _, err := db.NodeSyncPendingAcks(ctx, 1); err == nil {
		t.Fatal("pending acks after close succeeded")
	}
	if err := db.SaveNodeSyncCommand(ctx, NodeSyncInboxItem{ItemID: "i", Kind: "k", ResourceID: "r", Payload: []byte(`{}`)}); err == nil {
		t.Fatal("save command after close succeeded")
	}
	if err := db.FinishNodeSyncCommand(ctx, "i", "k", "r", 1, NodeSyncCommandApplied, nil, "", time.Time{}); err == nil {
		t.Fatal("finish command after close succeeded")
	}
	if _, err := db.AdvanceNodeSyncApplied(ctx, "k", "r", 1, time.Time{}); err == nil {
		t.Fatal("advance applied after close succeeded")
	}
	if err := db.EnqueueNodeSyncOutboxItem(ctx, NodeSyncOutboxItem{EventID: "e", Kind: "k", Payload: []byte(`{}`), CreatedAt: now}); err == nil {
		t.Fatal("enqueue after close succeeded")
	}
	if _, err := db.NodeSyncOutboxItemState(ctx, "e"); err == nil {
		t.Fatal("outbox state after close succeeded")
	}
	if _, err := db.NodeSyncDigests(ctx); err == nil {
		t.Fatal("digests after close succeeded")
	}
	if _, err := db.NodeSyncDigest(ctx, "k"); err == nil {
		t.Fatal("digest after close succeeded")
	}
	if _, _, err := db.NodeSyncAppliedRevision(ctx, "k", "r"); err == nil {
		t.Fatal("applied revision after close succeeded")
	}
}

func TestNodeSyncNilStoreRejectsEveryOperation(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC()
	var db *Store
	checks := map[string]error{}
	_, err := db.NodeSyncAppliedEntries(ctx)
	checks["applied entries"] = err
	_, err = db.NodeSyncPendingAcks(ctx, 1)
	checks["pending acks"] = err
	_, err = db.ClaimNodeSyncOutbox(ctx, now, 0, true, 1)
	checks["claim"] = err
	_, _, err = db.NodeSyncAppliedRevision(ctx, "k", "r")
	checks["applied revision"] = err
	_, err = db.NodeSyncOutboxItemState(ctx, "e")
	checks["outbox state"] = err
	_, err = db.NodeSyncDigest(ctx, "k")
	checks["digest"] = err
	checks["ack sent"] = db.MarkNodeSyncAcksSent(ctx, []string{"e"})
	checks["release"] = db.ReleaseNodeSyncOutbox(ctx, []string{"e"}, now, "failed")
	checks["delivered"] = db.MarkNodeSyncOutboxDelivered(ctx, []string{"e"}, now)
	checks["ack"] = db.AckNodeSyncOutbox(ctx, []string{"e"})
	checks["expire"] = db.ExpireNodeSyncRequests(ctx, now)
	checks["recover"] = db.RecoverNodeSyncOutbox(ctx)
	checks["enqueue"] = db.EnqueueNodeSyncOutboxItem(ctx, NodeSyncOutboxItem{EventID: "e", Kind: "k", Payload: []byte(`{}`), CreatedAt: now})
	checks["command"] = db.SaveNodeSyncCommand(ctx, NodeSyncInboxItem{ItemID: "i", Kind: "k", ResourceID: "r", Payload: []byte(`{}`)})
	checks["finish"] = db.FinishNodeSyncCommand(ctx, "i", "k", "r", 1, NodeSyncCommandApplied, nil, "", time.Time{})
	for name, err := range checks {
		if !errors.Is(err, ErrUnavailable) {
			t.Errorf("%s error = %v, want ErrUnavailable", name, err)
		}
	}
}

func TestPruneNodeSyncRemovesOnlyAcknowledgedOldRows(t *testing.T) {
	data := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	old := now.Add(-8 * 24 * time.Hour)
	for _, item := range []NodeSyncOutboxItem{
		{EventID: "old-acked", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: old},
		{EventID: "old-expired", Kind: "authority_renewal", Payload: []byte(`{}`), CreatedAt: old, Request: true, Deadline: old.Add(time.Minute)},
		{EventID: "old-usage-pending", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: old},
		{EventID: "old-route-pending", Kind: "route_inventory", Payload: []byte(`{}`), CreatedAt: old},
		{EventID: "new-pending", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: now},
	} {
		if err := data.EnqueueNodeSyncOutboxItem(ctx, item); err != nil {
			t.Fatal(err)
		}
	}
	if err := data.AckNodeSyncOutbox(ctx, []string{"old-acked"}); err != nil {
		t.Fatal(err)
	}
	if err := data.ExpireNodeSyncRequests(ctx, now); err != nil {
		t.Fatal(err)
	}
	for _, item := range []NodeSyncInboxItem{
		{ItemID: "old-command", Kind: "session_permit", ResourceID: "r1", Revision: 1, Payload: []byte(`{}`), ReceivedAt: old},
		{ItemID: "new-command", Kind: "session_permit", ResourceID: "r2", Revision: 1, Payload: []byte(`{}`), ReceivedAt: now},
	} {
		if err := data.SaveNodeSyncCommand(ctx, item); err != nil {
			t.Fatal(err)
		}
	}
	if err := data.MarkNodeSyncAcksSent(ctx, []string{"old-command"}); err != nil {
		t.Fatal(err)
	}
	removed, err := data.PruneNodeSync(ctx, now, NodeSyncRetention)
	if err != nil {
		t.Fatal(err)
	}
	if removed != 4 {
		t.Fatalf("removed = %d, want 4", removed)
	}
	var outbox, inbox int
	for query, target := range map[string]*int{
		`SELECT count(*) FROM node_sync_outbox WHERE event_id IN ('old-acked','old-expired')`: &outbox,
		`SELECT count(*) FROM node_sync_inbox WHERE item_id='old-command'`:                    &inbox,
	} {
		if err := data.db.QueryRow(ctx, query).Scan(target); err != nil {
			t.Fatal(err)
		}
	}
	if outbox != 0 || inbox != 0 {
		t.Fatalf("old rows remain: outbox=%d inbox=%d", outbox, inbox)
	}
	var routePending int
	if err := data.db.QueryRow(ctx, `SELECT count(*) FROM node_sync_outbox WHERE event_id='old-route-pending'`).Scan(&routePending); err != nil {
		t.Fatal(err)
	}
	if routePending != 1 {
		t.Fatalf("old route event removed: %d", routePending)
	}
}

func TestPruneNodeSyncDropsExpiredDeliveredUsageBatch(t *testing.T) {
	data := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	old := now.Add(-8 * 24 * time.Hour)
	if err := data.EnqueueNodeSyncOutboxItem(ctx, NodeSyncOutboxItem{
		EventID: "old-usage-delivered", Kind: "usage_batch", Payload: []byte(`{}`), CreatedAt: old,
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := data.ClaimNodeSyncOutbox(ctx, old, time.Second, false, 10); err != nil {
		t.Fatal(err)
	}
	if err := data.MarkNodeSyncOutboxDelivered(ctx, []string{"old-usage-delivered"}, old); err != nil {
		t.Fatal(err)
	}
	state, err := data.NodeSyncOutboxItemState(ctx, "old-usage-delivered")
	if err != nil {
		t.Fatal(err)
	}
	if state != NodeSyncOutboxDelivered {
		t.Fatalf("state = %q, want %q", state, NodeSyncOutboxDelivered)
	}
	removed, err := data.PruneNodeSync(ctx, now, NodeSyncRetention)
	if err != nil {
		t.Fatal(err)
	}
	if removed != 1 {
		t.Fatalf("removed = %d, want 1", removed)
	}
}

func TestAppliedExpiryPrunesEphemeralPermitsOnly(t *testing.T) {
	db := openNodeSyncStore(t)
	ctx := context.Background()
	now := time.Date(2027, time.February, 20, 12, 0, 0, 0, time.UTC)
	old := now.Add(-8 * 24 * time.Hour)
	for _, item := range []NodeSyncInboxItem{
		{ItemID: "cmd-permit", Kind: "session_permit", ResourceID: "session-old", Revision: 1, Payload: []byte(`{}`), ReceivedAt: old},
		{ItemID: "cmd-block", Kind: "workspace_block", ResourceID: "ws:relay", Revision: 1, Payload: []byte(`{}`), ReceivedAt: now},
	} {
		if err := db.SaveNodeSyncCommand(ctx, item); err != nil {
			t.Fatal(err)
		}
	}
	if err := db.FinishNodeSyncCommand(ctx, "cmd-permit", "session_permit", "session-old", 1,
		NodeSyncCommandApplied, nil, "", old); err != nil {
		t.Fatal(err)
	}
	if err := db.FinishNodeSyncCommand(ctx, "cmd-block", "workspace_block", "ws:relay", 1,
		NodeSyncCommandApplied, nil, "", time.Time{}); err != nil {
		t.Fatal(err)
	}
	entries, err := db.NodeSyncAppliedEntries(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 {
		t.Fatalf("entries = %+v", entries)
	}
	if _, err := db.PruneNodeSync(ctx, now, NodeSyncRetention); err != nil {
		t.Fatal(err)
	}
	entries, err = db.NodeSyncAppliedEntries(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 || entries[0].Kind != "workspace_block" {
		t.Fatalf("entries after prune = %+v", entries)
	}
}
