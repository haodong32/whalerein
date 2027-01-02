// Package control implements Access's stateless HTTPS control client against
// Central: periodic node heartbeat (registration, health/NIC, local enrollment
// and grant snapshot, workspace block pull) and direct route attach/close/
// inventory calls. There is no long-poll loop, no outbox/inbox table, and no
// digest/snapshot repair.
package control

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/blocks"
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

const (
	DefaultHeartbeatInterval = 15 * time.Second
	maxHeartbeatInterval     = 5 * time.Minute
	minTriggerInterval       = time.Second
	DefaultTimeout           = 10 * time.Second
	maxResponseBytes         = 4 << 20
)

// ErrHeartbeatRejected is returned when Central rejects a heartbeat's state
// sync (for example due to a stale report sequence) despite an HTTP 200.
var ErrHeartbeatRejected = errors.New("control: heartbeat rejected")

// advertisedReportInterval converts Central's reportIntervalMs into the
// interval Access applies, ignoring absent or sub-second values and clamping
// oversized ones to the heartbeat bound.
func advertisedReportInterval(ms int64) time.Duration {
	if ms < 1000 {
		return 0
	}
	interval := time.Duration(ms) * time.Millisecond
	if interval > maxHeartbeatInterval {
		interval = maxHeartbeatInterval
	}
	return interval
}

// Health describes one node health + NIC sample attached to each heartbeat.
type Health struct {
	Ready         bool    `json:"ready"`
	HostCount     uint32  `json:"hostCount"`
	WSConnections uint32  `json:"wsConnections,omitempty"`
	CPUPercent    float64 `json:"cpuPercent,omitempty"`
	MemPercent    float64 `json:"memPercent,omitempty"`
	Sequence      uint64  `json:"sequence"`
	BootID        string  `json:"bootId,omitempty"`
	NICInterface  string  `json:"nicInterface,omitempty"`
	NICScope      string  `json:"nicScope,omitempty"`
	NICTxBytes    uint64  `json:"nicTxBytes,omitempty"`
	NICRxBytes    uint64  `json:"nicRxBytes,omitempty"`
}

// EnrollmentSnapshot is one Host enrollment reported in a node heartbeat.
type EnrollmentSnapshot struct {
	HostID                       string   `json:"hostId"`
	WorkspaceID                  string   `json:"workspaceId"`
	State                        string   `json:"state"`
	EnrollmentRevision           string   `json:"enrollmentRevision"`
	OperationID                  string   `json:"operationId"`
	HostSigningPublicKey         string   `json:"hostSigningPublicKey"`
	HostPqPublicKey              string   `json:"hostPqPublicKey"`
	Presence                     string   `json:"presence"`
	RemovalState                 string   `json:"removalState"`
	RemovalOperationID           string   `json:"removalOperationId,omitempty"`
	RemovalEnforcedAtUnixMs      int64    `json:"removalEnforcedAtUnixMs,omitempty"`
	RevocationCount              int      `json:"revocationCount"`
	CurrentCredentialOperationID string   `json:"currentCredentialOperationId,omitempty"`
	CredentialGeneration         uint64   `json:"credentialGeneration"`
	ConnectedDeviceIDs           []string `json:"connectedDeviceIds,omitempty"`
}

// DeviceGrantSnapshot is one scoped Cloud device grant reported in a heartbeat.
type DeviceGrantSnapshot struct {
	WorkspaceID        string `json:"workspaceId"`
	HostID             string `json:"hostId"`
	DeviceID           string `json:"deviceId"`
	EnrollmentRevision string `json:"enrollmentRevision"`
	State              string `json:"state"`
	Confirmed          bool   `json:"confirmed"`
}

// HeartbeatRequest is posted to POST /api/v1/nodes/heartbeat.
type HeartbeatRequest struct {
	NodeID       string                `json:"nodeId"`
	Incarnation  string                `json:"incarnation"`
	RegionID     string                `json:"regionId"`
	HTTPSURL     string                `json:"httpsUrl"`
	WSURL        string                `json:"wsUrl"`
	Version      string                `json:"version"`
	Capacity     uint32                `json:"capacity"`
	Draining     bool                  `json:"draining"`
	Health       Health                `json:"health"`
	Enrollments  []EnrollmentSnapshot  `json:"enrollments"`
	DeviceGrants []DeviceGrantSnapshot `json:"deviceGrants"`
}

