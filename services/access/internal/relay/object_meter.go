package relay

// Object metering, object-block enforcement and the per-workspace in-flight
// reservation cap. The relay owns the transfer boundary, so it is the only
// place that knows an S3 download plan was actually issued or an access-http
// body streamed through this node.

import (
	"context"
	"errors"
	"io"
	"sync"
	"sync/atomic"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

const (
	// ObjectMeterName is the durable usage meter for S3 download bytes. It must
	// match the meter package's object meter constant.
	ObjectMeterName = "object"
	// RelayMeterName is the durable usage meter for bytes that stream through
	// this node (access-http uploads and downloads). It must match the meter
	// package's relay meter constant.
	RelayMeterName = "relay"
	// DefaultMaxInflightObjects bounds concurrent object reservations per
	// workspace when the configuration leaves the cap unset.
	DefaultMaxInflightObjects = 8
	defaultObjectPresignTTL   = 10 * time.Minute
)

var (
	// ErrObjectQuota reports an active object block. The HTTP layer turns the
	// concrete ObjectQuotaError into the typed quota_exhausted refusal.
	ErrObjectQuota = errors.New("relay object quota exhausted")
	// ErrRelayQuota reports an active relay block on an access-http transfer.
	ErrRelayQuota = errors.New("relay traffic quota exhausted")
	// ErrTooManyInflightObjects reports that a workspace already holds its
	// configured number of live reservations. The refusal is explicit so the
	// caller backs off instead of a reservation being silently dropped.
	ErrTooManyInflightObjects = errors.New("too many in-flight relay objects")
)

// ObjectQuotaError carries the absolute reset time Cloud set on the workspace's
// object block. It is a terminal cost-control refusal, not a credential error.
type ObjectQuotaError struct {
	ResetAt time.Time
}

func (e *ObjectQuotaError) Error() string { return ErrObjectQuota.Error() }

// Is keeps errors.Is(err, ErrObjectQuota) working through the concrete type.
func (e *ObjectQuotaError) Is(target error) bool { return target == ErrObjectQuota }

// RelayQuotaError carries the absolute reset time Cloud set on the workspace's
// relay block. It is a terminal cost-control refusal, not a credential error.
type RelayQuotaError struct {
	ResetAt time.Time
}

func (e *RelayQuotaError) Error() string { return ErrRelayQuota.Error() }

// Is keeps errors.Is(err, ErrRelayQuota) working through the concrete type.
func (e *RelayQuotaError) Is(target error) bool { return target == ErrRelayQuota }

// ObjectQuota is the narrow store seam for object admission. The store owns
// workspace attribution, the durable block row, the idempotent download charge
// and the live-reservation count.
type ObjectQuota interface {
	WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error)
	ActiveWorkspaceBlock(ctx context.Context, workspaceID, meter string, now time.Time) (store.WorkspaceBlock, bool, error)
	ChargeObjectDownload(ctx context.Context, objectID, deviceID string, now, expiresAt time.Time) (bool, error)
	CountActiveWorkspaceObjects(ctx context.Context, workspaceID string, now time.Time) (int, error)
}

// TrafficMeter is the usage sink. Relay bytes are access-http object streams;
// object bytes are S3 download charges. A nil sink disables both.
type TrafficMeter interface {
	RecordRelayBytes(ctx context.Context, workspace string, in, out uint64)
	RecordObjectDownload(ctx context.Context, workspace string, bytes uint64, at time.Time)
}

// workspaceGate serializes reservation admission for one workspace so the
// durable live count cannot race two reservations through the same free slot.
// Access owns one node-local SQLite database, so an in-process gate plus a
// durable count is complete for this deployment.
type workspaceGate struct {
	mu   sync.Mutex
	refs int
}

type inflightGate struct {
	mu    sync.Mutex
	gates map[string]*workspaceGate
}

// acquire returns a release function for one workspace gate. The returned
// function must be called exactly once; the map entry disappears when the last
// holder releases it, keeping the registry bounded by concurrent workspaces.
func (g *inflightGate) acquire(workspace string) func() {
	g.mu.Lock()
	gate := g.gates[workspace]
	if gate == nil {
		gate = &workspaceGate{}
		g.gates[workspace] = gate
	}
	gate.refs++
	g.mu.Unlock()

	gate.mu.Lock()
	return func() {
		gate.mu.Unlock()
		g.mu.Lock()
		gate.refs--
		if gate.refs == 0 {
			delete(g.gates, workspace)
		}
		g.mu.Unlock()
	}
}

// workspaceFor resolves the workspace that owns an object's Host/Device grant.
// Missing attribution and store errors are fail-open: quota is cost protection,
// never an authorization input.
func (s *Service) workspaceFor(ctx context.Context, hostID, deviceID string) string {
	if s == nil || s.quota == nil || deviceID == "" {
		return ""
	}
	workspace, err := s.quota.WorkspaceForDevice(ctx, hostID, deviceID)
	if err != nil {
		if !errors.Is(err, store.ErrNotFound) {
			s.logDebug("object workspace attribution unavailable", err)
		}
		return ""
	}
	return workspace
}

