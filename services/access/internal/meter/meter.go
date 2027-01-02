// Package meter ingests WebSocket usage events, attributes them to workspaces
// and reports durable per-workspace/minute usage batches to Central.
//
// The meter never decides quota. It counts only positive deltas of the
// transport's cumulative per-connection counters, so a stale, duplicated or
// reset counter line cannot produce a negative or repeated charge.
//
// This package is accounting only. Quota enforcement (durable workspace
// blocks, the blocked-principal set, client pushes and Device kicks) lives in
// package blocks, and NIC counter IO in package hostnic; meter never imports
// either of them.
package meter

import (
	"context"
	"errors"
	"log/slog"
	"sort"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// RelayMeter counts Access HTTPS and WebSocket body bytes. ObjectMeter counts S3
// object download bytes charged by object admission; it is not derived from
// connection counters.
const (
	RelayMeter  = "relay"
	ObjectMeter = "object"
)

const (
	defaultMaxUnresolvedRefs = 2048
	defaultUnresolvedTTL     = 5 * time.Minute
	defaultSamplesPerBatch   = 256
	defaultRefIdleTimeout    = 10 * time.Minute
	// defaultMaxRefs bounds the retained per-connection baselines. A resolved
	// reference is kept so a later cumulative line still charges the bytes
	// since its last report; a quiet but live connection can idle for hours.
	// Closed connections are dropped as soon as their final reading is
	// processed, and only extreme churn among open connections forces the
	// oldest baselines out into a bounded archive of last-charged counters.
	defaultMaxRefs      = 65536
	defaultTick         = time.Second
	defaultIngestBuffer = 64
	// defaultChargePruneInterval keeps expired object download charge rows on
	// a slow retention cadence, never on the report cadence or the hot path.
	defaultChargePruneInterval = time.Hour
	// defaultChargePruneRounds bounds one tick's catch-up work so a long pause
	// cannot hold the node-local write lock indefinitely.
	defaultChargePruneRounds = 100
)

// WorkspaceResolver is the narrow read surface the meter needs. The store
// implements it without the meter parsing SQL.
type WorkspaceResolver interface {
	Enrollment(ctx context.Context, hostID string) (store.ExternalEnrollment, error)
	WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error)
}

// ObjectDownloadChargePruner is the optional retention surface of the meter's
// store seam. The node store implements it; a read-only resolver may omit it,
// in which case the meter never prunes.
type ObjectDownloadChargePruner interface {
	PruneObjectDownloadCharges(ctx context.Context, now time.Time) (int64, error)
}

// ErrUsageTerminal marks a batch Central consumed but booked no samples for.
// Keeping its windows would retry an unbookable batch forever, so the meter
// logs it as an alert and clears them.
var ErrUsageTerminal = errors.New("meter: usage batch terminally rejected")

// UsageSample is one aggregated per-workspace, per-meter minute window sent to
// Central.
type UsageSample struct {
	WorkspaceID       string `json:"workspaceId"`
	Meter             string `json:"meter"`
	BytesIn           uint64 `json:"bytesIn"`
	BytesOut          uint64 `json:"bytesOut"`
	WindowStartUnixMs int64  `json:"windowStartUnixMs"`
	WindowEndUnixMs   int64  `json:"windowEndUnixMs"`
}

// Reporter delivers aggregated usage windows to Central. Central deduplicates
// a retried batch sequence and ignores a changed payload, so a failed or
// timed-out report must be retried with the same samples.
type Reporter interface {
	ReportUsage(ctx context.Context, samples []UsageSample) error
	ReportInterval() time.Duration
}

// PendingUsageFlusher is the optional durable-outbox drain surface of a
// Reporter. A reporter that persists the frozen batch before POSTing can settle
// a batch left by an earlier process without being handed fresh samples. The
// meter calls it on startup and on report ticks whose in-memory snapshot is
// empty, so an idle restarted node still replays its pending usage.
type PendingUsageFlusher interface {
	FlushPending(ctx context.Context) (settled bool, err error)
}