// HeartbeatResponse is returned by POST /api/v1/nodes/heartbeat.
type HeartbeatResponse struct {
	PlacementEligible     bool                 `json:"placementEligible"`
	RejectionReason       string               `json:"rejectionReason,omitempty"`
	ReportIntervalMs      int64                `json:"reportIntervalMs,omitempty"`
	ActiveWorkspaceBlocks []blocks.BlockUpdate `json:"activeWorkspaceBlocks,omitempty"`
	EvictHostIDs          []string             `json:"evictHostIds,omitempty"`
}

// SnapshotStore reads the local enrollment and grant state reported in each
// heartbeat as one consistent snapshot from a read-only store transaction.
// Every DeviceGrants Host must be present in Enrollments; control trusts this
// invariant and does not cross-filter the two sets.
type SnapshotStore interface {
	HeartbeatSnapshot(ctx context.Context) (store.HeartbeatSnapshot, error)
}

// nodeSequenceStore is the durable Central report sequence capability.
// Stores that provide it keep the sequence across restarts; stores that do not
// fall back to the in-memory clock-seeded sequence.
type nodeSequenceStore interface {
	NextNodeSequenceAt(ctx context.Context, at time.Time) (uint64, error)
}

// PresenceReader reports live Host and Device connectivity from the WebSocket
// server.
type PresenceReader interface {
	HostPresence(hostID string) (online, known bool)
	ConnectedDeviceIDs() map[string]bool
}

// Config configures the stateless control client.
type Config struct {
	BaseURL     string
	Token       string
	NodeID      string
	Incarnation string
	RegionID    string
	HTTPSURL    string
	WSURL       string
	Version     string
	Capacity    uint32
	Interval    time.Duration
	Timeout     time.Duration
	HTTP        *http.Client
	Now         func() time.Time
	Health      func(context.Context) Health
	Store       SnapshotStore
	Presence    PresenceReader
	Blocks      *blocks.BlockHandler
	// OnEvictHosts applies Central's stale-route eviction list. snapshotAt is
	// the local clock when the heartbeat state snapshot was taken: the list was
	// computed by Central from that snapshot, so a Host whose local route attach
	// is newer than snapshotAt (or still in flight/queued) must not be evicted.
	OnEvictHosts func(context.Context, []string, time.Time) error
	OnSuccess    func(time.Time)
	Logger       *slog.Logger
}

// Client talks to Central's stateless node control endpoints and implements
// route.ControlClient.
type Client struct {
	cfg         Config
	http        *http.Client
	logger      *slog.Logger
	heartbeatMu sync.Mutex
	seq         atomic.Uint64
	draining    atomic.Bool
	trigger     chan struct{}
	// reportInterval is the usage report interval most recently advertised by
	// Central, in nanoseconds. Zero means Central has not advertised one yet.
	reportInterval atomic.Int64
}

// New validates Config and constructs a control Client.
func New(cfg Config) (*Client, error) {
	if strings.TrimSpace(cfg.BaseURL) == "" || cfg.Token == "" || cfg.NodeID == "" {
		return nil, errors.New("control: base URL, node id and token are required")
	}
	parsed, err := url.Parse(cfg.BaseURL)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Host == "" {
		return nil, errors.New("control: base URL must be an absolute http or https URL")
	}
	if cfg.Interval <= 0 {
		cfg.Interval = DefaultHeartbeatInterval
	}
	if cfg.Timeout <= 0 {
		cfg.Timeout = DefaultTimeout
	}
	if cfg.HTTP == nil {
		cfg.HTTP = &http.Client{Timeout: cfg.Timeout}
	}
	if cfg.Now == nil {
		cfg.Now = func() time.Time { return time.Now().UTC() }
	}
	if cfg.Logger == nil {
		cfg.Logger = slog.Default()
	}
	return &Client{
		cfg:     cfg,
		http:    cfg.HTTP,
		logger:  cfg.Logger,
		trigger: make(chan struct{}, 1),
	}, nil
}

