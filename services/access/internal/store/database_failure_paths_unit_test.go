package store

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// TestDatabaseFailuresArePropagated exercises the storage-failure branch of the
// bounded reads and writes. A node must surface a database fault as an error
// instead of a zero value, so the transport fails closed rather than treating
// an unreadable node store as empty state.
func TestDatabaseFailuresArePropagated(t *testing.T) {
	ctx := context.Background()
	boom := errors.New("database unavailable")
	database := &fakeDB{
		t: t,
		queryFn: func(context.Context, string, ...any) (pgx.Rows, error) {
			return nil, boom
		},
		queryRowFn: func(context.Context, string, ...any) pgx.Row {
			return syntheticRow{err: boom}
		},
		execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
			return pgconn.CommandTag{}, boom
		},
		beginFn: func(context.Context) (pgx.Tx, error) {
			return nil, boom
		},
		beginReadFn: func(context.Context) (pgx.Tx, error) {
			return nil, boom
		},
	}
	data := newStore(database)
	now := time.Now().UTC()

	if _, err := data.AuthorityScopes(ctx, now); err == nil {
		t.Fatal("authority scopes hid a database failure")
	}
	if err := data.SavePendingRoute(ctx, PendingRoute{HostID: "h", Kind: PendingAttach, Generation: 1, Payload: []byte("p")}); err == nil {
		t.Fatal("save pending route hid a database failure")
	}
	if err := data.DeletePendingRoute(ctx, "h", 1); err == nil {
		t.Fatal("delete pending route hid a database failure")
	}
	if _, err := data.ListPendingRoutes(ctx); err == nil {
		t.Fatal("list pending routes hid a database failure")
	}
	if _, err := data.ApplyWorkspaceBlock(ctx, WorkspaceBlock{WorkspaceID: "w", Meter: "m", Revision: 1, Blocked: true, Until: now.Add(time.Hour)}); err == nil {
		t.Fatal("apply workspace block hid a database failure")
	}
	if _, err := data.WorkspaceBlocks(ctx); err == nil {
		t.Fatal("workspace blocks hid a database failure")
	}
	if _, err := data.ActiveWorkspaceBlocks(ctx, "m", now); err == nil {
		t.Fatal("active workspace blocks hid a database failure")
	}
	if _, _, err := data.ActiveWorkspaceBlock(ctx, "w", "m", now); err == nil {
		t.Fatal("active workspace block hid a database failure")
	}
	if _, err := data.DropExpiredWorkspaceBlocks(ctx, now); err == nil {
		t.Fatal("drop expired blocks hid a database failure")
	}
	if _, err := data.ActiveWorkspaceDeviceIDs(ctx, "w"); err == nil {
		t.Fatal("active workspace device ids hid a database failure")
	}
	if _, err := data.ActiveWorkspaceSessionIDs(ctx, "w", now); err == nil {
		t.Fatal("active workspace session ids hid a database failure")
	}

	if _, err := data.AttachmentFenceGeneration(ctx, "h", "scope"); err == nil {
		t.Fatal("attachment fence read hid a database failure")
	}
	if _, err := data.BumpAttachmentFence(ctx, "h", "scope", now, 4); err == nil {
		t.Fatal("attachment fence bump hid a database failure")
	}
	if _, err := data.TrimAttachmentFences(ctx, "h", 4); err == nil {
		t.Fatal("attachment fence trim hid a database failure")
	}

	if _, err := data.UsageReportIncarnation(ctx); err == nil {
		t.Fatal("usage incarnation hid a database failure")
	}
	if _, err := data.UsageReportSequence(ctx); err == nil {
		t.Fatal("usage sequence hid a database failure")
	}
	if err := data.AdvanceUsageReportSequence(ctx, 1); err == nil {
		t.Fatal("usage sequence advance hid a database failure")
	}
	if _, err := data.RotateUsageReportIncarnation(ctx); err == nil {
		t.Fatal("usage incarnation rotation hid a database failure")
	}
	if _, _, err := data.PendingUsageReport(ctx); err == nil {
		t.Fatal("pending usage report read hid a database failure")
	}
	if err := data.SavePendingUsageReport(ctx, PendingUsageReport{Incarnation: "abcdef12", Seq: 1}); err == nil {
		t.Fatal("pending usage report save hid a database failure")
	}
	if err := data.DeletePendingUsageReport(ctx); err == nil {
		t.Fatal("pending usage report delete hid a database failure")
	}

	if _, _, err := data.RevocationCursor(ctx); err == nil {
		t.Fatal("revocation cursor hid a database failure")
	}
	if _, err := data.RevocationEverSynced(ctx); err == nil {
		t.Fatal("revocation sync latch hid a database failure")
	}
	if err := data.FenceRevocations(ctx, []RevocationEntry{{Seq: 1, Kind: "device_revoked"}}); err == nil {
		t.Fatal("revocation fence hid a database failure")
	}
	if err := data.AdvanceRevocationCursor(ctx, 1, now); err == nil {
		t.Fatal("revocation cursor advance hid a database failure")
	}
	if err := data.AdvanceRevocationCursorProgress(ctx, 1); err == nil {
		t.Fatal("revocation cursor progress hid a database failure")
	}
	if err := data.InvalidateRevocationFreshness(ctx); err == nil {
		t.Fatal("revocation freshness invalidation hid a database failure")
	}
	if _, err := data.AppliedCommandSequences(ctx, 0); err == nil {
		t.Fatal("applied command sequences hid a database failure")
	}
	if err := data.MarkCommandSequence(ctx, 1); err == nil {
		t.Fatal("mark command sequence hid a database failure")
	}

	if _, err := data.HeartbeatRequest(ctx, "device", "session", "request", time.Minute); err == nil {
		t.Fatal("request heartbeat hid a database failure")
	}
	if _, err := data.ClaimNoticeIntents(ctx, now, 4, time.Minute); err == nil {
		t.Fatal("notice claim hid a database failure")
	}
	if _, err := data.MarkNoticePublished(ctx, "request", 0, now, now); err == nil {
		t.Fatal("notice publish hid a database failure")
	}
	if err := data.MarkNoticeFailure(ctx, "request", now, now.Add(time.Second)); err == nil {
		t.Fatal("notice failure hid a database failure")
	}
	if _, err := data.NoticeStats(ctx); err == nil {
		t.Fatal("notice stats hid a database failure")
	}

	if err := data.RecordForeignHostRemoval(ctx, "h", "operation", nil, now); err == nil {
		t.Fatal("foreign host removal hid a database failure")
	}
	if _, err := data.TargetBootstrapRemovalCover(ctx, "h", "operation", "revision"); err == nil {
		t.Fatal("bootstrap removal cover hid a database failure")
	}
}

