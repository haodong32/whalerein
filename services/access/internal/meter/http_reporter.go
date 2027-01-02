package meter

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// DefaultReportInterval is the usage report cadence when the deployment does
// not set one.
const DefaultReportInterval = 30 * time.Second

// SequenceStore persists the per-node report sequence across restarts.
type SequenceStore interface {
	UsageReportSequence(ctx context.Context) (uint64, error)
	AdvanceUsageReportSequence(ctx context.Context, sequence uint64) error
	UsageReportIncarnation(ctx context.Context) (string, error)
	RotateUsageReportIncarnation(ctx context.Context) (string, error)
}

// PendingUsageStore is the optional durable-outbox surface of SequenceStore.
// The node store implements it so the frozen payload and claimed identity of an
// unacknowledged batch survive a process crash: after restart the reporter
// replays that exact payload under its original (incarnation, seq), which
// Central deduplicates, before sending any fresh samples under a new sequence.
// A SequenceStore that omits it keeps the in-memory replay used within one
// process, but cannot close the booked-but-unacknowledged restart window.
type PendingUsageStore interface {
	PendingUsageReport(ctx context.Context) (store.PendingUsageReport, bool, error)
	SavePendingUsageReport(ctx context.Context, pending store.PendingUsageReport) error
	DeletePendingUsageReport(ctx context.Context) error
}

// HTTPReporter posts one aggregated per-workspace usage report to Central.
//
// The meter hands over one UsageBatch per report tick; this adapter keeps only
// the byte deltas, stamps the durable node sequence and POSTs them. A report
// is acknowledged with 2xx before the meter clears its windows. A failed
// request leaves the durable sequence unadvanced, so the meter replays the
// same frozen samples under that sequence on the next tick; Central
// deduplicates the batch instead of booking a changed payload. When the
// sequence store persists the pending batch, the frozen payload and its claimed
// identity also survive a restart: the next process settles that batch first
// and only then claims a fresh sequence for post-restart windows.
type HTTPReporter struct {
	baseURL            string
	nodeID             string
	token              string
	interval           time.Duration
	reportIntervalHint func() time.Duration
	client             *http.Client
	sequence           SequenceStore
	pendingStore       PendingUsageStore

	reportMu sync.Mutex
	mu       sync.Mutex
	next     uint64
	load     bool
	// incarnation scopes the batch ids of this node database. A rebuild draws
	// a new one, and a Central 409 rollback rotates it explicitly.
	incarnation string
	// pending is the in-flight batch retained until Central accepted it and the
	// durable sequence advanced. It is guarded by reportMu. pendingOwned is true
	// when this reporter created the record; a record loaded from the durable
	// outbox after a restart belongs to an earlier process and must be settled
	// under its original identity before fresh samples are sent.
	pending       *store.PendingUsageReport
	pendingOwned  bool
	pendingLoaded bool
}

// HTTPReporterConfig wires one reporter.
type HTTPReporterConfig struct {
	BaseURL  string
	NodeID   string
	Token    string
	Interval time.Duration
	// ReportIntervalHint optionally supplies the latest Cloud-advertised usage
	// report interval. A positive value overrides Interval on each meter tick.
	ReportIntervalHint func() time.Duration
	Timeout            time.Duration
	Client             *http.Client
	Sequence           SequenceStore
}

// NewHTTPReporter validates the configuration and builds the reporter.
func NewHTTPReporter(cfg HTTPReporterConfig) (*HTTPReporter, error) {
	if cfg.BaseURL == "" || cfg.NodeID == "" || cfg.Token == "" {
		return nil, errors.New("meter: usage reporter requires a base URL, node id and token")
	}
	if cfg.Sequence == nil {
		return nil, errors.New("meter: usage reporter requires a sequence store")
	}
	interval := cfg.Interval
	if interval <= 0 {
		interval = DefaultReportInterval
	}
	timeout := cfg.Timeout
	if timeout <= 0 {
		timeout = 10 * time.Second
	}
	client := cfg.Client
	if client == nil {
		client = &http.Client{Timeout: timeout}
	}
	pendingStore, _ := cfg.Sequence.(PendingUsageStore)
	return &HTTPReporter{
		baseURL:            strings.TrimRight(cfg.BaseURL, "/"),
		nodeID:             cfg.NodeID,
		token:              cfg.Token,
		interval:           interval,
		reportIntervalHint: cfg.ReportIntervalHint,
		client:             client,
		sequence:           cfg.Sequence,
		pendingStore:       pendingStore,
	}, nil
}

// ReportInterval implements Reporter. A positive Cloud hint replaces the
// configured initial cadence; the meter reads it on every tick, so a near-quota
// hint takes effect without restarting the run loop.
func (r *HTTPReporter) ReportInterval() time.Duration {
	if r.reportIntervalHint != nil {
		if hint := r.reportIntervalHint(); hint > 0 {
			return hint
		}
	}
	return r.interval
}

type usageReportPayload struct {
	NodeID      string        `json:"nodeId"`
	Incarnation string        `json:"incarnation"`
	Seq         uint64        `json:"seq"`
	Samples     []UsageSample `json:"samples"`
}

