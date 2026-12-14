package store

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"
)

func openTestStore(t *testing.T) *Store {
	t.Helper()
	ctx := context.Background()
	db, err := Open(ctx, filepath.Join(t.TempDir(), "blocks.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	return db
}

func TestWorkspaceBlockApplyLifecycleIsDurableAndMonotonic(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "blocks.db")
	db, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(ctx); err != nil {
		db.Close()
		t.Fatal(err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	until := now.Add(time.Hour)

	applied, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Reason: "quota_exhausted",
		Until: until, Revision: 5, UpdatedAt: now,
	})
	if err != nil || !applied {
		t.Fatalf("apply block = %v, %v", applied, err)
	}
	// A stale revision is ignored without touching the row.
	applied, err = db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws-1", Meter: "relay", Blocked: false, Revision: 4, UpdatedAt: now,
	})
	if err != nil || applied {
		t.Fatalf("stale apply = %v, %v", applied, err)
	}
	loaded, ok, err := db.ActiveWorkspaceBlock(ctx, "ws-1", "relay", now)
	if err != nil || !ok || !loaded.Blocked || !loaded.Until.Equal(until) || loaded.Revision != 5 {
		t.Fatalf("loaded block = %#v, %v", loaded, err)
	}

	// An object block is stored independently and does not change relay state.
	if applied, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws-1", Meter: "object", Blocked: true, Reason: "quota_exhausted",
		Until: until, Revision: 6, UpdatedAt: now,
	}); err != nil || !applied {
		t.Fatalf("apply object block = %v, %v", applied, err)
	}
	// A lift removes the active relay block but keeps its row and revision.
	if applied, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws-1", Meter: "relay", Revision: 7, UpdatedAt: now,
	}); err != nil || !applied {
		t.Fatalf("lift = %v, %v", applied, err)
	}
	if _, ok, err := db.ActiveWorkspaceBlock(ctx, "ws-1", "relay", now); err != nil || ok {
		t.Fatalf("lifted relay block still active: %v", err)
	}
	rows, err := db.WorkspaceBlocks(ctx)
	if err != nil || len(rows) != 2 {
		t.Fatalf("rows = %#v, %v", rows, err)
	}
	for _, row := range rows {
		if row.Meter == "relay" {
			if row.Blocked || !row.Until.IsZero() || row.Revision != 7 {
				t.Fatalf("lifted row = %#v", row)
			}
		}
	}
	active, err := db.ActiveWorkspaceBlocks(ctx, "object", now)
	if err != nil || len(active) != 1 || active[0].WorkspaceID != "ws-1" {
		t.Fatalf("object active = %#v, %v", active, err)
	}

	// A new block for relay expires locally and is dropped by the cleanup tick.
	expiredUntil := now.Add(-time.Minute)
	if applied, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Reason: "quota_exhausted",
		Until: expiredUntil, Revision: 8, UpdatedAt: now,
	}); err != nil || !applied {
		t.Fatalf("expired apply = %v, %v", applied, err)
	}
	if active, err := db.ActiveWorkspaceBlocks(ctx, "relay", now); err != nil || len(active) != 0 {
		t.Fatalf("expired block active = %#v, %v", active, err)
	}
	dropped, err := db.DropExpiredWorkspaceBlocks(ctx, now)
	if err != nil || dropped != 1 {
		t.Fatalf("dropped = %d, %v", dropped, err)
	}
	if rows, err := db.WorkspaceBlocks(ctx); err != nil || len(rows) != 1 || rows[0].Meter != "object" {
		t.Fatalf("rows after drop = %#v, %v", rows, err)
	}

	// The applied revision and the rows survive a restart.
	db.Close()
	reopened, err := Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	if err := reopened.MigrateSQLite(ctx); err != nil {
		t.Fatal(err)
	}
	if rows, err := reopened.WorkspaceBlocks(ctx); err != nil || len(rows) != 1 || rows[0].Meter != "object" {
		t.Fatalf("rows after restart = %#v, %v", rows, err)
	}
}

func TestWorkspaceBlockApplyRejectsMalformedRows(t *testing.T) {
	db := openTestStore(t)
	ctx := context.Background()
	for _, block := range []WorkspaceBlock{
		{Meter: "relay", Revision: 1},
		{WorkspaceID: "ws", Revision: 1},
		{WorkspaceID: "ws", Meter: "relay"},
		{WorkspaceID: "ws", Meter: "relay", Blocked: true, Revision: 1},
	} {
		if _, err := db.ApplyWorkspaceBlock(ctx, block); err == nil {
			t.Fatalf("accepted malformed block %#v", block)
		}
	}
}