// Config bounds the in-memory accounting. Zero values select the documented
// defaults, so a deployment only sets enabled, report_interval and NIC facts.
type Config struct {
	// MaxUnresolvedRefs bounds buffered references whose principal cannot be
	// attributed yet. The oldest buffered reference is dropped first.
	MaxUnresolvedRefs int
	// UnresolvedTTL bounds how long one reference may stay buffered.
	UnresolvedTTL time.Duration
	// SamplesPerBatch bounds one usage_batch event; larger snapshots are split
	// into multiple events with their own stable batch ids.
	SamplesPerBatch int
	// RefIdleTimeout drops unresolved counter state (a reference that never
	// attributed) after this idle period. Resolved baselines are retained until
	// the MaxRefs bound needs room, because deleting them would rebaseline a
	// live connection and lose every byte since its last report.
	RefIdleTimeout time.Duration
	// MaxRefs bounds retained per-connection baselines. Zero selects the
	// documented default; only extreme churn evicts the oldest baseline.
	// Evicted baselines retain their last-charged counters in a bounded
	// archive of the same size, so a live connection that reports again resumes
	// from those counters instead of re-charging its cumulative bytes.
	MaxRefs int
	// Epoch identifies the current in-process WebSocket server epoch. When set,
	// a first-seen reference from this epoch whose ConnSeq > 1 (for example
	// because its ConnSeq == 1 batch was dropped on ingest overflow) still
	// starts from (0, 0) unless archive eviction has forgotten baselines in
	// this process. Foreign or unspecified epochs retain the ConnSeq == 1
	// baseline rule so restart recovery never double-charges.
	Epoch string
}

func (c Config) withDefaults() Config {
	if c.MaxUnresolvedRefs <= 0 {
		c.MaxUnresolvedRefs = defaultMaxUnresolvedRefs
	}
	if c.UnresolvedTTL <= 0 {
		c.UnresolvedTTL = defaultUnresolvedTTL
	}
	if c.SamplesPerBatch <= 0 {
		c.SamplesPerBatch = defaultSamplesPerBatch
	}
	if c.RefIdleTimeout <= 0 {
		c.RefIdleTimeout = defaultRefIdleTimeout
	}
	if c.MaxRefs <= 0 {
		c.MaxRefs = defaultMaxRefs
	}
	return c
}

// Meter holds per-reference counter deltas and per-(workspace, meter, minute)
// windows. All state stays in memory: a restart loses at most one report
// interval, which the plan accepts.
type Meter struct {
	cfg        Config
	resolver   WorkspaceResolver
	reporter   Reporter
	pruner     ObjectDownloadChargePruner
	pruneEvery time.Duration
	metrics    *diagnostics.Metrics
	logger     *slog.Logger

	now    func() time.Time
	ingest chan []Sample

	mu   sync.Mutex
	refs map[string]*refState
	// archive holds the last-charged counters of baselines evicted from refs
	// under MaxRefs pressure. It is bounded by MaxRefs; a reference reporting
	// again resumes from its archived counters so cumulative bytes that were
	// already charged are never re-charged after an eviction.
	archive        map[string]*refState
	archiveEvicted bool
	windows        map[windowKey]*window
	unresolved     int
	// pending is the one failed batch retained for replay. Central
	// deduplicates a retried sequence, so the retry must carry this exact
	// payload rather than a re-snapshot of the mutable windows.
	pending []snapshotSample
}

type refState struct {
	kind     string
	hostID   string
	deviceID string
	epoch    string
	in       uint64
	out      uint64
	connSeq  uint64
	seenAt   time.Time
	resolved bool
	// closed marks a reference whose transport connection delivered its final
	// cumulative reading. The reference is never reported again, so expire
	// drops the baseline instead of letting closed-connection churn evict a
	// live connection's baseline.
	closed    bool
	workspace string
	// pendingIn/pendingOut accumulate deltas that could not be attributed.
	pendingIn  uint64
	pendingOut uint64
	pendingAt  time.Time
}