// SetDraining updates the advertised drain state and schedules an immediate
// heartbeat.
func (c *Client) SetDraining(draining bool) {
	if c == nil {
		return
	}
	c.draining.Store(draining)
	c.Trigger()
}

// Trigger wakes the heartbeat loop immediately so recent enrollment, pairing,
// or revocation changes become visible to Central without waiting for the next
// periodic tick.
func (c *Client) Trigger() {
	if c == nil {
		return
	}
	select {
	case c.trigger <- struct{}{}:
	default:
	}
}

// Register implements route.ControlClient by sending an immediate heartbeat.
func (c *Client) Register(ctx context.Context) error {
	_, err := c.Heartbeat(ctx)
	return err
}

// Run sends periodic heartbeats until ctx is cancelled, coalescing bursts of
// Trigger() notifications to at most one heartbeat per minTriggerInterval.
func (c *Client) Run(ctx context.Context) {
	interval := c.cfg.Interval
	timer := time.NewTimer(0)
	defer timer.Stop()
	var lastSent time.Time
	for {
		select {
		case <-ctx.Done():
			return
		case <-c.trigger:
			if !timer.Stop() {
				select {
				case <-timer.C:
				default:
				}
			}
			if !lastSent.IsZero() && !c.draining.Load() {
				if wait := minTriggerInterval - time.Since(lastSent); wait > 0 {
					debounce := time.NewTimer(wait)
					select {
					case <-ctx.Done():
						debounce.Stop()
						return
					case <-debounce.C:
					}
				}
			}
		case <-timer.C:
		}
		lastSent = time.Now()
		resp, err := c.Heartbeat(ctx)
		if err != nil {
			if ctx.Err() == nil {
				c.logger.Warn("control heartbeat failed", "error", err.Error())
			}
		} else if advertised := advertisedReportInterval(resp.ReportIntervalMs); advertised > 0 {
			interval = advertised
		}
		timer.Reset(interval)
	}
}

// ReportIntervalHint returns the usage report interval most recently
// advertised by Central in a successful heartbeat, clamped to the control
// client's bounds, or zero before Central has advertised one. The meter
// reporter reads this hint while it runs instead of keeping its static
// configured cadence when a served workspace approaches its quota.
func (c *Client) ReportIntervalHint() time.Duration {
	if c == nil {
		return 0
	}
	return time.Duration(c.reportInterval.Load())
}

// Heartbeat posts one registration + health + state snapshot to Central and
// applies any active workspace blocks returned in the response.
func (c *Client) Heartbeat(ctx context.Context) (HeartbeatResponse, error) {
	c.heartbeatMu.Lock()
	defer c.heartbeatMu.Unlock()
	req := HeartbeatRequest{
		NodeID:      c.cfg.NodeID,
		Incarnation: c.cfg.Incarnation,
		RegionID:    c.cfg.RegionID,
		HTTPSURL:    c.cfg.HTTPSURL,
		WSURL:       c.cfg.WSURL,
		Version:     c.cfg.Version,
		Capacity:    c.cfg.Capacity,
		Draining:    c.draining.Load(),
	}
	// Record when this heartbeat's local state snapshot is taken. Central
	// computes EvictHostIDs from the state reported below at commit time; a
	// Host that attaches to this node after this instant is a newer return than
	// the eviction decision and must survive its application.
	snapshotAt := c.cfg.Now().UTC()
	if c.cfg.Health != nil {
		req.Health = c.cfg.Health(ctx)
	}
	req.Health.Sequence = c.nextSequence(ctx)
	if err := c.populateState(ctx, &req); err != nil {
		return HeartbeatResponse{}, err
	}
	var resp HeartbeatResponse
	if err := c.postJSON(ctx, "/api/v1/nodes/heartbeat", req, &resp); err != nil {
		return HeartbeatResponse{}, err
	}
	if resp.RejectionReason == "stale_sequence" {
		c.logger.Warn("control heartbeat rejected", "reason", resp.RejectionReason, "sequence", req.Health.Sequence)
		return resp, fmt.Errorf("%w: %s", ErrHeartbeatRejected, resp.RejectionReason)
	}
	if interval := advertisedReportInterval(resp.ReportIntervalMs); interval > 0 {
		c.reportInterval.Store(int64(interval))
	}
	if c.cfg.Blocks != nil && len(resp.ActiveWorkspaceBlocks) > 0 {
		if err := c.cfg.Blocks.ApplyBatch(ctx, resp.ActiveWorkspaceBlocks); err != nil {
			c.logger.Warn("control heartbeat block apply failed", "error", err.Error())
		}
	}
	if c.cfg.OnEvictHosts != nil && len(resp.EvictHostIDs) > 0 {
		if err := c.cfg.OnEvictHosts(ctx, resp.EvictHostIDs, snapshotAt); err != nil {
			c.logger.Warn("control heartbeat host eviction failed", "error", err.Error())
		}
	}
	if c.cfg.OnSuccess != nil {
		c.cfg.OnSuccess(c.cfg.Now())
	}
	return resp, nil
}

