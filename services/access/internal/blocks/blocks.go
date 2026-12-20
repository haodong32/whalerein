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

// BlockGate is the in-process WebSocket transport gate for quota enforcement.
type BlockGate interface {
	ReplaceBlocks(devices, sessions map[string]time.Time)
	KickQuotaDevice(deviceID string) int
	KickQuotaSession(sessionID string) int
}

// BlockUpdate is one workspace quota block entry delivered by Central's
// heartbeat response.
type BlockUpdate struct {
	WorkspaceID string `json:"workspaceId"`
	Meter       string `json:"meter"`
	Blocked     bool   `json:"blocked"`
	Reason      string `json:"reason"`
	UntilUnixMs int64  `json:"untilUnixMs"`
	Revision    uint64 `json:"revision"`
}

// BlockHandler persists workspace block updates and wakes the enforcement
// worker.
type BlockHandler struct {
	applier BlockApplier
	notify  func()
}

// NewBlockHandler builds the block handler. notify is optional.
func NewBlockHandler(applier BlockApplier, notify func()) (*BlockHandler, error) {
	if applier == nil {
		return nil, errors.New("meter: block applier is required")
	}
	if notify == nil {
		notify = func() {}
	}
	return &BlockHandler{applier: applier, notify: notify}, nil
}

// Apply persists one workspace block update and wakes the enforcement worker.
func (h *BlockHandler) Apply(ctx context.Context, update BlockUpdate) error {
	if !validBlockIdentifier(update.WorkspaceID) {
		return errors.New("workspace block: invalid workspace id")
	}
	switch update.Meter {
	case meter.RelayMeter, WorkspaceMeterObject:
	default:
		return errors.New("workspace block: meter must be relay or object")
	}
	if update.Revision == 0 {
		return errors.New("workspace block: revision is required")
	}
	reason := update.Reason
	if len(reason) > maxBlockReasonBytes {
		reason = strings.ToValidUTF8(reason[:maxBlockReasonBytes], "")
	}
	until := time.Time{}
	if update.UntilUnixMs > 0 {
		until = time.UnixMilli(update.UntilUnixMs).UTC()
	}
	if update.Blocked && until.IsZero() {
		return errors.New("workspace block: a blocked entry requires an until")
	}
	if _, err := h.applier.ApplyWorkspaceBlock(ctx, store.WorkspaceBlock{
		WorkspaceID: update.WorkspaceID,
		Meter:       update.Meter,
		Blocked:     update.Blocked,
		Reason:      reason,
		Until:       until,
		Revision:    update.Revision,
		UpdatedAt:   time.Now().UTC(),
	}); err != nil {
		return err
	}
	h.notify()
	return nil
}

// ApplyBatch applies a batch of workspace block updates from a heartbeat
// response.
func (h *BlockHandler) ApplyBatch(ctx context.Context, updates []BlockUpdate) error {
	for _, update := range updates {
		if err := h.Apply(ctx, update); err != nil {
			return err
		}
	}
	return nil
}

// EnforcerConfig bounds the enforcement worker. Zero values select the
// documented package defaults.
type EnforcerConfig struct {
	Tick time.Duration
}

// Enforcer reconciles the durable block list into the in-process WebSocket
// gate. It is the only writer of the blocked-principal set.
type Enforcer struct {
	store  BlockStore
	gate   BlockGate
	logger *slog.Logger
	now    func() time.Time
	tick   time.Duration
	wake   chan struct{}
	ready  atomic.Bool

	// Reconcile state is owned by the Run loop (or a single test caller).
	mu     sync.Mutex
	kicked map[string]kickState
}

// kickState remembers which principals were already kicked for one active block
// revision, so a short tick does not re-kick every connection while still
// kicking a Device or session that appears after the block.
type kickState struct {
	revision uint64
	devices  map[string]struct{}
	sessions map[string]struct{}
}

// NewEnforcer builds the enforcement worker.
func NewEnforcer(cfg EnforcerConfig, blocks BlockStore, gate BlockGate, logger *slog.Logger) (*Enforcer, error) {
	if blocks == nil {
		return nil, errors.New("meter: block store is required")
	}
	if gate == nil {
		return nil, errors.New("meter: block gate is required")
	}
	if cfg.Tick <= 0 {
		cfg.Tick = DefaultBlockTick
	}
	if logger == nil {
		logger = slog.Default()
	}
	return &Enforcer{
		store:  blocks,
		gate:   gate,
		logger: logger,
		now:    func() time.Time { return time.Now().UTC() },
		tick:   cfg.Tick,
		wake:   make(chan struct{}, 1),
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

// Reconcile applies the durable block list to the in-process transport gate.
// It is exported so a test and the startup path can drive one deterministic pass.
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
	for _, row := range rows {
		if row.Meter != meter.RelayMeter {
			continue
		}
		if row.Blocked && row.Until.After(now) {
			activeRelay[row.WorkspaceID] = row
		}
	}
	blockedDevices := make(map[string]time.Time)
	blockedSessions := make(map[string]time.Time)
	workspaceDevices := make(map[string][]string, len(activeRelay))
	workspaceSessions := make(map[string][]string, len(activeRelay))
	for workspace, row := range activeRelay {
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
			// A Device can hold grants in more than one blocked workspace. Keep
			// the longest active deadline so one workspace lifting early cannot
			// unblock the Device while another workspace still blocks it.
			if previous, ok := blockedDevices[deviceID]; !ok || row.Until.After(previous) {
				blockedDevices[deviceID] = row.Until
			}
			workspaceDevices[workspace] = append(workspaceDevices[workspace], deviceID)
		}
		for _, sessionID := range sessions {
			if !validBlockIdentifier(sessionID) {
				continue
			}
			if previous, ok := blockedSessions[sessionID]; !ok || row.Until.After(previous) {
				blockedSessions[sessionID] = row.Until
			}
			workspaceSessions[workspace] = append(workspaceSessions[workspace], sessionID)
		}
		sort.Strings(workspaceDevices[workspace])
		sort.Strings(workspaceSessions[workspace])
	}

	e.gate.ReplaceBlocks(blockedDevices, blockedSessions)

	// Expiry is local: a silent Cloud can never extend a block past until.
	if _, err := e.store.DropExpiredWorkspaceBlocks(ctx, now); err != nil {
		return fmt.Errorf("drop expired workspace blocks: %w", err)
	}

	for workspace, row := range activeRelay {
		state := e.kicked[workspace]
		if state.revision != row.Revision || state.devices == nil || state.sessions == nil {
			state = kickState{
				revision: row.Revision,
				devices:  map[string]struct{}{},
				sessions: map[string]struct{}{},
			}
		}
		for _, deviceID := range workspaceDevices[workspace] {
			if _, done := state.devices[deviceID]; done {
				continue
			}
			e.gate.KickQuotaDevice(deviceID)
			state.devices[deviceID] = struct{}{}
		}
		for _, sessionID := range workspaceSessions[workspace] {
			if _, done := state.sessions[sessionID]; done {
				continue
			}
			e.gate.KickQuotaSession(sessionID)
			state.sessions[sessionID] = struct{}{}
		}
		e.kicked[workspace] = state
	}
	for workspace := range e.kicked {
		if _, active := activeRelay[workspace]; !active {
			delete(e.kicked, workspace)
		}
	}
	return nil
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
