package blocks

import (
	"context"
	"errors"
	"log/slog"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeBlockStore struct {
	blocks       []store.WorkspaceBlock
	devices      map[string][]string
	sessions     map[string][]string
	active       map[string]store.WorkspaceBlock
	workspace    string
	applied      []store.WorkspaceBlock
	applyErr     error
	loadErr      error
	deviceErr    error
	sessionErr   error
	dropErr      error
	activeErr    error
	workspaceErr error
	dropped      []time.Time
	drops        int
}

func (f *fakeBlockStore) ApplyWorkspaceBlock(_ context.Context, block store.WorkspaceBlock) (bool, error) {
	if f.applyErr != nil {
		return false, f.applyErr
	}
	f.applied = append(f.applied, block)
	return true, nil
}

func (f *fakeBlockStore) WorkspaceBlocks(context.Context) ([]store.WorkspaceBlock, error) {
	if f.loadErr != nil {
		return nil, f.loadErr
	}
	return f.blocks, nil
}

func (f *fakeBlockStore) DropExpiredWorkspaceBlocks(_ context.Context, now time.Time) (int64, error) {
	if f.dropErr != nil {
		return 0, f.dropErr
	}
	f.dropped = append(f.dropped, now)
	f.drops++
	return 0, nil
}

func (f *fakeBlockStore) ActiveWorkspaceBlock(_ context.Context, workspace, meter string, _ time.Time) (store.WorkspaceBlock, bool, error) {
	if f.activeErr != nil {
		return store.WorkspaceBlock{}, false, f.activeErr
	}
	block, ok := f.active[workspace+"/"+meter]
	return block, ok, nil
}

func (f *fakeBlockStore) ActiveWorkspaceDeviceIDs(_ context.Context, workspace string) ([]string, error) {
	if f.deviceErr != nil {
		return nil, f.deviceErr
	}
	return f.devices[workspace], nil
}

func (f *fakeBlockStore) ActiveWorkspaceSessionIDs(_ context.Context, workspace string, _ time.Time) ([]string, error) {
	if f.sessionErr != nil {
		return nil, f.sessionErr
	}
	return f.sessions[workspace], nil
}

func (f *fakeBlockStore) WorkspaceForDevice(_ context.Context, _, _ string) (string, error) {
	if f.workspaceErr != nil {
		return "", f.workspaceErr
	}
	return f.workspace, nil
}

type fakeBlockSnapshot struct {
	devices  map[string]time.Time
	sessions map[string]time.Time
}

type fakeBlockGate struct {
	snapshots []fakeBlockSnapshot
	kicks     []string
}

func (f *fakeBlockGate) ReplaceBlocks(devices, sessions map[string]time.Time) {
	devCopy := make(map[string]time.Time, len(devices))
	for k, v := range devices {
		devCopy[k] = v
	}
	sessCopy := make(map[string]time.Time, len(sessions))
	for k, v := range sessions {
		sessCopy[k] = v
	}
	f.snapshots = append(f.snapshots, fakeBlockSnapshot{devices: devCopy, sessions: sessCopy})
}

func (f *fakeBlockGate) KickQuotaDevice(deviceID string) int {
	f.kicks = append(f.kicks, "device:"+deviceID)
	return 1
}

func (f *fakeBlockGate) KickQuotaSession(sessionID string) int {
	f.kicks = append(f.kicks, "session:"+sessionID)
	return 1
}

func (f *fakeBlockGate) last() fakeBlockSnapshot {
	return f.snapshots[len(f.snapshots)-1]
}

func blockCommand(workspace, meter string, blocked bool, until time.Time, revision uint64) BlockUpdate {
	return BlockUpdate{
		WorkspaceID: workspace,
		Meter:       meter,
		Blocked:     blocked,
		Reason:      "quota_exhausted",
		UntilUnixMs: until.UnixMilli(),
		Revision:    revision,
	}
}

func testEnforcer(t *testing.T, blocks *fakeBlockStore, gate *fakeBlockGate, now *time.Time) *Enforcer {
	t.Helper()
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: time.Hour}, blocks, gate, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return *now }
	return enforcer
}

