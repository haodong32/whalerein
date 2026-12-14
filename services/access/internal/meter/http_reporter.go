package meter

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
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

// HTTPReporter posts one aggregated per-workspace usage report to Central.
//
// The meter hands over one UsageBatch per report tick; this adapter keeps only
// the byte deltas, stamps the durable node sequence and POSTs them. A report
// is acknowledged with 2xx before the meter clears its windows, so a failed
// request retries the same bytes on the next tick instead of losing them.
type HTTPReporter struct {
	baseURL  string
	nodeID   string
	token    string
	interval time.Duration
	client   *http.Client
	sequence SequenceStore

	reportMu sync.Mutex
	mu       sync.Mutex
	next     uint64
	load     bool
	// incarnation scopes the batch ids of this node database. A rebuild draws
	// a new one, and a Central 409 rollback rotates it explicitly.
	incarnation string
	inflight    bool
}

// HTTPReporterConfig wires one reporter.
type HTTPReporterConfig struct {
	BaseURL  string
	NodeID   string
	Token    string
	Interval time.Duration
	Timeout  time.Duration
	Client   *http.Client
	Sequence SequenceStore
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
	return &HTTPReporter{
		baseURL:  cfg.BaseURL,
		nodeID:   cfg.NodeID,
		token:    cfg.Token,
		interval: interval,
		client:   client,
		sequence: cfg.Sequence,
	}, nil
}

// ReportInterval implements Reporter.
func (r *HTTPReporter) ReportInterval() time.Duration { return r.interval }

type usageReportPayload struct {
	NodeID      string                   `json:"nodeId"`
	Incarnation string                   `json:"incarnation"`
	Seq         uint64                   `json:"seq"`
	Samples     []usageReportPayloadItem `json:"samples"`
}

type usageReportPayloadItem struct {
	WorkspaceID       string `json:"workspaceId"`
	Meter             string `json:"meter"`
	BytesIn           uint64 `json:"bytesIn"`
	BytesOut          uint64 `json:"bytesOut"`
	WindowStartUnixMs int64  `json:"windowStartUnixMs"`
	WindowEndUnixMs   int64  `json:"windowEndUnixMs"`
}

// EnqueueEvent implements Reporter. Kind is always UsageEventKind today; any
// other kind is rejected instead of being silently dropped.
func (r *HTTPReporter) EnqueueEvent(ctx context.Context, kind string, payload *whalereinv1.NodeSyncPayload, _ string) (string, error) {
	// The meter reports from one run loop, but a caller may still retry; one
	// report at a time keeps the sequence handshake unambiguous.
	r.reportMu.Lock()
	defer r.reportMu.Unlock()
	if kind != UsageEventKind {
		return "", fmt.Errorf("meter: unsupported usage event kind %q", kind)
	}
	batch := payload.GetUsageBatch()
	if batch == nil || len(batch.GetSamples()) == 0 {
		return "", errors.New("meter: usage batch is empty")
	}
	sequence, err := r.claimSequence(ctx)
	if err != nil {
		return "", err
	}
	incarnation, err := r.claimIncarnation(ctx)
	if err != nil {
		return "", err
	}
	report := usageReportPayload{NodeID: r.nodeID, Incarnation: incarnation, Seq: sequence}
	for _, sample := range batch.GetSamples() {
		report.Samples = append(report.Samples, usageReportPayloadItem{
			WorkspaceID:       sample.GetWorkspaceId(),
			Meter:             sample.GetMeter(),
			BytesIn:           sample.GetBytesIn(),
			BytesOut:          sample.GetBytesOut(),
			WindowStartUnixMs: sample.GetWindowStartUnixMs(),
			WindowEndUnixMs:   sample.GetWindowEndUnixMs(),
		})
	}
	body, err := json.Marshal(report)
	if err != nil {
		return "", err
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, r.baseURL+"/api/v1/nodes/usage", bytes.NewReader(body))
	if err != nil {
		return "", err
	}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Authorization", "Bearer "+r.token)
	response, err := r.client.Do(request)
	if err != nil {
		return "", err
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode == http.StatusConflict {
		_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 4<<10))
		// Central saw a sequence rollback. Rotate the incarnation (which resets
		// the durable sequence) so the next tick books the retained windows
		// under a fresh batch identity instead of colliding forever.
		if _, err := r.sequence.RotateUsageReportIncarnation(ctx); err != nil {
			return "", err
		}
		r.mu.Lock()
		r.load = false
		r.next = 0
		r.incarnation = ""
		r.mu.Unlock()
		return "", fmt.Errorf("meter: usage report sequence rolled back; incarnation rotated")
	}
	if response.StatusCode < 200 || response.StatusCode > 299 {
		_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 4<<10))
		return "", fmt.Errorf("meter: usage report rejected with status %d", response.StatusCode)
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
	// repeats the same sequence, which Central deduplicates.
	if err := r.sequence.AdvanceUsageReportSequence(ctx, sequence); err != nil {
		return "", err
	}
	r.mu.Lock()
	if sequence > r.next {
		r.next = sequence
	}
	r.mu.Unlock()
	if allDropped {
		return "", fmt.Errorf("%w: booked 0 of %d samples", ErrUsageTerminal, accepted.Dropped)
	}
	return fmt.Sprintf("usage-%s-%d", incarnation, sequence), nil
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