type windowKey struct {
	workspace string
	meter     string
	start     time.Time
}

type window struct {
	in  uint64
	out uint64
}

// New builds a meter. The resolver and reporter are required.
func New(cfg Config, resolver WorkspaceResolver, reporter Reporter, metrics *diagnostics.Metrics, logger *slog.Logger) (*Meter, error) {
	if resolver == nil {
		return nil, errors.New("meter: workspace resolver is required")
	}
	if reporter == nil {
		return nil, errors.New("meter: reporter is required")
	}
	if logger == nil {
		logger = slog.Default()
	}
	// Retention is optional: a resolver that cannot delete rows still provides
	// attribution, and the meter must keep reporting usage for it.
	pruner, _ := resolver.(ObjectDownloadChargePruner)
	return &Meter{
		cfg:        cfg.withDefaults(),
		resolver:   resolver,
		reporter:   reporter,
		pruner:     pruner,
		pruneEvery: defaultChargePruneInterval,
		metrics:    metrics,
		logger:     logger,
		now:        func() time.Time { return time.Now().UTC() },
		ingest:     make(chan []Sample, defaultIngestBuffer),
		refs:       map[string]*refState{},
		archive:    map[string]*refState{},
		windows:    map[windowKey]*window{},
	}, nil
}

// Observe hands one batch of cumulative connection samples to the run loop. It
// never blocks the transport; a full queue drops the batch with a metric and
// the next batch carries the cumulative counters again.
func (m *Meter) Observe(samples []Sample) {
	if m == nil || len(samples) == 0 {
		return
	}
	copied := append([]Sample(nil), samples...)
	select {
	case m.ingest <- copied:
	default:
		m.countIngest("overflow")
	}
}

// Run consumes ingested events and reports durable usage batches. It returns
// when the context is canceled.
func (m *Meter) Run(ctx context.Context) error {
	if m == nil {
		return nil
	}
	ticker := time.NewTicker(defaultTick)
	defer ticker.Stop()
	// Charge retention runs on its own slow cadence so a full table cannot add
	// work to every report tick. The first pass waits one interval: expired
	// rows are harmless until the next tick and startup stays cheap.
	pruneTicker := time.NewTicker(m.chargePruneInterval())
	defer pruneTicker.Stop()
	lastReport := m.now()
	// Settle a durable outbox batch left by an earlier process before waiting
	// for the first report interval or for new relay traffic.
	m.flushPendingUsage(ctx)
	for {
		select {
		case <-ctx.Done():
			return nil
		case samples := <-m.ingest:
			m.handle(ctx, samples)
		case <-pruneTicker.C:
			m.pruneObjectDownloadCharges(ctx, m.now())
		case <-ticker.C:
			now := m.now()
			m.expire(now)
			interval := m.reporter.ReportInterval()
			if interval <= 0 {
				interval = time.Minute
			}
			if !now.Before(lastReport.Add(interval)) {
				m.report(ctx, now)
				lastReport = now
			}
		}
	}
}

func (m *Meter) chargePruneInterval() time.Duration {
	if m.pruneEvery <= 0 {
		return defaultChargePruneInterval
	}
	return m.pruneEvery
}

// pruneObjectDownloadCharges discards expired object download charge rows in
// bounded batches. Only the retention ticker triggers it, never a download
// plan. Store errors are logged and retried on the next cadence, while a
// nonzero total is logged once per tick.
func (m *Meter) pruneObjectDownloadCharges(ctx context.Context, now time.Time) {
	if m.pruner == nil {
		return
	}
	var pruned int64
	for round := 0; round < defaultChargePruneRounds; round++ {
		if ctx.Err() != nil {
			break
		}
		count, err := m.pruner.PruneObjectDownloadCharges(ctx, now)
		if err != nil {
			m.logger.Warn("object download charge pruning failed", "error", err.Error())
			break
		}
		pruned += count
		if count < store.ObjectDownloadChargePruneBatch {
			break
		}
		if round == defaultChargePruneRounds-1 {
			m.logger.Warn("object download charge pruning reached its round limit", "pruned", pruned)
		}
	}
	if pruned > 0 {
		m.logger.Info("expired object download charges pruned", "count", pruned)
	}
}

