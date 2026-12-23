package external_test

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/revocations"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	_ "modernc.org/sqlite"
)

// flakyHostEnforcer fails enforcement while fail is set, modelling a node whose
// durable removal committed but whose live WebSocket fence was unavailable
// (the revocation cursor is therefore left unadvanced and retried later).
type flakyHostEnforcer struct {
	mu     sync.Mutex
	fail   bool
	scopes []store.RevocationScope
}

func (f *flakyHostEnforcer) DisableHostScope(_ context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.scopes = append(f.scopes, scope)
	if f.fail {
		return store.EnforcementReceipt{}, errors.New("websocket transport unavailable")
	}
	return store.EnforcementReceipt{}, nil
}

func (f *flakyHostEnforcer) setFail(fail bool) {
	f.mu.Lock()
	f.fail = fail
	f.mu.Unlock()
}

// hostRemovedEntry returns one Central host_removed revocation-log entry that
// freezes the given enrollment generation.
func hostRemovedEntry(seq int, operationID, workspace, host, enrollmentOperation, enrollmentRevision string) map[string]any {
	return map[string]any{
		"seq": seq, "kind": "host_removed", "targetId": host,
		"payload": map[string]any{
			"operationId": operationID,
			"target": map[string]any{
				"workspace_id":            workspace,
				"host_id":                 host,
				"enrollment_operation_id": enrollmentOperation,
				"enrollment_revision":     enrollmentRevision,
			},
		},
	}
}

// hostRemovedEntries returns a one-entry page for a removal operation.
func hostRemovedEntries(workspace, host, enrollmentOperation, enrollmentRevision string) []map[string]any {
	return []map[string]any{hostRemovedEntry(1, "rm-op-1", workspace, host, enrollmentOperation, enrollmentRevision)}
}

// syncRevocationLog runs one revocation client sync against a fixed page. A
// fresh client models a restarted node sharing the same durable store.
func syncRevocationLog(
	t *testing.T,
	ctx context.Context,
	data *store.Store,
	service *external.Service,
	entries []map[string]any,
	now time.Time,
) (*revocations.Client, error) {
	t.Helper()
	var next int64
	for _, entry := range entries {
		if seq, ok := entry["seq"].(int); ok && int64(seq) > next {
			next = int64(seq)
		}
	}
	if next == 0 {
		next = 1
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/revocations" {
			http.NotFound(w, r)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries, "next": next})
	}))
	t.Cleanup(server.Close)
	client, err := revocations.New(ctx, revocations.Config{
		BaseURL: server.URL, Token: "node-token", NodeID: "node-a",
		Now: func() time.Time { return now },
	}, data, nil, nil)
	if err != nil {
		t.Fatalf("revocation client: %v", err)
	}
	client.SetCommandApplier(service, nil)
	return client, client.Sync(ctx)
}

// A node that first observes a host_removed entry after the Host was re-added
// under a strictly higher enrollment revision must not stall its revocation
// cursor. The removal targets a superseded generation; applying it to the
// current enrollment would undo an approved re-add, and returning a target
// mismatch would keep the cursor (and freshness) stale forever, failing the
// node closed for every managed login. The old generation stays fenced as a
// tombstone so a delayed bootstrap for it is still refused.
func TestHostRemovedLogEntryForSupersededGenerationDoesNotStallAfterReAdd(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-readd-stale-target"
	// The re-add landed on this node before its revocation cursor caught up
	// with the earlier removal of generation 1.
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now)

	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	client, err := syncRevocationLog(t, ctx, data, service,
		hostRemovedEntries(workspace, host, "enroll-original", "1"), now.Add(time.Second))
	if err != nil {
		t.Fatalf("stale host_removed stalled the revocation cursor: %v", err)
	}

	current, err := data.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("load re-added enrollment: %v", err)
	}
	if current.DisabledAt != nil || current.State != "enrollment_ready" ||
		current.EnrollmentRevision != "2" || current.OperationID != "enroll-readd" {
		t.Fatalf("stale removal changed the re-added Host: %+v", current)
	}
	seq, syncedAt, err := data.RevocationCursor(ctx)
	if err != nil {
		t.Fatalf("read revocation cursor: %v", err)
	}
	if seq != 1 || syncedAt.IsZero() || !client.Fresh(now.Add(time.Second)) {
		t.Fatalf("revocation cursor = seq %d syncedAt %v fresh=%v, want seq 1 and a fresh cursor",
			seq, syncedAt, client.Fresh(now.Add(time.Second)))
	}
	// The removed generation is still fenced for any delayed target bootstrap,
	// while the newer re-add stays allowed.
	for _, tc := range []struct {
		name      string
		operation string
		revision  string
		covered   bool
	}{
		{name: "same operation and revision", operation: "enroll-original", revision: "1", covered: true},
		{name: "equal revision different operation", operation: "enroll-other", revision: "1", covered: true},
		{name: "lower revision", operation: "enroll-other", revision: "0", covered: true},
		{name: "newer re-add", operation: "enroll-readd", revision: "2", covered: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			covered, err := data.TargetBootstrapRemovalCover(ctx, host, tc.operation, tc.revision)
			if err != nil || covered != tc.covered {
				t.Fatalf("coverage = %v, %v; want %v", covered, err, tc.covered)
			}
		})
	}
}

