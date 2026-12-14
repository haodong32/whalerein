package blocks

// Block-list enforcement: apply Cloud's durable workspace blocks, push the
// blocked-principal set to connected clients and kick Device connections in
// a blocked workspace. A relay block never touches a Host.

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

const (
	// WorkspaceBlockKind is the node sync command kind carrying a WorkspaceBlock.
	WorkspaceBlockKind = "workspace_block"
	// WorkspaceMeterObject is the second quota meter. Relay enforcement ignores
	// object blocks; object admission is a later task.
	WorkspaceMeterObject = "object"
	// DefaultBlockTick bounds how long a new Device enrollment or managed session
	// can wait for the blocked-principal push. The value is a package default,
	// not a deployment knob.
	DefaultBlockTick = 2 * time.Second
	// maxBlockIdentifierBytes bounds an identifier copied into a control line.
	maxBlockIdentifierBytes = 256
	maxBlockReasonBytes     = 128
)

// BlockApplier is the durable write surface the sync handler uses.
type BlockApplier interface {
	ApplyWorkspaceBlock(ctx context.Context, block store.WorkspaceBlock) (bool, error)
}

// BlockStore is the read surface the enforcement worker needs. The store
// implements it without the worker parsing SQL.
type BlockStore interface {
	WorkspaceBlocks(ctx context.Context) ([]store.WorkspaceBlock, error)
	DropExpiredWorkspaceBlocks(ctx context.Context, now time.Time) (int64, error)
	ActiveWorkspaceBlock(ctx context.Context, workspaceID, meter string, now time.Time) (store.WorkspaceBlock, bool, error)
	ActiveWorkspaceDeviceIDs(ctx context.Context, workspaceID string) ([]string, error)
	ActiveWorkspaceSessionIDs(ctx context.Context, workspaceID string, now time.Time) ([]string, error)
	WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error)
}

// BlockBroker is the broker control surface for quota enforcement.
type BlockBroker interface {
	KickPrincipal(ctx context.Context, principal string) error
	PushBlockSet(ctx context.Context, clear bool, principals []string) error
	BrokerEpoch() string
}

// BlockHandler persists one workspace_block command and wakes the enforcement
// worker. It never performs a broker round trip, so a slow Access control
// path cannot stall the node sync poll loop.
type BlockHandler struct {
	applier BlockApplier
	notify  func()
}

// NewBlockHandler builds the sync handler. notify is optional.
func NewBlockHandler(applier BlockApplier, notify func()) (*BlockHandler, error) {
	if applier == nil {
		return nil, errors.New("meter: block applier is required")
	}
	if notify == nil {
		notify = func() {}
	}
	return &BlockHandler{applier: applier, notify: notify}, nil
}

// Apply implements sync.Handler.
func (h *BlockHandler) Apply(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	payload := command.Payload.GetWorkspaceBlock()
	if payload == nil {
		return accesssync.Receipt{}, errors.New("workspace block payload is required")
	}
	workspace := payload.GetWorkspaceId()
	if !validBlockIdentifier(workspace) {
		return accesssync.Receipt{}, errors.New("workspace block: invalid workspace id")
	}
	switch payload.GetMeter() {
	case meter.RelayMeter, WorkspaceMeterObject:
	default:
		return accesssync.Receipt{}, errors.New("workspace block: meter must be relay or object")
	}
	revision := command.Revision
	if revision == 0 {
		revision = payload.GetRevision()
	}
	if revision == 0 {
		return accesssync.Receipt{}, errors.New("workspace block: revision is required")
	}
	reason := payload.GetReason()
	if len(reason) > maxBlockReasonBytes {
		// A byte slice can split a multi-byte rune. The reason is persisted and
		// later encoded as JSON/protobuf, whose encoders reject invalid UTF-8.
		reason = strings.ToValidUTF8(reason[:maxBlockReasonBytes], "")
	}
	until := time.Time{}
	if payload.GetUntilUnixMs() > 0 {
		until = time.UnixMilli(payload.GetUntilUnixMs()).UTC()
	}
	if payload.GetBlocked() && until.IsZero() {
		return accesssync.Receipt{}, errors.New("workspace block: a blocked entry requires an until")
	}
	if _, err := h.applier.ApplyWorkspaceBlock(ctx, store.WorkspaceBlock{
		WorkspaceID: workspace,
		Meter:       payload.GetMeter(),
		Blocked:     payload.GetBlocked(),
		Reason:      reason,
		Until:       until,
		Revision:    revision,
		UpdatedAt:   time.Now().UTC(),
	}); err != nil {
		return accesssync.Receipt{}, err
	}
	// The durable row is the authoritative state; the acknowledgement is the
	// receipt. Waking the worker is best-effort and never blocks the poll loop.
	h.notify()
	return accesssync.Receipt{}, nil
}

// EnforcerConfig bounds the enforcement worker. Zero values select the
// documented package defaults.
type EnforcerConfig struct {
	Tick time.Duration
}

type principalState struct {
	kind      string
	id        string
	workspace string
	until     time.Time
	revision  uint64
}

func (p principalState) key() string { return p.kind + ":" + p.id }

