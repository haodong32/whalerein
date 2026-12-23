package external_test

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	_ "modernc.org/sqlite"
)

// beforeTombstoneEnrollStore runs a hook immediately before a foreign
// tombstone write, modelling a target enrollment that commits between the
// initial target mismatch and the tombstone write.
type beforeTombstoneEnrollStore struct {
	*store.Store
	before func()
}

func (s *beforeTombstoneEnrollStore) RecordForeignHostRemoval(
	ctx context.Context,
	hostID, removalOperationID string,
	target *store.RemovalTarget,
	at time.Time,
) error {
	if s.before != nil {
		before := s.before
		s.before = nil
		before()
	}
	return s.Store.RecordForeignHostRemoval(ctx, hostID, removalOperationID, target, at)
}

// beforeClassificationEnrollStore runs a hook on the first local enrollment
// read after the initial target mismatch. That read is the classification
// reload, so a target committed in the hook models an enrollment that lands
// between RemoveHost's ErrTargetMismatch and classification.
type beforeClassificationEnrollStore struct {
	*store.Store
	before func()
}

func (s *beforeClassificationEnrollStore) Enrollment(ctx context.Context, hostID string) (store.ExternalEnrollment, error) {
	if s.before != nil {
		before := s.before
		s.before = nil
		before()
	}
	return s.Store.Enrollment(ctx, hostID)
}

func attemptEnroll(
	ctx context.Context,
	data *store.Store,
	workspace, hostID, revision, operationID string,
	now time.Time,
) (store.ExternalEnrollment, string, bool, error) {
	operation := store.ExternalOperation{
		OperationID: operationID, AuthorizationID: "auth-" + operationID,
		Purpose: external.PurposeHostEnrollment, WorkspaceID: workspace, RegionID: "region",
		HostID: hostID, PayloadDigest: []byte{2}, EnrollmentRevision: revision,
		State: "operation_committed",
	}
	return data.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: workspace, EnrollmentRevision: revision,
		State: "enrollment_pending", HostSigningPublicKey: bytes.Repeat([]byte{3}, 32),
		HostPqPublicKey: bytes.Repeat([]byte{1}, 32),
	})
}

func removalOperationCount(t *testing.T, sqlitePath, operationID string) int {
	t.Helper()
	raw, err := sql.Open("sqlite", sqlitePath)
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	defer func() { _ = raw.Close() }()
	var count int
	if err := raw.QueryRow(`SELECT count(*) FROM external_removals WHERE removal_operation_id = ?1`,
		operationID).Scan(&count); err != nil {
		t.Fatalf("count local removal rows: %v", err)
	}
	return count
}