func (m *Meter) handle(ctx context.Context, samples []Sample) {
	if len(samples) == 0 {
		m.countIngest("ignored")
		return
	}
	m.countIngest("accepted")
	now := m.now().UTC()
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, sample := range samples {
		m.applyLocked(ctx, sample, now)
	}
}

func (m *Meter) applyLocked(ctx context.Context, sample Sample, now time.Time) {
	state := m.refs[sample.Reference]
	if state == nil {
		if archived := m.archive[sample.Reference]; archived != nil {
			// A baseline evicted under MaxRefs pressure is retained in the
			// bounded archive. Resume from its last-charged counters so the
			// next cumulative reading only charges the growth since then.
			delete(m.archive, sample.Reference)
			restored := *archived
			restored.pendingIn, restored.pendingOut = 0, 0
			restored.pendingAt = time.Time{}
			state = &restored
			m.refs[sample.Reference] = state
		}
	}
	if state == nil {
		// The relay reports cumulative counters for one connection reference
		// and starts its per-reference sequence at 1. Its counters start at
		// zero and it omits a line until the first flush carries traffic, so a
		// first line at sequence 1 already contains the whole first interval.
		// A reference first observed at a later sequence may have been metered
		// by an earlier Access process, so that line only establishes a
		// baseline.
		baselineIn, baselineOut := sample.InBytes, sample.OutBytes
		if sample.ConnSeq == 1 || (m.cfg.Epoch != "" && sample.Epoch == m.cfg.Epoch && !m.archiveEvicted) {
			baselineIn, baselineOut = 0, 0
		}
		state = &refState{
			kind: sample.Kind, hostID: sample.HostID, deviceID: sample.DeviceID,
			epoch: sample.Epoch, in: baselineIn, out: baselineOut,
			connSeq: sample.ConnSeq, seenAt: now, closed: sample.Closed,
		}
		m.refs[sample.Reference] = state
	} else if sample.ConnSeq < state.connSeq ||
		(sample.ConnSeq == state.connSeq && sample.InBytes <= state.in && sample.OutBytes <= state.out) {
		// A lower sequence is a producer-side reset. A constant sequence is
		// the WebSocket transport's contract: one reference names one
		// connection and every drain of that connection carries the same
		// sequence, so an equal-sequence reading whose counters did not grow is
		// a repeated flush (or a reset) and starts a new baseline without
		// charging a negative delta. An equal sequence with growing cumulative
		// counters is normal progress and falls through to the delta below.
		state.connSeq = sample.ConnSeq
		state.in = sample.InBytes
		state.out = sample.OutBytes
		state.seenAt = now
		state.closed = sample.Closed
		if !state.resolved {
			m.resolveLocked(ctx, state, now)
		}
		return
	}
	var deltaIn, deltaOut uint64
	if sample.InBytes >= state.in {
		deltaIn = sample.InBytes - state.in
	}
	if sample.OutBytes >= state.out {
		deltaOut = sample.OutBytes - state.out
	}
	state.in = sample.InBytes
	state.out = sample.OutBytes
	state.connSeq = sample.ConnSeq
	state.seenAt = now
	state.closed = sample.Closed
	state.kind = sample.Kind
	state.hostID = sample.HostID
	state.deviceID = sample.DeviceID
	if !state.resolved {
		m.resolveLocked(ctx, state, now)
	}
	if !state.resolved {
		m.bufferLocked(state, deltaIn, deltaOut, now)
		return
	}
	m.addLocked(state.workspace, RelayMeter, deltaIn, deltaOut, now)
}