// A retry after a partial removal success (durable disable committed, live
// enforcement failed, cursor unadvanced) can arrive after the Host was
// re-added under a higher generation. The retry must complete the old
// removal's fence without disabling the re-added Host and without wedging the
// revocation cursor.
func TestHostRemovedRetryAfterPartialSuccessSurvivesReAdd(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-readd-partial", "device-readd"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	if err := data.CreatePairedDevice(ctx, host, device, "fingerprint-old",
		bytes.Repeat([]byte{8}, 32), now); err != nil {
		t.Fatalf("create old-key grant: %v", err)
	}
	enforcer := &flakyHostEnforcer{fail: true}
	deps := externalDependencies(external.Trust{}, data, "")
	deps.HostEnforcer = enforcer
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	entries := hostRemovedEntries(workspace, host, "enroll-original", "1")

	// First sync: the durable removal commits, but enforcement fails so the
	// page and ledger mark are not recorded.
	if _, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second)); !errors.Is(err, external.ErrEnforcementUnavailable) {
		t.Fatalf("partial removal sync error = %v, want %v", err, external.ErrEnforcementUnavailable)
	}
	removed, err := data.Enrollment(ctx, host)
	if err != nil || removed.DisabledAt == nil || removed.State != "enrollment_disabled" {
		t.Fatalf("durable partial removal = %+v err=%v, want disabled gen1", removed, err)
	}
	if active, err := data.HasActiveGrant(ctx, host, device); err != nil || active {
		t.Fatalf("grant after partial removal = active %v err=%v, want revoked", active, err)
	}
	if seq, _, err := data.RevocationCursor(ctx); err != nil || seq != 0 {
		t.Fatalf("cursor after failed enforcement = %d err=%v, want 0", seq, err)
	}

	// The Host is re-added under a strictly higher revision before the retry.
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(2*time.Second))
	enforcer.setFail(false)
	client, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(3*time.Second))
	if err != nil {
		t.Fatalf("retry after re-add stalled the revocation cursor: %v", err)
	}
	current, err := data.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("load re-added enrollment: %v", err)
	}
	if current.DisabledAt != nil || current.State != "enrollment_ready" ||
		current.EnrollmentRevision != "2" || current.OperationID != "enroll-readd" {
		t.Fatalf("retry changed the re-added Host: %+v", current)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(3*time.Second)) {
		t.Fatalf("revocation cursor after retry = seq %d syncedAt %v fresh=%v err=%v",
			seq, syncedAt, client.Fresh(now.Add(3*time.Second)), err)
	}
	if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-original", "1"); err != nil || !covered {
		t.Fatalf("superseded generation tombstone coverage = %v, %v; want true", covered, err)
	}
}