// A future-target host_removed entry is a tombstone only: it fences the named
// generation and lower, but never disables the current enrollment. The current
// entry disables the live generation; either entry order must converge.
func TestHostRemovedFutureTargetIsOrderIndependent(t *testing.T) {
	for _, tc := range []struct {
		name        string
		futureFirst bool
	}{
		{name: "current-then-future"},
		{name: "future-then-current", futureFirst: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			data, db := storetest.NewSQLite(t)
			now := time.Now().UTC()
			const workspace, host = "workspace", "host-future-order"
			enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
			current := hostRemovedEntry(0, "rm-current", workspace, host, "enroll-original", "1")
			future := hostRemovedEntry(0, "rm-future", workspace, host, "enroll-future", "2")
			var entries []map[string]any
			if tc.futureFirst {
				future["seq"] = 1
				current["seq"] = 2
				entries = []map[string]any{future, current}
			} else {
				current["seq"] = 1
				future["seq"] = 2
				entries = []map[string]any{current, future}
			}
			deps := externalDependencies(external.Trust{}, data, "")
			service, err := external.New(deps)
			if err != nil {
				t.Fatalf("external service: %v", err)
			}
			client, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second))
			if err != nil {
				t.Fatalf("future/current order stalled the revocation cursor: %v", err)
			}
			if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 2 || syncedAt.IsZero() ||
				!client.Fresh(now.Add(time.Second)) {
				t.Fatalf("cursor = seq %d syncedAt %v fresh=%v err=%v", seq, syncedAt, client.Fresh(now.Add(time.Second)), err)
			}
			local, err := data.Enrollment(ctx, host)
			if err != nil || local.DisabledAt == nil || local.State != "enrollment_disabled" ||
				local.EnrollmentRevision != "1" {
				t.Fatalf("local enrollment after both entries = %+v err=%v, want disabled gen1", local, err)
			}
			if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-future", "2"); err != nil || !covered {
				t.Fatalf("future target cover = %v, %v; want true", covered, err)
			}
			if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-next", "3"); err != nil || covered {
				t.Fatalf("newer target cover = %v, %v; want false", covered, err)
			}
			if count := tombstoneCount(t, db.SQLitePath, "rm-future"); count != 1 {
				t.Fatalf("future tombstone rows = %d, want 1", count)
			}
			if count := removalOperationCount(t, db.SQLitePath, "rm-future"); count != 0 {
				t.Fatalf("future entry created %d local removal rows, want 0", count)
			}

			// The pre-minted target cannot re-enable over the tombstone.
			if _, credential, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now.Add(2*time.Second)); !errors.Is(err, store.ErrEnrollmentDisabled) {
				t.Fatalf("pre-minted target enrollment = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
			}
			if recorded, err := data.Operation(ctx, "enroll-future"); err != nil || recorded.Outcome != store.OperationRefused || recorded.Reason != "host_removed" {
				t.Fatalf("future refusal operation = %+v err=%v, want refused/host_removed", recorded, err)
			}
			if _, _, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now.Add(2*time.Second)); !errors.Is(err, store.ErrEnrollmentDisabled) {
				t.Fatalf("future refusal replay = %v, want ErrEnrollmentDisabled", err)
			}
			// A strictly newer fresh authorization still starts the next generation.
			if reenabled, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "3", "enroll-next", now.Add(3*time.Second)); err != nil ||
				credential == "" || !committedNow || reenabled.EnrollmentRevision != "3" || reenabled.State != "enrollment_pending" {
				t.Fatalf("newer re-add = %+v credential=%q committed=%v err=%v", reenabled, credential, committedNow, err)
			}
		})
	}
}

// Cloud emits an entry for every approved generation, including lower ones when
// the tracked row targets a newer generation. Every node must apply all entries
// in any order: a lower target on a newer local enrollment is a superseded
// tombstone, while the local generation's own entry disables it.
func TestHostRemovedAllApprovedGenerationsAreOrderIndependentAcrossNodes(t *testing.T) {
	type generation struct {
		name, op, rev, removalOp string
	}
	generations := []generation{
		{name: "gen1", op: "enroll-original", rev: "1", removalOp: "rm-gen1"},
		{name: "gen2", op: "enroll-mid", rev: "2", removalOp: "rm-gen2"},
		{name: "gen3", op: "enroll-high", rev: "3", removalOp: "rm-gen3"},
	}
	for _, local := range generations {
		for _, reverse := range []bool{false, true} {
			order := "ascending"
			if reverse {
				order = "descending"
			}
			t.Run(local.name+"/"+order, func(t *testing.T) {
				ctx := context.Background()
				data, db := storetest.NewSQLite(t)
				now := time.Now().UTC()
				const workspace, host = "workspace", "host-all-generations"
				enrollIntegrationHost(t, data, workspace, host, local.rev, local.op, now)
				entries := make([]map[string]any, 0, len(generations))
				for _, generation := range generations {
					entries = append(entries, hostRemovedEntry(0, generation.removalOp, workspace, host,
						generation.op, generation.rev))
				}
				if reverse {
					for left, right := 0, len(entries)-1; left < right; left, right = left+1, right-1 {
						entries[left], entries[right] = entries[right], entries[left]
					}
				}
				for index := range entries {
					entries[index]["seq"] = index + 1
				}
				deps := externalDependencies(external.Trust{}, data, "")
				service, err := external.New(deps)
				if err != nil {
					t.Fatalf("external service: %v", err)
				}
				client, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second))
				if err != nil {
					t.Fatalf("all-approved entries stalled the cursor: %v", err)
				}
				if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 3 || syncedAt.IsZero() ||
					!client.Fresh(now.Add(time.Second)) {
					t.Fatalf("cursor = seq %d syncedAt %v fresh=%v err=%v", seq, syncedAt,
						client.Fresh(now.Add(time.Second)), err)
				}
				current, err := data.Enrollment(ctx, host)
				if err != nil || current.DisabledAt == nil || current.State != "enrollment_disabled" ||
					current.EnrollmentRevision != local.rev {
					t.Fatalf("local enrollment = %+v err=%v, want disabled %s", current, err, local.rev)
				}
				for _, generation := range generations {
					if covered, err := data.TargetBootstrapRemovalCover(ctx, host, generation.op, generation.rev); err != nil || !covered {
						t.Fatalf("%s target cover = %v, %v; want true", generation.name, covered, err)
					}
					foreign := tombstoneCount(t, db.SQLitePath, generation.removalOp)
					localRows := removalOperationCount(t, db.SQLitePath, generation.removalOp)
					if generation.name == local.name {
						// The local generation's own entry disables it and creates the
						// local removal row rather than a foreign tombstone.
						if foreign != 0 || localRows != 1 {
							t.Fatalf("local %s entry = foreign:%d local:%d, want 0/1", generation.name, foreign, localRows)
						}
						continue
					}
					// Older and newer targets are foreign tombstones only; no local
					// removal row or revocation count is created for them.
					if foreign != 1 || localRows != 0 {
						t.Fatalf("%s tombstone = foreign:%d local:%d, want 1/0", generation.name, foreign, localRows)
					}
				}
				if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-next", "4"); err != nil || covered {
					t.Fatalf("next-generation target cover = %v, %v; want false", covered, err)
				}
				if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "4", "enroll-next", now.Add(2*time.Second)); err != nil ||
					credential == "" || !committedNow || enrollment.EnrollmentRevision != "4" {
					t.Fatalf("next-generation re-add = %+v credential=%q committed=%v err=%v",
						enrollment, credential, committedNow, err)
				}
			})
		}
	}
}