func TestWorkspaceDeviceAndSessionSelection(t *testing.T) {
	db := openTestStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	if _, err := db.db.Exec(ctx, `INSERT INTO external_enrollments
		(host_id, workspace_id, enrollment_revision, host_signing_public_key, host_noise_public_key,
		 broker_credential_hash, operation_id, state)
		VALUES ('h1','ws-1','1',x'01',x'02',x'03','op-1','enrollment_ready')`); err != nil {
		t.Fatal(err)
	}
	for _, grant := range []struct {
		host, device string
		revoked      any
	}{
		{"h1", "d1", nil},
		{"h1", "d2", nil},
		{"h1", "d3", now.UnixMilli()},
	} {
		if _, err := db.db.Exec(ctx, `INSERT INTO grants (host_id, device_id, revoked_at)
			VALUES (?1,?2,?3)`, grant.host, grant.device, grant.revoked); err != nil {
			t.Fatal(err)
		}
	}
	devices, err := db.ActiveWorkspaceDeviceIDs(ctx, "ws-1")
	if err != nil || len(devices) != 2 || devices[0] != "d1" || devices[1] != "d2" {
		t.Fatalf("devices = %#v, %v", devices, err)
	}
	if devices, err := db.ActiveWorkspaceDeviceIDs(ctx, ""); err != nil || len(devices) != 0 {
		t.Fatalf("empty workspace devices = %#v, %v", devices, err)
	}

	for _, session := range []struct {
		id      string
		expires any
		revoked bool
	}{
		{"s1", now.Add(time.Hour).UnixMilli(), false},
		{"s2", now.Add(-time.Hour).UnixMilli(), false},
		{"s3", now.Add(time.Hour).UnixMilli(), true},
		{"s4", now.Add(time.Hour).UnixMilli(), false},
	} {
		workspace := "ws-1"
		if session.id == "s4" {
			workspace = "ws-2"
		}
		if _, err := db.db.Exec(ctx, `INSERT INTO device_sessions
			(session_id, workspace_id, device_id, revision, expires_at, revoked)
			VALUES (?1,?2,'d1',1,?3,?4)`, session.id, workspace, session.expires, session.revoked); err != nil {
			t.Fatal(err)
		}
	}
	sessions, err := db.ActiveWorkspaceSessionIDs(ctx, "ws-1", now)
	if err != nil || len(sessions) != 1 || sessions[0] != "s1" {
		t.Fatalf("sessions = %#v, %v", sessions, err)
	}
	if sessions, err := db.ActiveWorkspaceSessionIDs(ctx, "", now); err != nil || len(sessions) != 0 {
		t.Fatalf("empty workspace sessions = %#v, %v", sessions, err)
	}
}

func TestWorkspaceBlockReadsFailClosedWithoutStorage(t *testing.T) {
	ctx := context.Background()
	var empty Store
	if _, err := empty.WorkspaceBlocks(ctx); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("blocks error = %v", err)
	}
	if _, _, err := empty.ActiveWorkspaceBlock(ctx, "ws", "relay", time.Now()); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("active error = %v", err)
	}
	if _, err := empty.DropExpiredWorkspaceBlocks(ctx, time.Now()); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("drop error = %v", err)
	}
	if _, err := empty.ActiveWorkspaceDeviceIDs(ctx, "ws"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("devices error = %v", err)
	}
	if _, err := empty.ActiveWorkspaceSessionIDs(ctx, "ws", time.Now()); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("sessions error = %v", err)
	}
}

func TestWorkspaceBlockRevisionsFencePerWorkspaceAndMeter(t *testing.T) {
	db := openTestStore(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	until := now.Add(time.Hour)
	apply := func(workspace, meter string, revision uint64, blocked bool, at time.Time) bool {
		t.Helper()
		applied, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
			WorkspaceID: workspace, Meter: meter, Blocked: blocked, Reason: "quota_exhausted",
			Until: at, Revision: revision, UpdatedAt: now,
		})
		if err != nil {
			t.Fatalf("apply %s/%s rev %d: %v", workspace, meter, revision, err)
		}
		return applied
	}

	// Global revisions arrive out of order: a higher revision for workspace A
	// must not fence a lower revision for workspace B.
	if !apply("ws-a", "relay", 11, true, until) {
		t.Fatal("workspace A revision 11 was not applied")
	}
	if !apply("ws-b", "object", 10, true, until) {
		t.Fatal("workspace B revision 10 was fenced by another workspace")
	}
	if !apply("ws-a", "object", 12, true, until) {
		t.Fatal("a new meter in workspace A was fenced by the relay row")
	}
	if apply("ws-a", "relay", 9, false, time.Time{}) {
		t.Fatal("delayed relay revision 9 overwrote revision 11")
	}
	if apply("ws-b", "object", 8, false, time.Time{}) {
		t.Fatal("delayed object revision 8 overwrote revision 10")
	}
	for _, key := range []struct{ workspace, meter string }{
		{"ws-a", "relay"}, {"ws-a", "object"}, {"ws-b", "object"},
	} {
		block, ok, err := db.ActiveWorkspaceBlock(ctx, key.workspace, key.meter, now)
		if err != nil || !ok || !block.Blocked {
			t.Fatalf("%s/%s block = %#v, %v", key.workspace, key.meter, block, err)
		}
	}
}

func TestWorkspaceBlockMethodsReportClosedStorage(t *testing.T) {
	db := openTestStore(t)
	db.Close()
	ctx := context.Background()
	now := time.Now().UTC()
	if _, err := db.WorkspaceBlocks(ctx); err == nil {
		t.Fatal("block load on closed storage succeeded")
	}
	if _, err := db.ActiveWorkspaceBlocks(ctx, "relay", now); err == nil {
		t.Fatal("active block load on closed storage succeeded")
	}
	if _, err := db.DropExpiredWorkspaceBlocks(ctx, now); err == nil {
		t.Fatal("expired block drop on closed storage succeeded")
	}
	if _, err := db.ActiveWorkspaceDeviceIDs(ctx, "ws"); err == nil {
		t.Fatal("device load on closed storage succeeded")
	}
	if _, err := db.ActiveWorkspaceSessionIDs(ctx, "ws", now); err == nil {
		t.Fatal("session load on closed storage succeeded")
	}
	if _, err := db.ApplyWorkspaceBlock(ctx, WorkspaceBlock{
		WorkspaceID: "ws", Meter: "relay", Blocked: true, Until: now.Add(time.Hour), Revision: 1,
	}); err == nil {
		t.Fatal("apply on closed storage succeeded")
	}
}