// checkObjectBlock refuses a new reservation or S3 plan when the workspace has
// an active object block. A store error fails open.
func (s *Service) checkObjectBlock(ctx context.Context, workspace string) error {
	if s == nil || s.quota == nil || workspace == "" {
		return nil
	}
	now := s.now()
	block, ok, err := s.quota.ActiveWorkspaceBlock(ctx, workspace, ObjectMeterName, now)
	if err != nil {
		s.logDebug("object block check failed", err)
		return nil
	}
	if !ok || !block.Blocked || !block.Until.After(now) {
		return nil
	}
	return &ObjectQuotaError{ResetAt: block.Until}
}

// checkRelayBlock refuses an access-http object transfer when the workspace has
// an active relay block. The device WebSocket and Host authority routes already
// deny a blocked workspace; access-http object bytes are relay-meter bytes and
// must be refused here too, or a blocked workspace keeps paying for them. A
// store error fails open for the same reason as the object check.
func (s *Service) checkRelayBlock(ctx context.Context, workspace string) error {
	if s == nil || s.quota == nil || workspace == "" {
		return nil
	}
	now := s.now()
	block, ok, err := s.quota.ActiveWorkspaceBlock(ctx, workspace, RelayMeterName, now)
	if err != nil {
		s.logDebug("relay block check failed", err)
		return nil
	}
	if !ok || !block.Blocked || !block.Until.After(now) {
		return nil
	}
	return &RelayQuotaError{ResetAt: block.Until}
}

// admitInflight takes the per-workspace admission gate and checks the durable
// live-reservation count. The caller defers the returned release across the
// backend reservation, so two concurrent requests cannot both consume the last
// free slot. A count error fails open but keeps the gate until release.
func (s *Service) admitInflight(ctx context.Context, workspace string) (func(), error) {
	if s == nil || s.quota == nil || workspace == "" || s.inflight == nil {
		return func() {}, nil
	}
	release := s.inflight.acquire(workspace)
	active, err := s.quota.CountActiveWorkspaceObjects(ctx, workspace, s.now())
	if err != nil {
		s.logDebug("object in-flight count unavailable", err)
		return release, nil
	}
	if active >= s.maxInflight {
		release()
		return nil, ErrTooManyInflightObjects
	}
	return release, nil
}

// recordUpload records an upload without charging the object meter. The
// observation stream and access-stage metrics already carry the bytes; this
// log gives an operator the same fact without an object id.
func (s *Service) recordUpload(workspace string, bytes int64, stage string) {
	if s == nil || bytes <= 0 {
		return
	}
	if s.logger != nil {
		s.logger.Debug("object upload recorded", "stage", stage, "bytes", bytes, "workspace", workspace)
	}
}

// chargeObjectPlan charges one successful S3 download plan. The charge is
// idempotent per (object, device) inside the presign TTL: only a newly inserted
// (or expired-row replacement) charge reaches the object window. A store error
// fails open and never withholds the already-issued plan.
func (s *Service) chargeObjectPlan(ctx context.Context, object store.PayloadObject, workspace string) {
	if s == nil || s.meter == nil || s.quota == nil || workspace == "" || object.Length <= 0 {
		return
	}
	now := s.now()
	ttl := s.config.PresignTTL
	if ttl <= 0 {
		ttl = defaultObjectPresignTTL
	}
	chargeCtx := context.WithoutCancel(ctx)
	inserted, err := s.quota.ChargeObjectDownload(chargeCtx, object.ObjectID, object.DeviceID, now, now.Add(ttl))
	if err != nil {
		s.logDebug("object download charge failed", err)
		return
	}
	if !inserted {
		return
	}
	s.meter.RecordObjectDownload(chargeCtx, workspace, uint64(object.Length), now)
	if s.logger != nil {
		s.logger.Debug("object download charged", "bytes", object.Length, "workspace", workspace)
	}
}

// recordAccessHTTPRelay attributes an access-http upload or download stream to
// the object's workspace in the relay window. S3 plans never reach this path,
// so object bytes are never charged to the object meter in access-http mode.
func (s *Service) recordAccessHTTPRelay(workspace string, in, out uint64) {
	if s == nil || s.meter == nil || workspace == "" || (in == 0 && out == 0) {
		return
	}
	s.meter.RecordRelayBytes(context.Background(), workspace, in, out)
}

func (s *Service) logDebug(message string, err error) {
	if s != nil && s.logger != nil && err != nil {
		s.logger.Debug(message, "error", err.Error())
	}
}

// relayStreamMeter counts bytes actually delivered from an access-http object
// stream and records them once when the reader reaches EOF or is closed. A
// truncated download records only the bytes the client received.
type relayStreamMeter struct {
	io.ReadCloser
	workspace string
	meter     TrafficMeter
	read      atomic.Uint64
	once      sync.Once
}

func (r *relayStreamMeter) Read(buffer []byte) (int, error) {
	n, err := r.ReadCloser.Read(buffer)
	if n > 0 {
		r.read.Add(uint64(n))
	}
	if errors.Is(err, io.EOF) {
		r.flush()
	}
	return n, err
}

func (r *relayStreamMeter) Close() error {
	r.flush()
	return r.ReadCloser.Close()
}

func (r *relayStreamMeter) flush() {
	r.once.Do(func() {
		if bytes := r.read.Load(); bytes > 0 && r.meter != nil {
			r.meter.RecordRelayBytes(context.Background(), r.workspace, 0, bytes)
		}
	})
}