func TestBlockHandlerPersistsAndWakesWithoutRelayWork(t *testing.T) {
	blocks := &fakeBlockStore{}
	notified := 0
	handler, err := NewBlockHandler(blocks, func() { notified++ })
	if err != nil {
		t.Fatal(err)
	}
	until := time.UnixMilli(1_900_000_000_000).UTC()
	if err := handler.Apply(context.Background(), blockCommand("ws-1", "relay", true, until, 9)); err != nil {
		t.Fatal(err)
	}
	if notified != 1 {
		t.Fatalf("notified = %d", notified)
	}
	if len(blocks.applied) != 1 {
		t.Fatalf("applied = %#v", blocks.applied)
	}
	got := blocks.applied[0]
	if got.WorkspaceID != "ws-1" || got.Meter != "relay" || !got.Blocked ||
		!got.Until.Equal(until) || got.Revision != 9 || got.Reason != "quota_exhausted" {
		t.Fatalf("applied block = %#v", got)
	}
}

func TestBlockHandlerUsesCommandRevisionAndTruncatesReason(t *testing.T) {
	blocks := &fakeBlockStore{}
	handler, _ := NewBlockHandler(blocks, nil)
	command := blockCommand("ws-1", "object", true, time.UnixMilli(1).UTC(), 7)
	command.Reason = strings.Repeat("r", maxBlockReasonBytes+20)
	if err := handler.Apply(context.Background(), command); err != nil {
		t.Fatal(err)
	}
	got := blocks.applied[0]
	if got.Revision != 7 || len(got.Reason) != maxBlockReasonBytes {
		t.Fatalf("applied = %#v", got)
	}
}

func TestBlockHandlerTruncatesReasonOnAUTF8Boundary(t *testing.T) {
	blocks := &fakeBlockStore{}
	handler, _ := NewBlockHandler(blocks, nil)
	command := blockCommand("ws-1", "relay", true, time.UnixMilli(1).UTC(), 2)
	command.Reason = strings.Repeat("a", maxBlockReasonBytes-1) + "é"
	if err := handler.Apply(context.Background(), command); err != nil {
		t.Fatal(err)
	}
	got := blocks.applied[0]
	if !utf8.ValidString(got.Reason) {
		t.Fatalf("truncated reason is not valid UTF-8: %q", got.Reason)
	}
	if len(got.Reason) > maxBlockReasonBytes {
		t.Fatalf("reason has %d bytes", len(got.Reason))
	}
}

func TestBlockHandlerRejectsMalformedCommands(t *testing.T) {
	handler, _ := NewBlockHandler(&fakeBlockStore{}, nil)
	until := time.UnixMilli(1_900_000_000_000).UTC()
	bad := []BlockUpdate{
		{Revision: 1},
		blockCommand("", "relay", true, until, 1),
		blockCommand("ws-1", "cpu", true, until, 1),
		blockCommand("ws-1", "relay", true, until, 0),
		blockCommand("ws-1", "relay", true, time.Time{}, 1),
	}
	for _, command := range bad {
		if err := handler.Apply(context.Background(), command); err == nil {
			t.Fatalf("accepted malformed command %#v", command)
		}
	}
	if _, err := NewBlockHandler(nil, nil); err == nil {
		t.Fatal("nil applier accepted")
	}
}