func (p principalState) line() string {
	return fmt.Sprintf("principal %s %s %d %d", p.kind, p.id, p.until.UnixMilli(), p.revision)
}

// Enforcer reconciles the durable block list into the broker and the plugin.
// It is the only writer of the blocked-principal set.
type Enforcer struct {
	store  BlockStore
	broker BlockBroker
	logger *slog.Logger
	now    func() time.Time
	tick   time.Duration
	wake   chan struct{}
	ready  atomic.Bool

	// Reconcile state is owned by the Run loop (or a single test caller).
	mu        sync.Mutex
	pushed    map[string]principalState
	kicked    map[string]kickState
	lastEpoch string
	started   bool
}

// kickState remembers which usernames were already kicked for one active block
// revision, so a short tick does not re-kick every connection while still
// kicking a Device or session that appears after the block.
type kickState struct {
	revision   uint64
	principals map[string]struct{}
}

// NewEnforcer builds the enforcement worker.
func NewEnforcer(cfg EnforcerConfig, blocks BlockStore, broker BlockBroker, logger *slog.Logger) (*Enforcer, error) {
	if blocks == nil {
		return nil, errors.New("meter: block store is required")
	}
	if broker == nil {
		return nil, errors.New("meter: block broker is required")
	}
	if cfg.Tick <= 0 {
		cfg.Tick = DefaultBlockTick
	}
	if logger == nil {
		logger = slog.Default()
	}
	return &Enforcer{
		store:  blocks,
		broker: broker,
		logger: logger,
		now:    func() time.Time { return time.Now().UTC() },
		tick:   cfg.Tick,
		wake:   make(chan struct{}, 1),
		pushed: map[string]principalState{},
		kicked: map[string]kickState{},
	}, nil
}

// Notify wakes the worker after a new durable block command.
func (e *Enforcer) Notify() {
	if e == nil {
		return
	}
	select {
	case e.wake <- struct{}{}:
	default:
	}
}

// Ready reports whether the last reconcile completed. The server exposes it as
// a readiness check so a restart pushes the block set before external traffic
// is admitted.
func (e *Enforcer) Ready() bool {
	return e != nil && e.ready.Load()
}

// Run reconciles immediately, then on every wake and tick until cancellation.
func (e *Enforcer) Run(ctx context.Context) error {
	if e == nil {
		return nil
	}
	e.reconcile(ctx)
	ticker := time.NewTicker(e.tick)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-e.wake:
		case <-ticker.C:
		}
		e.reconcile(ctx)
	}
}

func (e *Enforcer) reconcile(ctx context.Context) {
	if err := e.Reconcile(ctx); err != nil {
		e.ready.Store(false)
		e.logger.Warn("workspace block enforcement failed", "error", err.Error())
		return
	}
	e.ready.Store(true)
}