// TestRevocationScopeFrozenCopiesPointers proves a frozen scope cannot observe a
// later mutation of the caller's connection pointers.
func TestRevocationScopeFrozenCopiesPointers(t *testing.T) {
	connection := ScopeConnection{Ref: ConnectionRef{Epoch: "epoch", ID: 1}, ClientID: "client"}
	scope := RevocationScope{
		HostConnection:  &connection,
		HostConnections: []ScopeConnection{connection},
		Grants: []ScopeGrant{{
			HostID: "h", DeviceID: "d",
			Connections: []ScopeConnection{connection},
		}},
	}
	frozen := scope.Frozen()
	connection.ClientID = "mutated"
	scope.Grants[0].Connections[0].ClientID = "mutated"
	if frozen.HostConnection.ClientID != "client" ||
		frozen.HostConnections[0].ClientID != "client" ||
		frozen.Grants[0].Connections[0].ClientID != "client" {
		t.Fatalf("frozen scope aliased its source: %+v", frozen)
	}
}

// TestEnforcementReceiptPrimarySkipsInvalidReferences proves only a valid
// connection reference becomes receipt evidence.
func TestEnforcementReceiptPrimarySkipsInvalidReferences(t *testing.T) {
	receipt := EnforcementReceipt{Applied: []ScopeConnection{
		{Ref: ConnectionRef{Epoch: "", ID: 1}, ClientID: "invalid"},
		{Ref: ConnectionRef{Epoch: "epoch", ID: 2}, ClientID: "client"},
	}}
	primary := receipt.Primary()
	if primary == nil || primary.ID != 2 {
		t.Fatalf("primary = %+v", primary)
	}
	empty := EnforcementReceipt{Applied: []ScopeConnection{{Ref: ConnectionRef{Epoch: "", ID: 0}, ClientID: "invalid"}}}
	if empty.Primary() != nil {
		t.Fatal("invalid reference became receipt evidence")
	}
}
