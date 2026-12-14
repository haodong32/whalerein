package blocks

import (
	"context"
	"errors"
	"log/slog"
	"strconv"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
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

type fakeBlockCall struct {
	clear      bool
	principals []string
}

type fakeBlockBroker struct {
	calls   []fakeBlockCall
	kicks   []string
	epoch   string
	pushErr error
	kickErr error
}

func (f *fakeBlockBroker) PushBlockSet(_ context.Context, clear bool, principals []string) error {
	f.calls = append(f.calls, fakeBlockCall{clear: clear, principals: append([]string(nil), principals...)})
	return f.pushErr
}

func (f *fakeBlockBroker) KickPrincipal(_ context.Context, principal string) error {
	f.kicks = append(f.kicks, principal)
	return f.kickErr
}

func (f *fakeBlockBroker) BrokerEpoch() string { return f.epoch }

func blockCommand(workspace, meter string, blocked bool, until time.Time, revision uint64) accesssync.Command {
	return accesssync.Command{
		Kind: WorkspaceBlockKind, ResourceID: workspace + "/" + meter, Revision: revision,
		Payload: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_WorkspaceBlock{
			WorkspaceBlock: &whalereinv1.WorkspaceBlock{
				WorkspaceId: workspace, Meter: meter, Blocked: blocked,
				Reason: "quota_exhausted", UntilUnixMs: until.UnixMilli(), Revision: revision,
			},
		}},
	}
}

func testEnforcer(t *testing.T, blocks *fakeBlockStore, broker *fakeBlockBroker, now *time.Time) *Enforcer {
	t.Helper()
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: time.Hour}, blocks, broker, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return *now }
	return enforcer
}