// The superseded-generation rule must stay narrow: a removal whose target
// cannot be proven older than the current enrollment (another workspace, an
// equal revision, a same-operation revision bump, or a malformed revision)
// remains a real divergence that stalls the cursor instead of being silently
// reported as applied. A strictly newer target under a different operation is
// handled by the future-tombstone tests, not as a divergence.
func TestHostRemovedLogEntryWithUnprovenSupersessionStillStalls(t *testing.T) {
	for _, tc := range []struct {
		name      string
		workspace string
		revision  string
		operation string
	}{
		{name: "other workspace", workspace: "workspace-other", revision: "1", operation: "enroll-original"},
		{name: "equal revision", workspace: "workspace", revision: "2", operation: "enroll-original"},
		{name: "newer target other workspace", workspace: "workspace-other", revision: "3", operation: "enroll-future"},
		{name: "newer target unparseable revision", workspace: "workspace", revision: "rev-3", operation: "enroll-future"},
		{name: "same operation lower revision", workspace: "workspace", revision: "1", operation: "enroll-current"},
		{name: "same operation higher revision", workspace: "workspace", revision: "3", operation: "enroll-current"},
		{name: "missing target operation", workspace: "workspace", revision: "1", operation: ""},
		{name: "legacy unparseable revision", workspace: "workspace", revision: "rev-1", operation: "enroll-original"},
		{name: "legacy zero revision", workspace: "workspace", revision: "0", operation: "enroll-original"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			data, _ := storetest.NewSQLite(t)
			now := time.Now().UTC()
			const host = "host-divergent-target"
			enrollIntegrationHost(t, data, "workspace", host, "2", "enroll-current", now)

			deps := externalDependencies(external.Trust{}, data, "")
			service, err := external.New(deps)
			if err != nil {
				t.Fatalf("external service: %v", err)
			}
			entries := hostRemovedEntries(tc.workspace, host, tc.operation, tc.revision)
			if _, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second)); err == nil {
				t.Fatalf("divergent host_removed target was reported applied")
			}
			current, err := data.Enrollment(ctx, host)
			if err != nil || current.DisabledAt != nil || current.State != "enrollment_ready" ||
				current.EnrollmentRevision != "2" || current.OperationID != "enroll-current" {
				t.Fatalf("divergent removal changed the current enrollment: %+v err=%v", current, err)
			}
			if seq, _, err := data.RevocationCursor(ctx); err != nil || seq != 0 {
				t.Fatalf("cursor after divergent target = %d err=%v, want 0 (fail closed)", seq, err)
			}
			if covered, err := data.TargetBootstrapRemovalCover(ctx, host, tc.operation, tc.revision); err != nil || covered {
				t.Fatalf("divergent target recorded tombstone coverage = %v, %v; want false", covered, err)
			}
		})
	}
}

func tombstoneCount(t *testing.T, sqlitePath, operationID string) int {
	t.Helper()
	raw, err := sql.Open("sqlite", sqlitePath)
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	defer func() { _ = raw.Close() }()
	var count int
	if err := raw.QueryRow(`SELECT count(*) FROM external_foreign_host_removals WHERE removal_operation_id = ?1`,
		operationID).Scan(&count); err != nil {
		t.Fatalf("count foreign tombstones: %v", err)
	}
	return count
}

// racingTombstoneStore runs a hook after a foreign tombstone write so a test
// can deterministically model a newer re-add committing between the initial
// not-found removal result and the post-tombstone retry.
type racingTombstoneStore struct {
	*store.Store
	afterTombstone func()
}

func (r *racingTombstoneStore) RecordForeignHostRemoval(ctx context.Context, hostID, removalOperationID string, target *store.RemovalTarget, at time.Time) error {
	if err := r.Store.RecordForeignHostRemoval(ctx, hostID, removalOperationID, target, at); err != nil {
		return err
	}
	if r.afterTombstone != nil {
		r.afterTombstone()
	}
	return nil
}

// A newer re-add can commit between the initial not-found removal result and
// the post-tombstone retry. That retry's target mismatch is the same
// superseded-generation case and must not stall the cursor either.
func TestHostRemovedRetryAfterForeignTombstoneSurvivesRacingReadAdd(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-readd-after-tombstone"
	racing := &racingTombstoneStore{Store: data}
	var once sync.Once
	racing.afterTombstone = func() {
		once.Do(func() {
			enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(time.Second))
		})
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
		t.Fatalf("racing re-add after tombstone stalled the revocation cursor: %v", err)
	}
	current, err := data.Enrollment(ctx, host)
	if err != nil || current.DisabledAt != nil || current.State != "enrollment_ready" ||
		current.EnrollmentRevision != "2" || current.OperationID != "enroll-readd" {
		t.Fatalf("racing re-add was changed by the old removal: %+v err=%v", current, err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(2*time.Second)) {
		t.Fatalf("cursor after racing re-add = seq %d syncedAt %v fresh=%v err=%v",
			seq, syncedAt, client.Fresh(now.Add(2*time.Second)), err)
	}
	if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-original", "1"); err != nil || !covered {
		t.Fatalf("superseded generation coverage = %v, %v; want true", covered, err)
	}
}