// A target generation can enroll after RemoveHost's initial target mismatch
// and before classification. The classification reload then sees current ==
// target; the handler must retry the normal removal once instead of treating
// the equal revision/same operation as divergence and stalling the cursor.
func TestHostRemovedTargetEnrolledBetweenMismatchAndClassificationIsDisabled(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-race-before-classify"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
		t.Fatalf("disable gen1: %v", err)
	}
	racing := &beforeClassificationEnrollStore{Store: data}
	racing.before = func() {
		enrollIntegrationHost(t, data, workspace, host, "2", "enroll-future", now.Add(time.Millisecond))
	}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.Store = racing
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	client, err := syncRevocationLog(t, ctx, data, service,
		hostRemovedEntries(workspace, host, "enroll-future", "2"), now.Add(2*time.Second))
	if err != nil {
		t.Fatalf("target enrolled before classification stalled the cursor: %v", err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(2*time.Second)) {
		t.Fatalf("cursor = seq %d syncedAt %v fresh=%v err=%v", seq, syncedAt,
			client.Fresh(now.Add(2*time.Second)), err)
	}
	local, err := data.Enrollment(ctx, host)
	if err != nil || local.DisabledAt == nil || local.State != "enrollment_disabled" ||
		local.EnrollmentRevision != "2" || local.RemovalOperationID != "rm-op-1" {
		t.Fatalf("racing target enrollment = %+v err=%v, want disabled gen2 by rm-op-1", local, err)
	}
	if count := removalOperationCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
		t.Fatalf("local removal rows = %d, want 1", count)
	}
	if count := tombstoneCount(t, db.SQLitePath, "rm-op-1"); count != 0 {
		t.Fatalf("foreign tombstones = %d, want 0 for a matched normal removal", count)
	}
}