// nextSequence prefers the store's durable sequence, which is seeded from
// wall-clock milliseconds on first use and advances across restarts. When that
// read fails the heartbeat still goes out with an in-process monotonic value
// above the last sequence sent, so store jitter cannot take availability down.
// The fallback is monotonic only within this process: after a restart it starts
// from the wall clock, so Central can observe a regression until the durable
// read recovers. A successful durable read therefore stays the primary source
// and seeds the in-process value, so a later failure never falls back below it.
func (c *Client) nextSequence(ctx context.Context) uint64 {
	now := c.cfg.Now()
	var nowMs uint64
	if ms := now.UnixMilli(); ms > 0 {
		nowMs = uint64(ms)
	}
	if store, ok := c.cfg.Store.(nodeSequenceStore); ok {
		next, err := store.NextNodeSequenceAt(ctx, now)
		switch {
		case err != nil:
			c.logger.Warn("control heartbeat sequence store failed; using in-process sequence", "error", err.Error())
		case next == 0:
			c.logger.Warn("control heartbeat sequence store returned zero; using in-process sequence")
		default:
			return c.advanceSequence(next, 0)
		}
	}
	return c.advanceSequence(0, nowMs)
}

// advanceSequence returns the next in-process sequence, strictly above both the
// previously sent value and any supplied floor. The durable read uses the same
// path so the two sources cannot interleave into a regression.
func (c *Client) advanceSequence(durable, nowMs uint64) uint64 {
	for {
		prev := c.seq.Load()
		next := prev + 1
		if durable > next {
			next = durable
		}
		if nowMs > next {
			next = nowMs
		}
		if c.seq.CompareAndSwap(prev, next) {
			return next
		}
	}
}