// A late old-generation host_removed entry that arrives after the Host was
// re-added and removed again must be tombstoned for the old generation without
// overwriting the newer removal row or its enforced receipt.
func TestHostRemovedOldEntryDoesNotOverwriteNewerRemovalRow(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-readd-newer-removal"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-op-gen1", &target1, now); err != nil {
		t.Fatalf("remove gen1: %v", err)
	}
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(time.Second))

	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	newer := []map[string]any{hostRemovedEntry(1, "rm-op-new", workspace, host, "enroll-readd", "2")}
	if _, err := syncRevocationLog(t, ctx, data, service, newer, now.Add(2*time.Second)); err != nil {
		t.Fatalf("remove re-added Host: %v", err)
	}
	before, err := data.Enrollment(ctx, host)
	if err != nil || before.RemovalOperationID != "rm-op-new" || before.RemovalState != "enforced" {
		t.Fatalf("newer removal state = %+v err=%v, want rm-op-new enforced", before, err)
	}

	// The older generation's removal arrives late, after the newer row exists.
	late := append(append([]map[string]any(nil), newer...),
		hostRemovedEntry(2, "rm-op-older", workspace, host, "enroll-original", "1"))
	client, err := syncRevocationLog(t, ctx, data, service, late, now.Add(3*time.Second))
	if err != nil {
		t.Fatalf("late old-generation removal stalled the cursor: %v", err)
	}
	after, err := data.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("load enrollment after late old removal: %v", err)
	}
	if after.DisabledAt == nil || after.State != "enrollment_disabled" ||
		after.EnrollmentRevision != "2" || after.RemovalOperationID != "rm-op-new" ||
		after.RemovalState != "enforced" {
		t.Fatalf("late old removal overwrote the newer removal row: %+v", after)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 2 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(3*time.Second)) {
		t.Fatalf("cursor after late old removal = seq %d syncedAt %v fresh=%v err=%v",
			seq, syncedAt, client.Fresh(now.Add(3*time.Second)), err)
	}
	if count := tombstoneCount(t, db.SQLitePath, "rm-op-older"); count != 1 {
		t.Fatalf("old-generation tombstones = %d, want 1", count)
	}
}

// A divergent entry that reuses the newer removal operation id for the old
// generation must fail closed: the superseded-generation branch may not mask
// the operation conflict or modify the recorded newer removal.
func TestHostRemovedDivergentOperationIDCannotBeSwallowed(t *testing.T) {
	ctx := context.Background()
	data, db := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host, device = "workspace", "host-readd-divergent-op", "device-readd"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	if err := data.CreatePairedDevice(ctx, host, device, "fingerprint-old",
		bytes.Repeat([]byte{8}, 32), now); err != nil {
		t.Fatalf("create old-key grant: %v", err)
	}
	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	first := []map[string]any{hostRemovedEntry(1, "rm-op-old", workspace, host, "enroll-original", "1")}
	if _, err := syncRevocationLog(t, ctx, data, service, first, now.Add(time.Second)); err != nil {
		t.Fatalf("remove gen1: %v", err)
	}
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(2*time.Second))
	second := append(append([]map[string]any(nil), first...),
		hostRemovedEntry(2, "rm-op-new", workspace, host, "enroll-readd", "2"))
	if _, err := syncRevocationLog(t, ctx, data, service, second, now.Add(3*time.Second)); err != nil {
		t.Fatalf("remove gen2: %v", err)
	}
	before, err := data.Enrollment(ctx, host)
	if err != nil || before.RemovalOperationID != "rm-op-new" || before.RemovalState != "enforced" {
		t.Fatalf("newer removal state = %+v err=%v, want rm-op-new enforced", before, err)
	}

	// Divergent entry: same operation id as the enforced gen2 removal, but an
	// old-generation target that would otherwise look superseded.
	divergent := append(append([]map[string]any(nil), second...),
		hostRemovedEntry(3, "rm-op-new", workspace, host, "enroll-original", "1"))
	if _, err := syncRevocationLog(t, ctx, data, service, divergent, now.Add(4*time.Second)); err == nil {
		t.Fatal("divergent host_removed operation was reported applied")
	}
	after, err := data.Enrollment(ctx, host)
	if err != nil {
		t.Fatalf("load enrollment after divergent removal: %v", err)
	}
	if after.DisabledAt == nil || after.State != "enrollment_disabled" ||
		after.EnrollmentRevision != "2" || after.RemovalOperationID != "rm-op-new" ||
		after.RemovalState != "enforced" {
		t.Fatalf("divergent removal changed the newer removal row: %+v", after)
	}
	if seq, _, err := data.RevocationCursor(ctx); err != nil || seq != 2 {
		t.Fatalf("cursor after divergent removal = %d err=%v, want 2 (fail closed)", seq, err)
	}
	if count := tombstoneCount(t, db.SQLitePath, "rm-op-new"); count != 0 {
		t.Fatalf("divergent tombstone rows = %d, want 0", count)
	}
}