func (m *Meter) resolveLocked(ctx context.Context, state *refState, now time.Time) {
	var (
		workspace string
		err       error
	)
	if state.kind == KindHost {
		if state.hostID == "" {
			return
		}
		var enrollment store.ExternalEnrollment
		enrollment, err = m.resolver.Enrollment(ctx, state.hostID)
		workspace = enrollment.WorkspaceID
	} else {
		if state.deviceID == "" {
			return
		}
		workspace, err = m.resolver.WorkspaceForDevice(ctx, state.hostID, state.deviceID)
	}
	if err != nil || workspace == "" {
		return
	}
	state.resolved = true
	state.workspace = workspace
	if state.pendingIn > 0 || state.pendingOut > 0 {
		m.addLocked(workspace, RelayMeter, state.pendingIn, state.pendingOut, now)
		state.pendingIn, state.pendingOut = 0, 0
		if m.unresolved > 0 {
			m.unresolved--
		}
		m.setUnresolvedGauge()
	}
	state.pendingAt = time.Time{}
}

func (m *Meter) bufferLocked(state *refState, in, out uint64, now time.Time) {
	if in == 0 && out == 0 {
		return
	}
	if state.pendingIn == 0 && state.pendingOut == 0 {
		state.pendingAt = now
		m.unresolved++
	}
	state.pendingIn += in
	state.pendingOut += out
	for m.unresolved > m.cfg.MaxUnresolvedRefs {
		if !m.dropOldestUnresolvedLocked() {
			break
		}
	}
	m.setUnresolvedGauge()
}

// dropOldestUnresolvedLocked drops one buffered reference and reports its
// bytes as the unattributed remainder. It returns false when nothing is
// buffered.
func (m *Meter) dropOldestUnresolvedLocked() bool {
	var oldest *refState
	for _, state := range m.refs {
		if state.pendingIn == 0 && state.pendingOut == 0 {
			continue
		}
		if oldest == nil || state.pendingAt.Before(oldest.pendingAt) {
			oldest = state
		}
	}
	if oldest == nil {
		return false
	}
	m.dropUnresolvedLocked(oldest, "overflow")
	return true
}

func (m *Meter) dropUnresolvedLocked(state *refState, reason string) {
	bytes := state.pendingIn + state.pendingOut
	state.pendingIn, state.pendingOut = 0, 0
	state.pendingAt = time.Time{}
	if m.unresolved > 0 {
		m.unresolved--
	}
	if m.metrics != nil {
		m.metrics.MeterUnattributedBytes.WithLabelValues(reason).Add(float64(bytes))
	}
	m.setUnresolvedGauge()
	m.logger.Debug("unattributed usage dropped", "reason", reason)
}

func (m *Meter) setUnresolvedGauge() {
	if m.metrics != nil {
		m.metrics.MeterUnresolvedRefs.Set(float64(m.unresolved))
	}
}

func (m *Meter) addLocked(workspace, meter string, in, out uint64, now time.Time) {
	if workspace == "" || meter == "" || (in == 0 && out == 0) {
		return
	}
	key := windowKey{workspace: workspace, meter: meter, start: now.Truncate(time.Minute)}
	current := m.windows[key]
	if current == nil {
		current = &window{}
		m.windows[key] = current
	}
	current.in += in
	current.out += out
}

func (m *Meter) expire(now time.Time) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for key, state := range m.refs {
		if state.pendingIn > 0 || state.pendingOut > 0 {
			if !state.pendingAt.IsZero() && now.Sub(state.pendingAt) >= m.cfg.UnresolvedTTL {
				m.dropUnresolvedLocked(state, "expired")
			}
			continue
		}
		if state.resolved {
			if state.closed {
				// The transport delivered this connection's final cumulative
				// reading; the reference is never reported again. Drop the
				// baseline so dead-connection churn cannot evict a live one.
				delete(m.refs, key)
				continue
			}
			// Keep the baseline: a live but quiet connection can report a much
			// later cumulative line, and dropping the baseline would lose the
			// bytes since the previous report.
			continue
		}
		// An unresolved reference with nothing buffered can never attribute a
		// later delta; drop it so a transient resolver failure does not leak
		// one entry per connection reference for the process lifetime.
		if now.Sub(state.seenAt) >= m.cfg.RefIdleTimeout {
			delete(m.refs, key)
		}
	}
	if excess := len(m.refs) - m.cfg.MaxRefs; excess > 0 {
		m.evictOldestResolvedLocked(excess)
	}
}