func (c *Client) populateState(ctx context.Context, req *HeartbeatRequest) error {
	if c.cfg.Store == nil {
		return nil
	}
	snapshot, err := c.cfg.Store.HeartbeatSnapshot(ctx)
	if err != nil {
		return fmt.Errorf("control: heartbeat snapshot: %w", err)
	}
	enrollments, grants := snapshot.Enrollments, snapshot.DeviceGrants
	// A target node that bootstrapped an idle-Hub migration owns a pending
	// enrollment whose current credential belongs to the recovery operation.
	// Report it only after HostReady, which runs after the route attach, so a
	// periodic heartbeat cannot make Central's stale-route check evict the
	// migrating Host from the target. Foreign device-revocation fences for the
	// same Host become visible once the enrollment exists; hide them too
	// because Central treats grant hosts as reported. The store supplies both
	// sets from one read-only transaction and guarantees every grant Host is
	// present in Enrollments; control relies on that invariant and does not
	// cross-filter the sets.
	//
	// Accepted residual: Central has no pending-migration representation, so
	// during this pre-route window the Host is absent from node_enrollments and
	// Central can observe it as awaiting enrollment/missing rather than
	// "pending on target". Reporting it early would make the stale-route check
	// evict the migrating Host. Closing this fully requires a Cloud-side
	// pending-migration state; Access keeps the hide until HostReady advances
	// readiness after a successful attach or an already-open route for the same
	// generation.
	hiddenHosts := make(map[string]bool)
	for _, enrollment := range enrollments {
		if heartbeatHidesPendingBootstrap(enrollment) {
			hiddenHosts[enrollment.HostID] = true
		}
	}
	var connectedDevices map[string]bool
	if c.cfg.Presence != nil {
		connectedDevices = c.cfg.Presence.ConnectedDeviceIDs()
	}
	confirmedByHost := map[string][]string{}
	req.DeviceGrants = make([]DeviceGrantSnapshot, 0, len(grants))
	for _, g := range grants {
		if hiddenHosts[g.HostID] {
			continue
		}
		req.DeviceGrants = append(req.DeviceGrants, DeviceGrantSnapshot{
			WorkspaceID:        g.WorkspaceID,
			HostID:             g.HostID,
			DeviceID:           g.DeviceID,
			EnrollmentRevision: g.EnrollmentRevision,
			State:              g.State,
			Confirmed:          g.Confirmed,
		})
		if g.Confirmed && connectedDevices[g.DeviceID] {
			confirmedByHost[g.HostID] = append(confirmedByHost[g.HostID], g.DeviceID)
		}
	}
	req.Enrollments = make([]EnrollmentSnapshot, 0, len(enrollments))
	for _, e := range enrollments {
		if hiddenHosts[e.HostID] {
			continue
		}
		presence := "unknown"
		if c.cfg.Presence != nil {
			if online, known := c.cfg.Presence.HostPresence(e.HostID); known {
				if online {
					presence = "online"
				} else {
					presence = "offline"
				}
			}
		}
		var enforcedAtMs int64
		if e.RemovalEnforcedAt != nil {
			enforcedAtMs = e.RemovalEnforcedAt.UnixMilli()
		}
		req.Enrollments = append(req.Enrollments, EnrollmentSnapshot{
			HostID:                       e.HostID,
			WorkspaceID:                  e.WorkspaceID,
			State:                        e.State,
			EnrollmentRevision:           e.EnrollmentRevision,
			OperationID:                  e.OperationID,
			HostSigningPublicKey:         base64.RawStdEncoding.EncodeToString(e.HostSigningPublicKey),
			HostPqPublicKey:              base64.RawStdEncoding.EncodeToString(e.HostPqPublicKey),
			Presence:                     presence,
			RemovalState:                 e.RemovalState,
			RemovalOperationID:           e.RemovalOperationID,
			RemovalEnforcedAtUnixMs:      enforcedAtMs,
			RevocationCount:              e.RevocationCount,
			CurrentCredentialOperationID: e.CurrentCredentialOperationID,
			CredentialGeneration:         e.CredentialGeneration,
			ConnectedDeviceIDs:           confirmedByHost[e.HostID],
		})
	}
	return nil
}

// heartbeatHidesPendingBootstrap reports whether a pending enrollment owns a
// credential issued by a different, later operation (a target migration
// bootstrap or a recovery that has not completed HostReady). Legacy pending
// rows without a recorded credential operation stay visible.
func heartbeatHidesPendingBootstrap(e store.ExternalEnrollment) bool {
	return e.State == "enrollment_pending" &&
		e.OperationID != "" &&
		e.CurrentCredentialOperationID != "" &&
		e.CurrentCredentialOperationID != e.OperationID
}

// Attach implements route.ControlClient.
func (c *Client) Attach(ctx context.Context, req *whalereinv1.HostRouteAttach) error {
	if req == nil {
		return errors.New("control: route attach request is required")
	}
	receipt := &whalereinv1.HostRouteAttachReceipt{}
	if err := c.postProtoJSON(ctx, "/api/v1/nodes/routes/attach", req, receipt); err != nil {
		var statusErr *httpStatusError
		if errors.As(err, &statusErr) && (statusErr.code == http.StatusConflict ||
			statusErr.code == http.StatusBadRequest ||
			statusErr.code == http.StatusForbidden ||
			statusErr.code == http.StatusNotFound ||
			statusErr.code == http.StatusUnprocessableEntity) {
			return fmt.Errorf("%w: %v", route.ErrRouteAttachRefused, err)
		}
		return err
	}
	switch receipt.GetOutcome() {
	case whalereinv1.RouteOutcome_ROUTE_OUTCOME_UNSPECIFIED,
		whalereinv1.RouteOutcome_ROUTE_COMMITTED,
		whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT:
		return nil
	default:
		return fmt.Errorf("%w: %s", route.ErrRouteAttachRefused, receipt.GetOutcome().String())
	}
}