// A local removal must not bind a removal operation id to a target different
// from an existing tombstone for that same operation. The insert is suppressed
// and the page fails closed without mutating the current enrollment.
func TestHostRemovedOperationIDBoundToTombstoneRejectsDifferentTarget(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-tombstone-conflict"
	target1 := store.RemovalTarget{WorkspaceID: workspace, EnrollmentOperationID: "enroll-original", EnrollmentRevision: "1"}
	if err := data.RecordForeignHostRemoval(ctx, host, "rm-op-shared", &target1, now); err != nil {
		t.Fatalf("record foreign tombstone: %v", err)
	}
	enrollIntegrationHost(t, data, workspace, host, "2", "enroll-readd", now.Add(time.Second))

	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	entries := []map[string]any{hostRemovedEntry(1, "rm-op-shared", workspace, host, "enroll-readd", "2")}
	if _, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(2*time.Second)); err == nil {
		t.Fatal("removal reusing a tombstoned operation id for another target was reported applied")
	}
	current, err := data.Enrollment(ctx, host)
	if err != nil || current.DisabledAt != nil || current.State != "enrollment_ready" ||
		current.EnrollmentRevision != "2" || current.OperationID != "enroll-readd" {
		t.Fatalf("tombstone operation conflict changed the re-added Host: %+v err=%v", current, err)
	}
	if seq, _, err := data.RevocationCursor(ctx); err != nil || seq != 0 {
		t.Fatalf("cursor after operation conflict = %d err=%v, want 0 (fail closed)", seq, err)
	}
	if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-original", "1"); err != nil || !covered {
		t.Fatalf("original tombstone coverage = %v, %v; want true", covered, err)
	}
	if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-readd", "2"); err != nil || covered {
		t.Fatalf("re-add coverage = %v, %v; want false", covered, err)
	}
}

// A legacy bodyless host_removed entry has no target to compare. Replaying it
// after the locally removed Host was evicted must still advance the cursor and
// write a fail-closed tombstone rather than conflict with the local removal
// row for the same operation.
func TestHostRemovedLegacyBodylessReplayAfterEvictionStillApplies(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC()
	const workspace, host = "workspace", "host-legacy-bodyless-replay"
	enrollIntegrationHost(t, data, workspace, host, "1", "enroll-original", now)
	if _, err := data.DisableEnrollmentWithTarget(ctx, host, "rm-op-legacy", nil, now); err != nil {
		t.Fatalf("legacy local removal: %v", err)
	}
	if evicted, err := data.EvictEnrollments(ctx, []string{host}); err != nil || evicted != 1 {
		t.Fatalf("evict enrollment = %d err=%v, want 1", evicted, err)
	}

	deps := externalDependencies(external.Trust{}, data, "")
	service, err := external.New(deps)
	if err != nil {
		t.Fatalf("external service: %v", err)
	}
	entries := []map[string]any{{
		"seq": 1, "kind": "host_removed", "targetId": host,
		"payload": map[string]any{"operationId": "rm-op-legacy"},
	}}
	client, err := syncRevocationLog(t, ctx, data, service, entries, now.Add(time.Second))
	if err != nil {
		t.Fatalf("legacy bodyless replay stalled the cursor: %v", err)
	}
	if seq, syncedAt, err := data.RevocationCursor(ctx); err != nil || seq != 1 || syncedAt.IsZero() ||
		!client.Fresh(now.Add(time.Second)) {
		t.Fatalf("cursor after legacy replay = seq %d syncedAt %v fresh=%v err=%v",
			seq, syncedAt, client.Fresh(now.Add(time.Second)), err)
	}
	// A bodyless tombstone has no revision to prove a newer re-add and fences
	// every target bootstrap for that Host.
	if covered, err := data.TargetBootstrapRemovalCover(ctx, host, "enroll-any", "9"); err != nil || !covered {
		t.Fatalf("bodyless tombstone coverage = %v, %v; want true", covered, err)
	}
}