// Reconcile applies the durable block list to the broker. It is exported so a
// test and the startup path can drive one deterministic pass.
func (e *Enforcer) Reconcile(ctx context.Context) error {
	if e == nil {
		return nil
	}
	e.mu.Lock()
	defer e.mu.Unlock()
	now := e.now()
	rows, err := e.store.WorkspaceBlocks(ctx)
	if err != nil {
		return fmt.Errorf("load workspace blocks: %w", err)
	}
	activeRelay := make(map[string]store.WorkspaceBlock)
	relayRows := make(map[string]store.WorkspaceBlock)
	for _, row := range rows {
		if row.Meter != meter.RelayMeter {
			continue
		}
		relayRows[row.WorkspaceID] = row
		if row.Blocked && row.Until.After(now) {
			activeRelay[row.WorkspaceID] = row
		}
	}
	desired := make(map[string]principalState)
	usernames := make(map[string][]string)
	for workspace := range activeRelay {
		devices, err := e.store.ActiveWorkspaceDeviceIDs(ctx, workspace)
		if err != nil {
			return fmt.Errorf("load workspace devices: %w", err)
		}
		sessions, err := e.store.ActiveWorkspaceSessionIDs(ctx, workspace, now)
		if err != nil {
			return fmt.Errorf("load workspace sessions: %w", err)
		}
		for _, deviceID := range devices {
			if !validBlockIdentifier(deviceID) {
				continue
			}
			principal := principalState{kind: "device", id: deviceID, workspace: workspace,
				until: activeRelay[workspace].Until, revision: activeRelay[workspace].Revision}
			// A Device can hold grants in more than one blocked workspace, but
			// the broker gate keys by Device id alone. Keep the longest active
			// deadline so one workspace lifting early cannot unblock the Device
			// while another workspace still blocks it.
			if previous, ok := desired[principal.key()]; !ok ||
				principal.until.After(previous.until) ||
				(principal.until.Equal(previous.until) && principal.revision > previous.revision) {
				desired[principal.key()] = principal
			}
			usernames[workspace] = append(usernames[workspace], principal.key())
		}
		for _, sessionID := range sessions {
			if !validBlockIdentifier(sessionID) {
				continue
			}
			principal := principalState{kind: "session", id: sessionID, workspace: workspace,
				until: activeRelay[workspace].Until, revision: activeRelay[workspace].Revision}
			if previous, ok := desired[principal.key()]; !ok ||
				principal.until.After(previous.until) ||
				(principal.until.Equal(previous.until) && principal.revision > previous.revision) {
				desired[principal.key()] = principal
			}
			usernames[workspace] = append(usernames[workspace], principal.key())
		}
		sort.Strings(usernames[workspace])
	}

	epoch := e.broker.BrokerEpoch()
	epochChanged := !e.started || epoch != e.lastEpoch
	var setLines, setKeys, clearLines, clearKeys []string
	for key, principal := range desired {
		previous, ok := e.pushed[key]
		if ok && !epochChanged && principal.revision < previous.revision {
			// The broker plugin fences any revision below the last one pushed
			// for this principal. Keep the monotonic high-water mark so a
			// shorter remaining block or its later clear is never ignored.
			principal.revision = previous.revision
			desired[key] = principal
		}
		if epochChanged || !ok || previous.revision != principal.revision || !previous.until.Equal(principal.until) {
			setLines = append(setLines, principal.line())
			setKeys = append(setKeys, key)
		}
	}
	for key, previous := range e.pushed {
		if _, ok := desired[key]; ok {
			continue
		}
		revision := previous.revision
		if row, ok := relayRows[previous.workspace]; ok && row.Revision > revision {
			revision = row.Revision
		}
		clearLines = append(clearLines, fmt.Sprintf("principal %s %s 0 %d", previous.kind, previous.id, revision))
		clearKeys = append(clearKeys, key)
	}
	sort.Strings(setLines)
	sort.Strings(clearLines)
	sort.Strings(setKeys)
	sort.Strings(clearKeys)

	if epochChanged {
		// A broker restart emptied the plugin's in-memory set. Clear whatever an
		// older Access process may have left and rebuild the whole active set.
		if err := e.broker.PushBlockSet(ctx, true, nil); err != nil {
			return fmt.Errorf("clear block set after broker epoch change: %w", err)
		}
		if len(setLines) > 0 {
			if err := e.broker.PushBlockSet(ctx, false, setLines); err != nil {
				return fmt.Errorf("push block set: %w", err)
			}
		}
		e.pushed = make(map[string]principalState, len(desired))
		for key, principal := range desired {
			e.pushed[key] = principal
		}
	} else {
		if len(setLines) > 0 {
			if err := e.broker.PushBlockSet(ctx, false, setLines); err != nil {
				return fmt.Errorf("push block set: %w", err)
			}
		}
		if len(clearLines) > 0 {
			if err := e.broker.PushBlockSet(ctx, true, clearLines); err != nil {
				return fmt.Errorf("push block clear: %w", err)
			}
		}
		for _, key := range setKeys {
			e.pushed[key] = desired[key]
		}
		for _, key := range clearKeys {
			delete(e.pushed, key)
		}
	}
	e.started = true
	e.lastEpoch = epoch

	// Expiry is local: a silent Cloud can never extend a block past until.
	if _, err := e.store.DropExpiredWorkspaceBlocks(ctx, now); err != nil {
		return fmt.Errorf("drop expired workspace blocks: %w", err)
	}

	var kickErr error
	for workspace, row := range activeRelay {
		state := e.kicked[workspace]
		if epochChanged || state.revision != row.Revision || state.principals == nil {
			state = kickState{revision: row.Revision, principals: map[string]struct{}{}}
		}
		for _, username := range usernames[workspace] {
			if _, done := state.principals[username]; done {
				continue
			}
			if err := e.broker.KickPrincipal(ctx, username); err != nil {
				kickErr = errors.Join(kickErr, fmt.Errorf("kick %s: %w", username, err))
				continue
			}
			state.principals[username] = struct{}{}
		}
		e.kicked[workspace] = state
	}
	for workspace := range e.kicked {
		if _, active := activeRelay[workspace]; !active {
			delete(e.kicked, workspace)
		}
	}
	return kickErr
}

// RelayBlock reports the active relay block for a Device's workspace. Missing
// coordinates or an unknown Device are not blocked; the caller treats an error
// as fail-open.
func (e *Enforcer) RelayBlock(ctx context.Context, deviceID, hostID string) (time.Time, bool, error) {
	if e == nil || e.store == nil || deviceID == "" {
		return time.Time{}, false, nil
	}
	workspace, err := e.store.WorkspaceForDevice(ctx, hostID, deviceID)
	if errors.Is(err, store.ErrNotFound) {
		return time.Time{}, false, nil
	}
	if err != nil {
		return time.Time{}, false, err
	}
	now := e.now()
	block, ok, err := e.store.ActiveWorkspaceBlock(ctx, workspace, meter.RelayMeter, now)
	if err != nil {
		return time.Time{}, false, err
	}
	if !ok || !block.Blocked || !block.Until.After(now) {
		return time.Time{}, false, nil
	}
	return block.Until, true, nil
}

func validBlockIdentifier(value string) bool {
	if value == "" || len(value) > maxBlockIdentifierBytes {
		return false
	}
	for i := 0; i < len(value); i++ {
		if value[i] < 0x21 || value[i] > 0x7e {
			return false
		}
	}
	return true
}