// ReportUsage implements Reporter.
func (r *HTTPReporter) ReportUsage(ctx context.Context, samples []UsageSample) error {
	// The meter reports from one run loop, but a caller may still retry; one
	// report at a time keeps the sequence handshake unambiguous.
	r.reportMu.Lock()
	defer r.reportMu.Unlock()
	if len(samples) == 0 {
		return errors.New("meter: usage batch is empty")
	}
	if err := r.loadPending(ctx); err != nil {
		return err
	}
	if r.pending != nil {
		if r.pendingOwned && pendingMatchesSamples(*r.pending, samples) {
			// The meter retries the frozen payload this process already claimed
			// an identity for; send it under that same identity so Central
			// deduplicates a booked batch instead of booking a changed payload.
			return r.send(ctx, *r.pending, true)
		}
		// A batch left by an earlier process (or a caller that changed the
		// payload) must be settled under its original identity before fresh
		// samples claim a new sequence. A terminal outcome for the retained
		// batch consumes only that batch; the fresh samples still follow.
		if err := r.send(ctx, *r.pending, false); err != nil && !errors.Is(err, ErrUsageTerminal) {
			return err
		}
	}
	sequence, err := r.claimSequence(ctx)
	if err != nil {
		return err
	}
	incarnation, err := r.claimIncarnation(ctx)
	if err != nil {
		return err
	}
	pending := store.PendingUsageReport{
		Incarnation: incarnation,
		Seq:         sequence,
		Samples:     pendingUsageSamples(samples),
	}
	// Persist the frozen payload and its claimed identity before the POST. A
	// crash after Central books it therefore replays the identical batch under
	// the same (incarnation, seq) instead of reporting post-restart windows
	// under an identity Central already booked.
	if r.pendingStore != nil {
		if err := r.pendingStore.SavePendingUsageReport(ctx, pending); err != nil {
			return fmt.Errorf("meter: persist pending usage batch: %w", err)
		}
	}
	r.pending = &pending
	r.pendingOwned = true
	return r.send(ctx, pending, true)
}

// FlushPending implements PendingUsageFlusher. It settles a batch persisted by
// this or an earlier process under its original identity without requiring
// fresh samples. No request is sent when the durable outbox is empty. A
// Central failure keeps the pending record for the next idle tick; a terminal
// all-dropped outcome advances the sequence and clears it before returning
// ErrUsageTerminal; a committed-but-lost response is replayed as a duplicate
// and cleared without booking more bytes.
func (r *HTTPReporter) FlushPending(ctx context.Context) (bool, error) {
	r.reportMu.Lock()
	defer r.reportMu.Unlock()
	if err := r.loadPending(ctx); err != nil {
		return false, err
	}
	if r.pending == nil {
		return false, nil
	}
	if err := r.send(ctx, *r.pending, r.pendingOwned); err != nil {
		return false, err
	}
	return true, nil
}

// send posts one frozen batch under its claimed identity. It advances the
// durable sequence and clears the durable pending batch only after Central
// accepted the report.
func (r *HTTPReporter) send(ctx context.Context, pending store.PendingUsageReport, owned bool) error {
	report := usageReportPayload{
		NodeID:      r.nodeID,
		Incarnation: pending.Incarnation,
		Seq:         pending.Seq,
		Samples:     usageSamplesFromPending(pending.Samples),
	}
	body, err := json.Marshal(report)
	if err != nil {
		return err
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, r.baseURL+"/api/v1/nodes/usage", bytes.NewReader(body))
	if err != nil {
		return err
	}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Authorization", "Bearer "+r.token)
	response, err := r.client.Do(request)
	if err != nil {
		return err
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode == http.StatusConflict {
		_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 4<<10))
		// Central saw a sequence rollback. Rotate the incarnation (which resets
		// the durable sequence) so the next tick books the retained windows
		// under a fresh batch identity instead of colliding forever.
		incarnation, err := r.sequence.RotateUsageReportIncarnation(ctx)
		if err != nil {
			return err
		}
		// The retained batch is rebased onto the fresh incarnation at sequence
		// one. Central rejects a sequence at or below the old high-water, so
		// the same frozen samples can be reported once under the new identity
		// (and are dropped as expired if the rollback happened long ago).
		rebased := pending
		rebased.Samples = append([]store.PendingUsageSample(nil), pending.Samples...)
		rebased.Incarnation = incarnation
		rebased.Seq = 1
		r.mu.Lock()
		r.load = false
		r.next = 0
		r.incarnation = ""
		r.mu.Unlock()
		wasOwned := r.pendingOwned
		r.pending = &rebased
		r.pendingOwned = wasOwned || owned
		if r.pendingStore != nil {
			if err := r.pendingStore.SavePendingUsageReport(ctx, rebased); err != nil {
				return fmt.Errorf("meter: usage report sequence rolled back; incarnation rotated: %w", err)
			}
		}
		return fmt.Errorf("meter: usage report sequence rolled back; incarnation rotated")
	}
	if response.StatusCode < 200 || response.StatusCode > 299 {
		_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 4<<10))
		return fmt.Errorf("meter: usage report rejected with status %d", response.StatusCode)
	}
	var accepted usageReportResponse
	allDropped := false
	if err := json.NewDecoder(io.LimitReader(response.Body, 4<<10)).Decode(&accepted); err == nil &&
		accepted.Accepted == 0 && accepted.Dropped > 0 {
		// The batch was consumed but booked nothing. Advance the sequence so the
		// unbookable windows are not retried forever, and surface the event as a
		// terminal rejection for the meter to log and discard.
		allDropped = true
	}
	// Only a booked report advances the durable sequence. A lost response
	// repeats the same sequence, which Central deduplicates; the caller must
	// therefore retry the exact samples it sent before.
	if err := r.sequence.AdvanceUsageReportSequence(ctx, pending.Seq); err != nil {
		return err
	}
	// Clear the durable pending batch only after the sequence advanced. A crash
	// between the two leaves a stale record whose replay Central deduplicates.
	if r.pendingStore != nil {
		if err := r.pendingStore.DeletePendingUsageReport(ctx); err != nil {
			return fmt.Errorf("meter: clear pending usage batch: %w", err)
		}
	}
	r.pending = nil
	r.pendingOwned = false
	r.mu.Lock()
	if owned {
		if pending.Seq > r.next {
			r.next = pending.Seq
		}
		r.incarnation = pending.Incarnation
	} else {
		// A batch replayed from an earlier process: reload the durable sequence
		// and incarnation before claiming a fresh identity.
		r.load = false
		r.next = 0
		r.incarnation = ""
	}
	r.mu.Unlock()
	if allDropped {
		return fmt.Errorf("%w: booked 0 of %d samples", ErrUsageTerminal, accepted.Dropped)
	}
	return nil
}