// A superseded-target tombstone can also race a local eviction followed by an
// enrollment of the old target generation. The post-tombstone retry must match
// and disable that generation instead of leaving it live behind the tombstone.
func TestHostRemovedSupersededTargetEnrolledBeforeTombstoneWriteIsDisabled(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-race-superseded-target"
	// The node is at a newer re-add when the older removal arrives.
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now)
	racing := &beforeTombstoneEnrollStore{Store: data}
	racing.before = func() {
		if evicted, err := data.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
			t.Fatalf("evict newer enrollment = %d err=%v, want 1", evicted, err)
		}
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now.Add(time.Millisecond))
	}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.Store = racing
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	client, err := syncRevocationLog(t, ctx, data, service,
		hostRemovedEntries(workspace, host, "enroll-original", "1"), now.Add(2*time.Second))
	if err != nil {
		t.Fatalf("old target enrolled before superseded tombstone stalled the cursor: %v", err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(2*time.Second)) {
		t.Fatalf("cursor = seq %d syncedAt %v fresh=%v err=%v", seq, syncedAt,
			client.Fresh(now.Add(2*time.Second)), err)
	}
	local, err := data.Enrollment(ctx, host)
	if err != nil || local.DisabledAt == nil || local.State != "enrollment_disabled" ||
		local.EnrollmentRevision != "1" || local.RemovalOperationID != "rm-op-1" {
		t.Fatalf("superseded target enrolled during tombstone = %+v err=%v, want disabled gen1", local, err)
	}
	if count := removalOperationCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
		t.Fatalf("local removal rows = %d, want 1", count)
	}
}

// Legacy bodyless host_removed entries carry no target and cannot be proven
// superseded. They intentionally retain fail-closed legacy semantics: a
// bodyless removal that reaches a node holding a re-added Host disables the
// current enrollment, because the protocol provides no generation identity to
// distinguish it from a removal of the current generation.
func TestHostRemovedLegacyBodylessLateEntryDisablesReaddedEnrollment(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-legacy-bodyless-late"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
		t.Fatalf("disable gen1: %v", err)
	}
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(time.Second))
	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	entries := []map[string]any{{
		"seq": 1, "kind": "host_removed", "targetId": host,
		"payload": map[string]any{"operationId": "rm-op-legacy-late"},
	}}
	client, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(2*time.Second))
	if err != nil {
		t.Fatalf("late legacy bodyless removal stalled the cursor: %v", err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(2*time.Second)) {
		t.Fatalf("cursor = seq %d syncedAt %v fresh=%v err=%v", seq, syncedAt,
			client.Fresh(now.Add(2*time.Second)), err)
	}
	local, err := data.Enrollment(ctx, host)
	if err != nil || local.DisabledAt == nil || local.State != "enrollment_disabled" ||
		local.EnrollmentRevision != "2" || local.RemovalOperationID != "rm-op-legacy-late" {
		t.Fatalf("late bodyless removal = %+v err=%v, want disabled gen2 by rm-op-legacy-late", local, err)
	}
	if count := removalOperationCount(t, db.SQLitePath, "rm-op-legacy-late"); count != 1 {
		t.Fatalf("local removal rows = %d, want 1", count)
	}
	if count := tombstoneCount(t, db.SQLitePath, "rm-op-legacy-late"); count != 0 {
		t.Fatalf("foreign tombstones = %d, want 0 for a locally applied bodyless removal", count)
	}
}

// A future target entry by itself must leave a live current enrollment alone,
// while still tombstoning the higher generation. On an already-disabled current
// generation it also applies without creating a local removal row/revocations.
func TestHostRemovedFutureTargetLeavesCurrentUntouched(t *testing.T) {
	ctx := context.Background()
	t.Run("live current", func(t *testing.T) {
		data, db := storetest.NewSQLite(t)
		now := time.Now().UTC()
		const workspace, host = "workspace", "host-future-live"
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
		deps := externalDependencies(external.Trust{}, data, "")
		service, err := external.New(deps)
		if err != nil {
			t.Fatalf("external service: %v", err)
		}
		entries := hostRemovedEntries(workspace, host, "enroll-future", "2")
		if _, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second)); err != nil {
			t.Fatalf("future tombstone alone stalled the cursor: %v", err)
		}
		local, err := data.Enrollment(ctx, host)
		if err != nil || local.DisabledAt != nil || local.State != "enrollment_ready" ||
			local.EnrollmentRevision != "1" {
			t.Fatalf("future target changed the live channel = %+v err=%v", local, err)
		}
		if count := tombstoneCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
			t.Fatalf("future tombstone rows = %d, want 1", count)
		}
		// The pre-minted generation is still refused even while gen1 is live.
		if _, _, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now.Add(2*time.Second)); !errors.Is(err, store.ErrEnrollmentDisabled) {
			t.Fatalf("pre-minted target over live gen1 = %v, want ErrEnrollmentDisabled", err)
		}
	})

	t.Run("already disabled current", func(t *testing.T) {
		data, db := storetest.NewSQLite(t)
		now := time.Now().UTC()
		const workspace, host = "workspace", "host-future-disabled"
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
		target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
		if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
			t.Fatalf("disable gen1: %v", err)
		}
		deps := externalDependencies(external.Trust{}, data, "")
		service, err := external.New(deps)
		if err != nil {
			t.Fatalf("external service: %v", err)
		}
		entries := hostRemovedEntries(workspace, host, "enroll-future", "2")
		if _, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second)); err != nil {
			t.Fatalf("future tombstone over disabled current stalled the cursor: %v", err)
		}
		local, err := data.Enrollment(ctx, host)
		if err != nil || local.DisabledAt == nil || local.EnrollmentRevision != "1" {
			t.Fatalf("disabled current after future entry = %+v err=%v", local, err)
		}
		if count := tombstoneCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
			t.Fatalf("future tombstone rows = %d, want 1", count)
		}
		if count := removalOperationCount(t, db.SQLitePath, "rm-op-1"); count != 0 {
			t.Fatalf("future entry created %d local removal rows, want 0", count)
		}
		if _, _, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now.Add(2*time.Second)); !errors.Is(err, store.ErrEnrollmentDisabled) {
			t.Fatalf("pre-minted target enrollment = %v, want ErrEnrollmentDisabled", err)
		}
	})
}