// evictOldestResolvedLocked removes count resolved baselines with the oldest
// last-seen time. It runs only when the retained map exceeds MaxRefs, so normal
// operation never drops a baseline. Each evicted open baseline keeps its
// last-charged counters in the bounded archive so a later reading resumes from
// them instead of re-charging the whole cumulative counter.
func (m *Meter) evictOldestResolvedLocked(count int) {
	type candidate struct {
		key    string
		seenAt time.Time
	}
	oldest := make([]candidate, 0, len(m.refs))
	for key, state := range m.refs {
		if state.resolved && state.pendingIn == 0 && state.pendingOut == 0 {
			oldest = append(oldest, candidate{key: key, seenAt: state.seenAt})
		}
	}
	sort.Slice(oldest, func(i, j int) bool { return oldest[i].seenAt.Before(oldest[j].seenAt) })
	if count > len(oldest) {
		count = len(oldest)
	}
	for index := 0; index < count; index++ {
		state := m.refs[oldest[index].key]
		delete(m.refs, oldest[index].key)
		if state == nil || state.closed || !state.resolved {
			continue
		}
		m.archiveLocked(oldest[index].key, *state)
	}
}

// archiveLocked remembers an evicted baseline's last-charged counters. The
// archive is bounded by MaxRefs; its oldest entries are dropped first.
func (m *Meter) archiveLocked(key string, state refState) {
	if m.archive == nil {
		m.archive = map[string]*refState{}
	}
	state.pendingIn, state.pendingOut = 0, 0
	state.pendingAt = time.Time{}
	copied := state
	m.archive[key] = &copied
	m.pruneArchiveLocked()
}

// pruneArchiveLocked bounds the archive to MaxRefs entries.
func (m *Meter) pruneArchiveLocked() {
	limit := m.cfg.MaxRefs
	if len(m.archive) <= limit {
		return
	}
	m.archiveEvicted = true
	type candidate struct {
		key    string
		seenAt time.Time
	}
	oldest := make([]candidate, 0, len(m.archive))
	for key, state := range m.archive {
		oldest = append(oldest, candidate{key: key, seenAt: state.seenAt})
	}
	sort.Slice(oldest, func(i, j int) bool { return oldest[i].seenAt.Before(oldest[j].seenAt) })
	for index := 0; index < len(oldest)-limit; index++ {
		delete(m.archive, oldest[index].key)
	}
}

type snapshotSample struct {
	key windowKey
	in  uint64
	out uint64
}

func (m *Meter) report(ctx context.Context, now time.Time) {
	// Replay a previously failed batch first. Central may have booked it
	// before the response was lost and ignores the duplicate payload, so the
	// bytes accrued since that attempt must wait for a later sequence.
	if pending := m.pendingBatch(); pending != nil {
		if !m.reportBatch(ctx, now, pending) {
			return
		}
		m.clearPending()
	}
	m.mu.Lock()
	snapshot := make([]snapshotSample, 0, len(m.windows))
	for key, value := range m.windows {
		if value.in == 0 && value.out == 0 {
			continue
		}
		snapshot = append(snapshot, snapshotSample{key: key, in: value.in, out: value.out})
	}
	m.mu.Unlock()
	if len(snapshot) == 0 {
		// An idle node has no in-memory windows, but a batch persisted before a
		// restart may still await acknowledgement. Drain it on this tick.
		m.flushPendingUsage(ctx)
		return
	}
	sort.Slice(snapshot, func(i, j int) bool {
		if snapshot[i].key.workspace != snapshot[j].key.workspace {
			return snapshot[i].key.workspace < snapshot[j].key.workspace
		}
		if !snapshot[i].key.start.Equal(snapshot[j].key.start) {
			return snapshot[i].key.start.Before(snapshot[j].key.start)
		}
		return snapshot[i].key.meter < snapshot[j].key.meter
	})
	for start := 0; start < len(snapshot); start += m.cfg.SamplesPerBatch {
		end := start + m.cfg.SamplesPerBatch
		if end > len(snapshot) {
			end = len(snapshot)
		}
		batch := snapshot[start:end]
		if !m.reportBatch(ctx, now, batch) {
			// Freeze the failed batch so its retry replays the same payload
			// under the same sequence; later traffic remains in m.windows.
			m.setPending(batch)
			return
		}
	}
}