func TestBlockHandlerPersistsAndWakesWithoutBrokerWork(t *testing.T) {
	blocks := &fakeBlockStore{}
	notified := 0
	handler, err := NewBlockHandler(blocks, func() { notified++ })
	if err != nil {
		t.Fatal(err)
	}
	until := time.UnixMilli(1_900_000_000_000).UTC()
	receipt, err := handler.Apply(context.Background(), blockCommand("ws-1", "relay", true, until, 9))
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Payload != nil {
		t.Fatalf("unexpected receipt payload: %v", receipt.Payload)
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
	command := blockCommand("ws-1", "object", true, time.UnixMilli(1).UTC(), 2)
	command.Payload.GetWorkspaceBlock().Reason = strings.Repeat("r", maxBlockReasonBytes+20)
	command.Revision = 7
	if _, err := handler.Apply(context.Background(), command); err != nil {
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
	command.Payload.GetWorkspaceBlock().Reason = strings.Repeat("a", maxBlockReasonBytes-1) + "é"
	if _, err := handler.Apply(context.Background(), command); err != nil {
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
	bad := []accesssync.Command{
		{Kind: WorkspaceBlockKind, Revision: 1},
		blockCommand("", "relay", true, until, 1),
		blockCommand("ws-1", "cpu", true, until, 1),
		blockCommand("ws-1", "relay", true, until, 0),
		blockCommand("ws-1", "relay", true, time.Time{}, 1),
	}
	for _, command := range bad {
		if payload := command.Payload.GetWorkspaceBlock(); payload != nil {
			payload.Revision = 0
		}
		if _, err := handler.Apply(context.Background(), command); err == nil {
			t.Fatalf("accepted malformed command %#v", command)
		}
	}
	if _, err := NewBlockHandler(nil, nil); err == nil {
		t.Fatal("nil applier accepted")
	}
	if _, err := handler.Apply(context.Background(), accesssync.Command{Payload: &whalereinv1.NodeSyncPayload{}}); err == nil {
		t.Fatal("missing payload accepted")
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
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(broker.calls) != 2 {
		t.Fatalf("calls = %#v", broker.calls)
	}
	if !broker.calls[0].clear || len(broker.calls[0].principals) != 0 {
		t.Fatalf("startup clear = %#v", broker.calls[0])
	}
	wantSet := []string{
		"principal device d1 1900003600000 5",
		"principal device d2 1900003600000 5",
		"principal session s1 1900003600000 5",
	}
	if broker.calls[1].clear || strings.Join(broker.calls[1].principals, "\n") != strings.Join(wantSet, "\n") {
		t.Fatalf("set = %#v", broker.calls[1])
	}
	wantKicks := []string{"device:d1", "device:d2", "session:s1"}
	if strings.Join(broker.kicks, ",") != strings.Join(wantKicks, ",") {
		t.Fatalf("kicks = %#v", broker.kicks)
	}
	for _, kick := range broker.kicks {
		if strings.HasPrefix(kick, "host:") {
			t.Fatalf("host kicked: %s", kick)
		}
	}
	if len(enforcer.pushed) != 3 {
		t.Fatalf("pushed = %#v", enforcer.pushed)
	}

	// A steady tick does not re-push or re-kick, but a new Device is picked up
	// and kicked promptly even though the block revision did not change.
	blocks.devices["ws-1"] = []string{"d1", "d2", "d3"}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(broker.calls) != 3 || broker.calls[2].clear ||
		len(broker.calls[2].principals) != 1 || broker.calls[2].principals[0] != "principal device d3 1900003600000 5" {
		t.Fatalf("new device push = %#v", broker.calls)
	}
	if broker.kicks[len(broker.kicks)-1] != "device:d3" {
		t.Fatalf("new device kick = %#v", broker.kicks)
	}
}

func TestEnforcerClearsLiftedBlocksWithTheirRevision(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	blocks.blocks = []store.WorkspaceBlock{{
		WorkspaceID: "ws-1", Meter: "relay", Blocked: false, Revision: 7,
	}}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	last := broker.calls[len(broker.calls)-1]
	if !last.clear || len(last.principals) != 1 || last.principals[0] != "principal device d1 0 7" {
		t.Fatalf("clear = %#v", last)
	}
	if len(enforcer.pushed) != 0 {
		t.Fatalf("pushed after lift = %#v", enforcer.pushed)
	}
	if len(broker.kicks) != 1 {
		t.Fatalf("lift kicked again: %#v", broker.kicks)
	}
}

func TestEnforcerMultiWorkspaceLiftNeverDowngradesBrokerRevision(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	untilShort := now.Add(time.Hour)
	untilLong := now.Add(2 * time.Hour)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{
			{WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: untilShort, Revision: 5},
			{WorkspaceID: "ws-2", Meter: "relay", Blocked: true, Until: untilLong, Revision: 10},
		},
		devices: map[string][]string{
			"ws-1": {"d1"},
			"ws-2": {"d1"},
		},
	}
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	// Pass 1 pushes ws-2 (longer deadline, revision 10).
	last := broker.calls[len(broker.calls)-1]
	if last.clear || len(last.principals) != 1 || last.principals[0] != "principal device d1 1900007200000 10" {
		t.Fatalf("pass 1 = %#v", last)
	}

	// Pass 2: ws-2 lifts (rev 11) while ws-1 stays blocked (rev 5).
	// The broker plugin fences older revisions, so the update must not drop below rev 10.
	blocks.blocks = []store.WorkspaceBlock{
		{WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: untilShort, Revision: 5},
		{WorkspaceID: "ws-2", Meter: "relay", Blocked: false, Revision: 11},
	}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	last = broker.calls[len(broker.calls)-1]
	if last.clear || len(last.principals) != 1 {
		t.Fatalf("pass 2 = %#v", last)
	}
	fields := strings.Fields(last.principals[0])
	if len(fields) != 5 {
		t.Fatalf("pass 2 line = %q", last.principals[0])
	}
	if fields[4] < "10" && len(fields[4]) == 1 {
		t.Fatalf("pass 2 downgraded revision below 10: %q", last.principals[0])
	}

	// Pass 3: ws-1 lifts (rev 6). Clear revision must be >= 10 so the broker plugin accepts it.
	blocks.blocks = []store.WorkspaceBlock{
		{WorkspaceID: "ws-1", Meter: "relay", Blocked: false, Revision: 6},
		{WorkspaceID: "ws-2", Meter: "relay", Blocked: false, Revision: 11},
	}
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	last = broker.calls[len(broker.calls)-1]
	if !last.clear || len(last.principals) != 1 {
		t.Fatalf("pass 3 = %#v", last)
	}
	clearFields := strings.Fields(last.principals[0])
	if len(clearFields) != 5 || clearFields[0] != "principal" || clearFields[1] != "device" || clearFields[2] != "d1" || clearFields[3] != "0" {
		t.Fatalf("pass 3 clear line = %q", last.principals[0])
	}
	clearRev, err := strconv.ParseUint(clearFields[4], 10, 64)
	if err != nil {
		t.Fatalf("parse clear revision %q: %v", last.principals[0], err)
	}
	if clearRev < 10 {
		t.Fatalf("pass 3 clear revision %d < 10 (would be fenced by broker): %q", clearRev, last.principals[0])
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
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	now = until.Add(time.Second)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	last := broker.calls[len(broker.calls)-1]
	if !last.clear || len(last.principals) != 1 || last.principals[0] != "principal device d1 0 5" {
		t.Fatalf("expiry clear = %#v", last)
	}
	if blocks.drops != 2 {
		t.Fatalf("drop calls = %d", blocks.drops)
	}
	if enforcer.kicked["ws-1"].principals != nil {
		t.Fatalf("kick state was not pruned: %#v", enforcer.kicked)
	}
}

func TestEnforcerRepushesWholeSetAfterBrokerEpochChange(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	until := now.Add(time.Hour)
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: until, Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	broker.epoch = "broker-2"
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(broker.calls) != 4 {
		t.Fatalf("calls after epoch change = %#v", broker.calls)
	}
	if !broker.calls[2].clear || len(broker.calls[2].principals) != 0 {
		t.Fatalf("epoch clear = %#v", broker.calls[2])
	}
	if broker.calls[3].principals[0] != "principal device d1 1900003600000 5" {
		t.Fatalf("epoch set = %#v", broker.calls[3])
	}
	if len(broker.kicks) != 2 || broker.kicks[0] != "device:d1" || broker.kicks[1] != "device:d1" {
		t.Fatalf("epoch kicks = %#v", broker.kicks)
	}
}

func TestEnforcerReportsPushAndLoadFailuresAndRetries(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: now.Add(time.Hour), Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	broker := &fakeBlockBroker{epoch: "broker-1", pushErr: errors.New("control down")}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err == nil {
		t.Fatal("push failure was ignored")
	}
	if len(enforcer.pushed) != 0 || len(broker.kicks) != 0 {
		t.Fatalf("state advanced after failed push: %#v / %#v", enforcer.pushed, broker.kicks)
	}
	broker.pushErr = nil
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}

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
	enforcer := testEnforcer(t, blocks, &fakeBlockBroker{}, &now)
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
	broker := &fakeBlockBroker{epoch: "broker-1"}
	enforcer, err := NewEnforcer(EnforcerConfig{Tick: 5 * time.Millisecond}, blocks, broker,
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
	if _, err := NewEnforcer(EnforcerConfig{}, nil, &fakeBlockBroker{}, nil); err == nil {
		t.Fatal("nil store accepted")
	}
	if _, err := NewEnforcer(EnforcerConfig{}, &fakeBlockStore{}, nil, nil); err == nil {
		t.Fatal("nil broker accepted")
	}
	enforcer, err := NewEnforcer(EnforcerConfig{}, &fakeBlockStore{}, &fakeBlockBroker{}, nil)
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

func TestEnforcerStartupPushesEvenBeforeBrokerEpochIsKnown(t *testing.T) {
	now := time.UnixMilli(1_900_000_000_000).UTC()
	blocks := &fakeBlockStore{
		blocks: []store.WorkspaceBlock{{
			WorkspaceID: "ws-1", Meter: "relay", Blocked: true, Until: now.Add(time.Hour), Revision: 5,
		}},
		devices: map[string][]string{"ws-1": {"d1"}},
	}
	broker := &fakeBlockBroker{}
	enforcer := testEnforcer(t, blocks, broker, &now)
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(broker.calls) != 2 || !broker.calls[0].clear {
		t.Fatalf("startup calls = %#v", broker.calls)
	}
	// An unknown epoch must not force a full rebuild on every tick.
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(broker.calls) != 2 {
		t.Fatalf("steady-state calls = %#v", broker.calls)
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
	broker := &fakeBlockBroker{}
	enforcer, err := NewEnforcer(EnforcerConfig{}, store, broker, slog.New(slog.DiscardHandler))
	if err != nil {
		t.Fatal(err)
	}
	enforcer.now = func() time.Time { return now }
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	var principalLines []string
	for _, call := range broker.calls {
		if call.clear {
			continue
		}
		for _, line := range call.principals {
			if strings.HasPrefix(line, "principal device d1 ") {
				principalLines = append(principalLines, line)
			}
		}
	}
	want := "principal device d1 " + strconv.FormatInt(later.UnixMilli(), 10) + " 12"
	if len(principalLines) != 1 || principalLines[0] != want {
		t.Fatalf("device principal lines = %#v, want [%q]", principalLines, want)
	}

	// ws-1 lifts; ws-2 still blocks the same Device. The principal must stay.
	store.blocks = store.blocks[1:]
	if err := enforcer.Reconcile(context.Background()); err != nil {
		t.Fatal(err)
	}
	for _, call := range broker.calls {
		for _, line := range call.principals {
			if call.clear && strings.HasPrefix(line, "principal device d1 ") {
				t.Fatalf("lifted ws-1 cleared a Device still blocked by ws-2: %q", line)
			}
		}
	}
}