// A target enrollment can commit between the initial target mismatch and the
// tombstone write. The post-tombstone retry must disable that now-live target.
func TestHostRemovedFutureTargetRaceDisablesRacingEnrollment(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-future-race"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
		t.Fatalf("disable gen1: %v", err)
	}
	var once sync.Once
	racing := &beforeTombstoneEnrollStore{Store: data}
	racing.before = func() {
		once.Do(func() {
			enrollIntegrationHost(t, data, workspace, host, "2", "enroll-future", now.Add(time.Millisecond))
		})
	}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.Store = racing
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	if _, err := syncRevocationLog(t, ctx, data, service,
		hostRemovedEntries(workspace, host, "enroll-future", "2"), now.Add(2*time.Second)); err != nil {
		t.Fatalf("racing target enrollment stalled the cursor: %v", err)
	}
	local, err := data.Enrollment(ctx, host)
	if err != nil || local.DisabledAt == nil || local.State != "enrollment_disabled" ||
		local.EnrollmentRevision != "2" {
		t.Fatalf("racing target enrollment = %+v err=%v, want disabled gen2", local, err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() {
		t.Fatalf("cursor after race = seq %d syncedAt %v err=%v", seq, syncedAt, err)
	}
	if count := removalOperationCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
		t.Fatalf("racing target local removal rows = %d, want 1", count)
	}
}

// If an even newer enrollment replaced the racing target before the retry, the
// retry reclassifies the target as superseded and does not touch the newer
// generation.
func TestHostRemovedFutureTargetRaceReclassifiesNewerSupersession(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-future-race-newer"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
		t.Fatalf("disable gen1: %v", err)
	}
	var once sync.Once
	racing := &beforeTombstoneEnrollStore{Store: data}
	racing.before = func() {
		once.Do(func() {
			enrollIntegrationHost(t, data, workspace, host, "3", "enroll-next", now.Add(time.Millisecond))
		})
	}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.Store = racing
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	if _, err := syncRevocationLog(t, ctx, data, service,
		hostRemovedEntries(workspace, host, "enroll-future", "2"), now.Add(2*time.Second)); err != nil {
		t.Fatalf("newer raced enrollment stalled the cursor: %v", err)
	}
	local, err := data.Enrollment(ctx, host)
	if err != nil || local.DisabledAt != nil || local.State != "enrollment_ready" ||
		local.EnrollmentRevision != "3" {
		t.Fatalf("newer raced enrollment = %+v err=%v, want ready gen3", local, err)
	}
	if count := tombstoneCount(t, db.SQLitePath, "rm-op-1"); count != 1 {
		t.Fatalf("future tombstone rows = %d, want 1", count)
	}
}