// flushPendingUsage asks a durable-outbox reporter to settle a persisted batch
// when this process has no in-memory windows to report. Reporters without the
// optional drain surface keep their previous no-op idle behavior.
func (m *Meter) flushPendingUsage(ctx context.Context) {
	flusher, ok := m.reporter.(PendingUsageFlusher)
	if !ok {
		return
	}
	settled, err := flusher.FlushPending(ctx)
	switch {
	case err == nil:
		if settled {
			m.countBatch("enqueued")
		}
		return
	case errors.Is(err, ErrUsageTerminal):
		m.countBatch("dropped")
		m.logger.Error("usage batch booked no samples; windows discarded", "error", err.Error())
	default:
		m.countBatch("failed")
		m.logger.Warn("pending usage batch report failed; kept for retry", "error", err.Error())
	}
}

// pendingBatch returns a copy of the failed batch retained for replay.
func (m *Meter) pendingBatch() []snapshotSample {
	m.mu.Lock()
	defer m.mu.Unlock()
	if len(m.pending) == 0 {
		return nil
	}
	return append([]snapshotSample(nil), m.pending...)
}

// setPending retains one failed batch for replay on the next report cadence.
func (m *Meter) setPending(batch []snapshotSample) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.pending = append([]snapshotSample(nil), batch...)
}

// clearPending drops the retained batch after Central accepted or terminally
// dropped it.
func (m *Meter) clearPending() {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.pending = nil
}

func (m *Meter) reportBatch(ctx context.Context, _ time.Time, samples []snapshotSample) bool {
	batch := make([]UsageSample, 0, len(samples))
	for _, sample := range samples {
		batch = append(batch, UsageSample{
			WorkspaceID:       sample.key.workspace,
			Meter:             sample.key.meter,
			BytesIn:           sample.in,
			BytesOut:          sample.out,
			WindowStartUnixMs: sample.key.start.UnixMilli(),
			WindowEndUnixMs:   sample.key.start.Add(time.Minute).UnixMilli(),
		})
	}
	if err := m.reporter.ReportUsage(ctx, batch); err != nil {
		if errors.Is(err, ErrUsageTerminal) {
			m.countBatch("dropped")
			m.logger.Error("usage batch booked no samples; windows discarded", "error", err.Error())
			m.consumeWindows(samples)
			return true
		}
		m.countBatch("failed")
		m.logger.Warn("usage batch report failed; windows kept for retry", "error", err.Error())
		return false
	}
	m.countBatch("enqueued")
	m.consumeWindows(samples)
	return true
}

// consumeWindows subtracts an accepted batch from the pending windows.
func (m *Meter) consumeWindows(samples []snapshotSample) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, sample := range samples {
		current := m.windows[sample.key]
		if current == nil {
			continue
		}
		if current.in >= sample.in {
			current.in -= sample.in
		} else {
			current.in = 0
		}
		if current.out >= sample.out {
			current.out -= sample.out
		} else {
			current.out = 0
		}
		if current.in == 0 && current.out == 0 {
			delete(m.windows, sample.key)
		}
	}
}

func (m *Meter) countIngest(result string) {
	if m.metrics != nil {
		m.metrics.MeterIngest.WithLabelValues(result).Inc()
	}
}

func (m *Meter) countBatch(result string) {
	if m.metrics != nil {
		m.metrics.MeterBatches.WithLabelValues(result).Inc()
	}
}