// loadPending reads the durable outbox once per reporter instance. A record
// present at startup was persisted by an earlier process.
func (r *HTTPReporter) loadPending(ctx context.Context) error {
	if r.pendingLoaded {
		return nil
	}
	if r.pendingStore != nil {
		pending, ok, err := r.pendingStore.PendingUsageReport(ctx)
		if err != nil {
			return fmt.Errorf("meter: load pending usage batch: %w", err)
		}
		if ok {
			copied := pending
			copied.Samples = append([]store.PendingUsageSample(nil), pending.Samples...)
			r.pending = &copied
			r.pendingOwned = false
		}
	}
	r.pendingLoaded = true
	return nil
}

func pendingUsageSamples(samples []UsageSample) []store.PendingUsageSample {
	pending := make([]store.PendingUsageSample, 0, len(samples))
	for _, sample := range samples {
		pending = append(pending, store.PendingUsageSample{
			WorkspaceID:       sample.WorkspaceID,
			Meter:             sample.Meter,
			BytesIn:           sample.BytesIn,
			BytesOut:          sample.BytesOut,
			WindowStartUnixMs: sample.WindowStartUnixMs,
			WindowEndUnixMs:   sample.WindowEndUnixMs,
		})
	}
	return pending
}

func usageSamplesFromPending(samples []store.PendingUsageSample) []UsageSample {
	usage := make([]UsageSample, 0, len(samples))
	for _, sample := range samples {
		usage = append(usage, UsageSample{
			WorkspaceID:       sample.WorkspaceID,
			Meter:             sample.Meter,
			BytesIn:           sample.BytesIn,
			BytesOut:          sample.BytesOut,
			WindowStartUnixMs: sample.WindowStartUnixMs,
			WindowEndUnixMs:   sample.WindowEndUnixMs,
		})
	}
	return usage
}

func pendingMatchesSamples(pending store.PendingUsageReport, samples []UsageSample) bool {
	if len(pending.Samples) != len(samples) {
		return false
	}
	for index := range samples {
		stored := pending.Samples[index]
		sample := samples[index]
		if stored.WorkspaceID != sample.WorkspaceID || stored.Meter != sample.Meter ||
			stored.BytesIn != sample.BytesIn || stored.BytesOut != sample.BytesOut ||
			stored.WindowStartUnixMs != sample.WindowStartUnixMs ||
			stored.WindowEndUnixMs != sample.WindowEndUnixMs {
			return false
		}
	}
	return true
}

type usageReportResponse struct {
	Accepted int `json:"accepted"`
	Dropped  int `json:"dropped"`
}

// claimIncarnation returns the durable incarnation, loading it once.
func (r *HTTPReporter) claimIncarnation(ctx context.Context) (string, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.incarnation != "" {
		return r.incarnation, nil
	}
	incarnation, err := r.sequence.UsageReportIncarnation(ctx)
	if err != nil {
		return "", err
	}
	r.incarnation = incarnation
	return incarnation, nil
}

// claimSequence returns the next unused sequence and holds it in memory until
// the report is accepted. A restart reloads the last accepted sequence.
func (r *HTTPReporter) claimSequence(ctx context.Context) (uint64, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if !r.load {
		last, err := r.sequence.UsageReportSequence(ctx)
		if err != nil {
			return 0, err
		}
		r.next = last
		r.load = true
	}
	return r.next + 1, nil
}