// Close implements route.ControlClient.
func (c *Client) Close(ctx context.Context, req *whalereinv1.HostRouteClose) error {
	if req == nil {
		return errors.New("control: route close request is required")
	}
	receipt := &whalereinv1.HostRouteCloseReceipt{}
	if err := c.postProtoJSON(ctx, "/api/v1/nodes/routes/close", req, receipt); err != nil {
		return err
	}
	switch receipt.GetOutcome() {
	case whalereinv1.RouteOutcome_ROUTE_OUTCOME_UNSPECIFIED,
		whalereinv1.RouteOutcome_ROUTE_COMMITTED,
		whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT,
		whalereinv1.RouteOutcome_ROUTE_STALE:
		return nil
	default:
		return fmt.Errorf("control: route close refused: %s", receipt.GetOutcome().String())
	}
}

// Inventory implements route.ControlClient.
func (c *Client) Inventory(ctx context.Context, nodeID, incarnation string, routes []*whalereinv1.HostRoute) (*whalereinv1.NodeInventoryAck, error) {
	ack := &whalereinv1.NodeInventoryAck{}
	if err := c.postProtoJSON(ctx, "/api/v1/nodes/routes/inventory", &whalereinv1.NodeInventory{
		NodeId:      nodeID,
		Incarnation: incarnation,
		Routes:      routes,
	}, ack); err != nil {
		return nil, err
	}
	return ack, nil
}

func (c *Client) postProtoJSON(ctx context.Context, path string, body proto.Message, out proto.Message) error {
	encoded, err := protojson.Marshal(body)
	if err != nil {
		return fmt.Errorf("control: marshal %s: %w", path, err)
	}
	raw, err := c.postRaw(ctx, path, encoded)
	if err != nil {
		return err
	}
	if out != nil && len(raw) > 0 {
		if err := (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(raw, out); err != nil {
			return fmt.Errorf("control: decode %s: %w", path, err)
		}
	}
	return nil
}

func (c *Client) postJSON(ctx context.Context, path string, body any, out any) error {
	encoded, err := json.Marshal(body)
	if err != nil {
		return fmt.Errorf("control: marshal %s: %w", path, err)
	}
	raw, err := c.postRaw(ctx, path, encoded)
	if err != nil {
		return err
	}
	if out != nil && len(raw) > 0 {
		if err := json.Unmarshal(raw, out); err != nil {
			return fmt.Errorf("control: decode %s: %w", path, err)
		}
	}
	return nil
}

func (c *Client) postRaw(ctx context.Context, path string, encoded []byte) ([]byte, error) {
	endpoint := strings.TrimRight(c.cfg.BaseURL, "/") + path
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(encoded))
	if err != nil {
		return nil, fmt.Errorf("control: build %s: %w", path, err)
	}
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json")
	resp, err := c.http.Do(req)
	if err != nil {
		return nil, fmt.Errorf("control: post %s: %w", path, err)
	}
	defer func() { _ = resp.Body.Close() }()
	raw, err := io.ReadAll(io.LimitReader(resp.Body, maxResponseBytes))
	if err != nil {
		return nil, fmt.Errorf("control: read %s: %w", path, err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, &httpStatusError{path: path, code: resp.StatusCode, body: strings.TrimSpace(string(raw))}
	}
	return raw, nil
}

type httpStatusError struct {
	path string
	code int
	body string
}

func (e *httpStatusError) Error() string {
	return fmt.Sprintf("control: %s returned %d: %s", e.path, e.code, e.body)
}