// Regular enrollment must enforce explicit-target tombstones in both the fresh
// insert path and the disabled->pending re-enable path, while ordinary
// higher-revision re-adds and legacy bodyless removals keep working.
func TestEnrollHostEnforcesTargetedTombstones(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC()
	const workspace = "workspace"

	t.Run("fresh insert blocked", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-insert"
		if err := data.RecordForeignHostRemoval(ctx, host, "rm-future", &store.RemovalTarget{
			WorkspaceID: workspace, EnrollmentOperationID: "enroll-future", EnrollmentRevision: "2",
		}, now); err != nil {
			t.Fatalf("record future tombstone: %v", err)
		}
		if _, credential, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now); !errors.Is(err, store.ErrEnrollmentDisabled) {
			t.Fatalf("fresh insert under tombstone = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
		}
		if _, err := data.Enrollment(ctx, host); !errors.Is(err, store.ErrNotFound) {
			t.Fatalf("refused fresh insert created an enrollment: %v", err)
		}
		if _, _, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now); !errors.Is(err, store.ErrEnrollmentDisabled) {
			t.Fatalf("fresh insert refusal replay = %v, want ErrEnrollmentDisabled", err)
		}
		// A strictly newer authorization is not covered.
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "3", "enroll-next", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "3" {
			t.Fatalf("newer insert = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})

	t.Run("disabled re-enable blocked", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-reenable"
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
		target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
		if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
			t.Fatalf("disable gen1: %v", err)
		}
		if err := data.RecordForeignHostRemoval(ctx, host, "rm-future", &store.RemovalTarget{
			WorkspaceID: workspace, EnrollmentOperationID: "enroll-future", EnrollmentRevision: "2",
		}, now); err != nil {
			t.Fatalf("record future tombstone: %v", err)
		}
		if _, credential, _, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now); !errors.Is(err, store.ErrEnrollmentDisabled) {
			t.Fatalf("disabled re-enable under tombstone = credential=%q err=%v, want ErrEnrollmentDisabled", credential, err)
		}
		local, err := data.Enrollment(ctx, host)
		if err != nil || local.DisabledAt == nil || local.EnrollmentRevision != "1" {
			t.Fatalf("refused re-enable changed enrollment: %+v err=%v", local, err)
		}
		if recorded, err := data.Operation(ctx, "enroll-future"); err != nil || recorded.Outcome != store.OperationRefused || recorded.Reason != "host_removed" {
			t.Fatalf("re-enable refusal operation = %+v err=%v", recorded, err)
		}
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "3", "enroll-next", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "3" {
			t.Fatalf("newer re-enable = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})

	t.Run("normal higher re-add allowed", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-normal-readd"
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
		target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
		if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-current", &target1, now); err != nil {
			t.Fatalf("disable gen1: %v", err)
		}
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-readd", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "2" {
			t.Fatalf("normal higher re-add = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})

	t.Run("legacy bodyless tombstone does not block normal re-add", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-bodyless"
		enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
		if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-bodyless", nil, now); err != nil {
			t.Fatalf("bodyless remove: %v", err)
		}
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-readd", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "2" {
			t.Fatalf("re-add after bodyless removal = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})

	t.Run("legacy bodyless foreign tombstone does not block normal insert", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-bodyless-foreign"
		if err := data.RecordForeignHostRemoval(ctx, host, "rm-bodyless", nil, now); err != nil {
			t.Fatalf("record bodyless foreign tombstone: %v", err)
		}
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-readd", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "2" {
			t.Fatalf("normal insert after bodyless foreign tombstone = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})

	t.Run("explicit tombstone is workspace scoped", func(t *testing.T) {
		data, _ := storetest.NewSQLite(t)
		const host = "host-tombstone-other-workspace"
		if err := data.RecordForeignHostRemoval(ctx, host, "rm-other", &store.RemovalTarget{
			WorkspaceID: "workspace-other", EnrollmentOperationID: "enroll-future", EnrollmentRevision: "2",
		}, now); err != nil {
			t.Fatalf("record other-workspace tombstone: %v", err)
		}
		if enrollment, credential, committedNow, err := attemptEnroll(ctx, data, workspace, host, "2", "enroll-future", now); err != nil ||
			credential == "" || !committedNow || enrollment.EnrollmentRevision != "2" {
			t.Fatalf("workspace-scoped insert = %+v credential=%q committed=%v err=%v", enrollment, credential, committedNow, err)
		}
	})
}