func TestEnforcerPushesSetAndKicksDeviceAndSessionOnly(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{
			{WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5},
			{WorkspaceID: "ws-2", Meter: "object", Blocked: true, Until: until, Revision: 6},
		},
		devices:  map[string][]string{"ws-1": {"d2", "d1"}},
		sessions: map[string][]string{"ws-1": {"s1"}},
	}
	gate := &fakeBlockGate{}
	enforcer := testEnforcer(t, blocks, gate, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(gate.snapshots) != 1 {
		t.Fatalf("snapshots = %#v", gate.snapshots)
	}
	snap := gate.last()
	if !snap.devices["d1"].Equal(until) || !snap.devices["d2"].Equal(until) || len(snap.devices) != 2 {
		t.Fatalf("blocked devices = %#v", snap.devices)
	}
	if !snap.sessions["s1"].Equal(until) || len(snap.sessions) != 1 {
		t.Fatalf("blocked sessions = %#v", snap.sessions)
	}
	wantKicks := []string{"device:d1", "device:d2", "session:s1"}
	if strings.Join(gate.kicks, ",") != strings.Join(wantKicks, ",") {
		t.Fatalf("kicks = %#v", gate.kicks)
	}
	for _, kick := range gate.kicks {
		if strings.HasPrefix(kick, "host:") {
			t.Fatalf("host kicked: %s", kick)
		}
	}

	// A steady tick does not re-kick, but a new Device is picked up and kicked
	// promptly even though the block revision did not change.
	blocks.devices["ws-1"] = []string{"d1", "d2", "d3"}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if !gate.last().devices["d3"].Equal(until) {
		t.Fatalf("new device missing from gate = %#v", gate.last().devices)
	}
	if len(gate.kicks) != 4 || gate.kicks[3] != "device:d3" {
		t.Fatalf("new device kick = %#v", gate.kicks)
	}
}

func TestEnforcerClearsLiftedBlocks(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	gate := &fakeBlockGate{}
	enforcer := testEnforcer(t, blocks, gate, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	blocks.blocks = []store.WorkspaceBlock{{
		WorkspaceID: "ws-1", Meter: "relay", Blocked: false, Revision: 7,
	}}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(gate.last().devices) != 0 || len(gate.last().sessions) != 0 {
		t.Fatalf("lifted block left entries = %#v", gate.last())
	}
	if len(gate.kicks) != 1 {
		t.Fatalf("lift kicked again: %#v", gate.kicks)
	}
}

func TestEnforcerExpiresLocallyAndDropsExpiredRows(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Minute)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	gate := &fakeBlockGate{}
	enforcer := testEnforcer(t, blocks, gate, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	now = until.Add(time.Second)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(gate.last().devices) != 0 {
		t.Fatalf("expired block remained = %#v", gate.last())
	}
	if blocks.drops != 2 {
		t.Fatalf("drop calls = %d", blocks.drops)
	}
	if enforcer.kicked["ws-1"].devices != nil {
		t.Fatalf("kick state was not pruned: %#v", enforcer.kicked)
	}
}

func TestEnforcerReportsLoadFailures(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: now.Add(time.Hour), Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	gate := &fakeBlockGate{}
	enforcer := testEnforcer(t, blocks, gate, &now)
	blocks.loadErr = errors.New("sqlite")
	if err := enforcer.Reconcile(context.Background()); err == nil {
		t.Fatal("load failure was ignored")
	}
	blocks.loadErr = nil
	blocks.deviceErr = errors.New("devices")
	if err := enforcer.Reconcile(context.Background()); err == nil {
		t.Fatal("device failure was ignored")
	}
	blocks.deviceErr = nil
	blocks.sessionErr = errors.New("sessions")
	if err := enforcer.Reconcile(context.Background()); err == nil {
		t.Fatal("session failure was ignored")
	}
	blocks.sessionErr = nil
	blocks.dropErr = errors.New("drop")
	if err := enforcer.Reconcile(context.Background()); err == nil {
		t.Fatal("drop failure was ignored")
	}
}

func TestEnforcerRelayBlockFailsOpenForMissingState(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	blocks := &fakeBlockStore{
		workspace: "ws-1",
		active: map[string]store.WorkspaceBlock{
			"ws-1/relay": {WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5},
		},
	}
	enforcer := testEnforcer(t, blocks, &fakeBlockGate{}, &now)
	resetAt, blocked, err := enforcer.RelayBlock(context.Background(), "d1", "h1")
	if err != nil || !blocked || !resetAt.Equal(until) {
		t.Fatalf("relay block = %s, %v, %v", resetAt, blocked, err)
	}
	if _, blocked, err := enforcer.RelayBlock(context.Background(), "", "h1"); err != nil || blocked {
		t.Fatalf("empty device = %v, %v", blocked, err)
	}
	blocks.workspaceErr = store.ErrNotFound
	if _, blocked, err := enforcer.RelayBlock(context.Background(), "d1", ""); err != nil || blocked {
		t.Fatalf("unknown device = %v, %v", blocked, err)
	}
	blocks.workspaceErr = errors.New("store")
	if _, _, err := enforcer.RelayBlock(context.Background(), "d1", ""); err == nil {
		t.Fatal("workspace error was hidden")
	}
	blocks.workspaceErr = nil
	blocks.activeErr = errors.New("active")
	if _, _, err := enforcer.RelayBlock(context.Background(), "d1", ""); err == nil {
		t.Fatal("active error was hidden")
	}
	blocks.activeErr = nil
	delete(blocks.active, "ws-1/relay")
	if _, blocked, err := enforcer.RelayBlock(context.Background(), "d1", ""); err != nil || blocked {
		t.Fatalf("absent block = %v, %v", blocked, err)
	}
}

func TestEnforcerRunReconcilesAndStops(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: now.Add(time.Hour), Revision: 5,
		}},
	}
	gate := &fakeBlockGate{}
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: 5 * time.Millisecond}, blocks, gate,
		slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return now }
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- enforcer.Run(ctx) }()
	deadline := time.Now().Add(time.Second)
	for !enforcer.Ready() && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	if !enforcer.Ready() {
		cancel()
		t.Fatal("enforcer never became ready")
	}
	enforcer.Notify()
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("Run did not stop")
	}
}

func TestEnforcerValidation(t *testing.T) {
	if _, err := NewEnforcer(EnforcerConfig{}, nil, &fakeBlockGate{}, nil); err == nil {
		t.Fatal("nil store accepted")
	}
	if _, err := NewEnforcer(EnforcerConfig{}, &fakeBlockStore{}, nil, nil); err == nil {
		t.Fatal("nil gate accepted")
	}
	enforcer, err := NewEnforcer(EnforcerConfig{}, &fakeBlockStore{}, &fakeBlockGate{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if enforcer.tick != DefaultBlockTick {
		t.Fatalf("tick = %s", enforcer.tick)
	}
	var nilEnforcer *Enforcer
	nilEnforcer.Notify()
	if nilEnforcer.Ready() {
		t.Fatal("nil enforcer is ready")
	}
	if err := nilEnforcer.Run(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := nilEnforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, blocked, err := nilEnforcer.RelayBlock(context.Background(), "d1", "h1"); err != nil || blocked {
		t.Fatalf("nil relay block = %v, %v", blocked, err)
	}
}

func TestEnforcerKeepsTheLongestBlockForADeviceInTwoWorkspaces(t *testing.T) {
	now := time.Date(2027, time.January, 10, 0, 0, 0, 0, time.UTC)
	earlier := now.Add(10 * 24 * time.Hour)
	later := now.Add(20 * 24 * time.Hour)
	store := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{
			{WorkspaceID: "ws-1", Meter: meter.RelayMeter, Blocked: true, Until: earlier, Revision: 10},
			{WorkspaceID: "ws-2", Meter: meter.RelayMeter, Blocked: true, Until: later, Revision: 12},
		},
		devices: map[string][]string{"ws-1": {"d1"}, "ws-2": {"d1"}},
	}
	gate := &fakeBlockGate{}
	enforcer, err := NewEnforcer(EnforcerConfig{}, store, gate, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return now }
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := gate.last().devices["d1"]; !got.Equal(later) {
		t.Fatalf("device deadline = %s, want %s", got, later)
	}

	// ws-1 lifts; ws-2 still blocks the same Device. The principal must stay.
	store.blocks = store.blocks[1:]
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := gate.last().devices["d1"]; !got.Equal(later) {
		t.Fatalf("lifted ws-1 cleared a Device still blocked by ws-2: %s", got)
	}
}
