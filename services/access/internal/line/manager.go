// Package line projects committed grants onto the Mosquitto line. Access is the
// only policy writer; this package builds the broker policy, acknowledges
// application, reconciles after failure and keeps presence ordered.
package line

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/policy"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Store is the durable grant source used for projection and reconciliation.
type Store interface {
	ListAdmissionGrants(ctx context.Context) ([]store.AdmissionGrant, error)
	ListDeviceGrants(ctx context.Context, deviceID string) ([]store.AdmissionGrant, error)
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
}

// Applier is the admission boundary updated after a confirmed pairing.
type Applier interface {
	Allow(ctx context.Context, hostID, deviceID string) error
}

// Config bounds broker policy work.
type Config struct {
	// PolicyTTL is passed to the broker with each policy update. It must stay
	// below the broker's configured validity window.
	PolicyTTL time.Duration
	// Timeout bounds one control operation.
	Timeout time.Duration
}

// SessionPolicy projects the explicit managed Device policy for one broker
// session. A missing publisher is a startup error, never a silent projection.
type SessionPolicy func(context.Context, string, string) policy.ManagedResult

// Manager owns broker policy projection and reconciliation.
type managedScope struct{ device, session string }

type Manager struct {
	sessionPolicy SessionPolicy
	store         Store
	control       *broker.Control
	applier       Applier
	presence      *broker.Presence
	cfg           Config
	metrics       *diagnostics.Metrics
	masker        *diagnostics.Masker
	logger        *slog.Logger

	appliedMu       sync.Mutex
	applied         map[string]uint64
	pairingPolicies chan string
	managedMu       sync.Mutex
	managedJobs     map[managedScope]bool
	managedWork     sync.WaitGroup
}

// Dependencies wires a line manager.
type Dependencies struct {
	Store     Store
	Control   *broker.Control
	Admission Applier
	Presence  *broker.Presence
	Config    Config
	Metrics   *diagnostics.Metrics
	Masker    *diagnostics.Masker
	Logger    *slog.Logger
}

// New constructs a line manager.
func New(deps Dependencies) (*Manager, error) {
	if deps.Store == nil || deps.Control == nil || deps.Admission == nil || deps.Presence == nil {
		return nil, errors.New("line: store, control, admission and presence are required")
	}
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	if deps.Masker == nil {
		deps.Masker = diagnostics.NewMasker()
	}
	if deps.Config.PolicyTTL <= 0 {
		deps.Config.PolicyTTL = 10 * time.Second
	}
	if deps.Config.Timeout <= 0 {
		deps.Config.Timeout = 5 * time.Second
	}
	return &Manager{
		store:           deps.Store,
		control:         deps.Control,
		applier:         deps.Admission,
		presence:        deps.Presence,
		cfg:             deps.Config,
		metrics:         deps.Metrics,
		masker:          deps.Masker,
		logger:          deps.Logger,
		applied:         map[string]uint64{},
		pairingPolicies: make(chan string, 32),
		managedJobs:     make(map[managedScope]bool),
	}, nil
}

// SetSessionPolicy wires managed projection before the broker starts.
func (m *Manager) SetSessionPolicy(project SessionPolicy) {
	m.sessionPolicy = project
}

// ValidateManagedSessions fails closed when external mode was configured
// without a managed broker policy publisher.
func (m *Manager) ValidateManagedSessions() error {
	if m == nil || m.sessionPolicy == nil {
		return errors.New("line: managed broker policy publisher is required")
	}
	return nil
}

func (m *Manager) request(ctx context.Context, op string, fields ...string) (*broker.ControlReply, error) {
	requestCtx, cancel := context.WithTimeout(ctx, m.cfg.Timeout)
	defer cancel()
	return m.control.Request(requestCtx, op, fields)
}

func (m *Manager) snapshot(ctx context.Context, op string) (*broker.ControlReply, error) {
	var snapshot *broker.ControlReply
	var fields []string
	var previous uint64
	for {
		page, err := m.request(ctx, op, fields...)
		if err != nil {
			return nil, fmt.Errorf("line: broker %s: %w", op, err)
		}
		if page.Epoch == "" {
			return nil, errors.New("line: broker does not report a process epoch")
		}
		if snapshot == nil {
			// Keep the first page's sequence as the lower boundary. Presence
			// events observed after that boundary still win over snapshot rows.
			snapshot = page
			if m.sessionPolicy != nil && (page.Fields["session_capability"] != "1" ||
				page.Fields["managed_policy_lease"] != "1") {
				return nil, errors.New("line: broker does not support independent managed session policy leases")
			}
		} else {
			if page.Epoch != snapshot.Epoch {
				return nil, errors.New("line: broker epoch changed during snapshot")
			}
			snapshot.Clients = append(snapshot.Clients, page.Clients...)
		}
		cursor := page.Fields["before"]
		if cursor == "" {
			return snapshot, nil
		}
		next, err := strconv.ParseUint(cursor, 10, 64)
		if err != nil || next == 0 || (previous != 0 && next >= previous) {
			return nil, errors.New("line: broker snapshot did not advance")
		}
		previous = next
		fields = []string{"before " + cursor}
	}
}

// Reconcile verifies the broker epoch and durable grants before making the
// line available. Managed sessions have their own policy leases.
func (m *Manager) Reconcile(ctx context.Context) error {
	snapshot, err := m.snapshot(ctx, "snapshot")
	if err != nil {
		m.metrics.AdmissionReconcileErrors.Inc()
		return err
	}
	m.presence.SetBrokerEpoch(snapshot.Epoch)
	m.presence.ApplySnapshot(snapshot.Clients, snapshot.Sequence)

	/* Only live broker connections need a policy projection. Historical or
	 * revoked grants must not turn reconciliation into an O(all grants) sweep
	 * that competes with forwarding, so group durable grants once and then
	 * visit connected device clients only. */
	grants, err := m.store.ListAdmissionGrants(ctx)
	if err != nil {
		m.metrics.AdmissionReconcileErrors.Inc()
		return fmt.Errorf("line: list grants: %w", err)
	}
	grouped := map[string][]store.AdmissionGrant{}
	var revision uint64
	for _, grant := range grants {
		if !grant.Active {
			continue
		}
		grouped[grant.DeviceID] = append(grouped[grant.DeviceID], grant)
		if value := policy.Revision(grant); value > revision {
			revision = value
		}
	}
	projected := 0
	for _, client := range snapshot.Clients {
		if client.Kind != policy.KindDevice || client.State != "connected" ||
			client.DeviceID == "" || client.SessionID != "" {
			continue
		}
		deviceGrants := grouped[client.DeviceID]
		if len(deviceGrants) == 0 {
			// A connected device with no live grant is stale; clear its policy
			// and close it rather than leaving an unqualified connection.
			m.forget(client.DeviceID)
			if _, err := m.request(ctx, "remove", "client "+client.ClientID, "kick 1"); err != nil && !isNotConnected(err) {
				m.metrics.AdmissionReconcileErrors.Inc()
				return fmt.Errorf("line: remove stale device policy: %w", err)
			}
			continue
		}
		connection := policy.Build(policy.KindDevice, "", client.DeviceID, deviceGrants)
		if m.currentlyApplied(client.DeviceID, connection.Revision) {
			continue
		}
		if _, err := m.request(ctx, "set", policy.ControlMessages(connection, client.ClientID, int(m.cfg.PolicyTTL.Milliseconds()))...); err != nil {
			if !isNotConnected(err) {
				m.metrics.AdmissionReconcileErrors.Inc()
				return fmt.Errorf("line: set device policy: %w", err)
			}
			continue
		}
		m.recordApplied(client.DeviceID, connection.Revision)
		projected++
	}
	if _, err := m.request(ctx, "ping", "epoch "+snapshot.Epoch, fmt.Sprintf("revision %d", revision)); err != nil {
		m.metrics.AdmissionReconcileErrors.Inc()
		return fmt.Errorf("line: ping: %w", err)
	}
	if projected > 0 {
		m.logger.Info("line policy reconciled", "connected_devices", len(snapshot.Clients), "projected", projected, "revision", revision)
	} else {
		m.logger.Debug("line policy reconciled", "connected_devices", len(snapshot.Clients), "projected", projected, "revision", revision)
	}
	return nil
}

// ReconcileManaged schedules at most one renewal per managed session.
// Slow policy reads cannot hold up another session's renewal or the next scan.
func (m *Manager) ReconcileManaged(ctx context.Context) error {
	if m.sessionPolicy == nil {
		return nil
	}
	snapshot, err := m.snapshot(ctx, "managed_snapshot")
	if err != nil {
		return err
	}
	sessions := make(map[managedScope][]broker.SnapshotClient)
	for _, client := range snapshot.Clients {
		if client.Kind == policy.KindDevice && client.State == "connected" &&
			client.DeviceID != "" && client.SessionID != "" {
			key := managedScope{client.DeviceID, client.SessionID}
			sessions[key] = append(sessions[key], client)
		}
	}
	for key, clients := range sessions {
		m.managedMu.Lock()
		if ctx.Err() != nil || m.managedJobs[key] {
			m.managedMu.Unlock()
			continue
		}
		m.managedJobs[key] = true
		m.managedMu.Unlock()
		m.managedWork.Go(func() {
			defer func() {
				m.managedMu.Lock()
				delete(m.managedJobs, key)
				m.managedMu.Unlock()
			}()
			if err := m.reconcileManagedSession(ctx, key.device, key.session, clients); err != nil {
				m.metrics.AdmissionReconcileErrors.Inc()
				m.logger.Warn("managed session policy renewal failed", "error", err.Error())
			}
		})
	}
	return nil
}

// WaitManaged waits for in-flight renewals after the scan loop has stopped.
func (m *Manager) WaitManaged() { m.managedWork.Wait() }

func (m *Manager) reconcileManagedSession(ctx context.Context, deviceID, sessionID string, clients []broker.SnapshotClient) error {
	projectionCtx, cancel := context.WithTimeout(ctx, m.cfg.Timeout)
	decision := m.sessionPolicy(projectionCtx, sessionID, deviceID)
	cancel()
	connection := decision.Connection
	authorized := decision.Outcome == policy.ManagedAuthorized && connection.Kind == policy.KindDevice &&
		connection.SessionID == sessionID && connection.DeviceID == deviceID
	var result error
	for _, client := range clients {
		ref := broker.ConnectionRef{Epoch: client.Epoch, ID: client.ConnID}
		if !ref.Valid() {
			result = errors.Join(result, errors.New("line: managed connection is missing a valid reference"))
			continue
		}
		if !authorized {
			// Reconnect must reauthenticate. A delayed reconcile decision must
			// never close a replacement; durable logout has its own session fence.
			_, err := m.request(ctx, "remove", "client "+client.ClientID, "ref "+ref.String(), "kick 1")
			result = errors.Join(result, err)
			continue
		}
		fields := append(policy.ControlMessages(connection, client.ClientID, int(m.cfg.PolicyTTL.Milliseconds())),
			"ref "+ref.String(), "session "+connection.SessionID,
			fmt.Sprintf("session_revision %d", connection.SessionRevision),
			fmt.Sprintf("policy_sequence %d", client.PolicySequence),
			fmt.Sprintf("deadline_ms %d", connection.SessionExpiresAt))
		_, err := m.request(ctx, "set", fields...)
		result = errors.Join(result, err)
	}
	return result
}

func (m *Manager) currentlyApplied(deviceID string, revision uint64) bool {
	m.appliedMu.Lock()
	defer m.appliedMu.Unlock()
	return m.applied[deviceID] == revision
}

func (m *Manager) recordApplied(deviceID string, revision uint64) {
	m.appliedMu.Lock()
	m.applied[deviceID] = revision
	m.appliedMu.Unlock()
}

// RecordPolicy records a revision the broker installed when a connection
// authenticated, so the next reconcile does not repeat an identical projection.
func (m *Manager) RecordPolicy(deviceID string, revision uint64) {
	if deviceID == "" {
		return
	}
	m.recordApplied(deviceID, revision)
}

func (m *Manager) forget(deviceID string) {
	m.appliedMu.Lock()
	delete(m.applied, deviceID)
	m.appliedMu.Unlock()
}

// Heartbeat refreshes the broker policy validity window. Without it the broker
// fails closed after the validity window, which is the intended partition
// behavior. It also expires presence observations that outlived the cache TTL,
// so a lost disconnect cannot leave a Host or device online indefinitely when
// the snapshot reconcile loop is stalled.
func (m *Manager) Heartbeat(ctx context.Context) error {
	m.presence.Sweep()
	return m.Reconcile(ctx)
}

// ApplyPairing installs the confirmed grant into local admission before the
// pairing response is returned. The broker projection is best effort because a
// device receives its committed policy when it authenticates; doing a control
// round trip here delays the pairing COMMIT and can race the durable outbox.
func (m *Manager) ApplyPairing(ctx context.Context, hostID, deviceID string) error {
	if err := m.applier.Allow(ctx, hostID, deviceID); err != nil {
		return fmt.Errorf("line: apply pairing admission: %w", err)
	}
	select {
	case m.pairingPolicies <- deviceID:
	default:
		// Periodic reconciliation projects any updates dropped at capacity.
	}
	return nil
}

// RunPairingPolicy projects recent pairing updates until the service stops.
func (m *Manager) RunPairingPolicy(ctx context.Context) {
	for ctx.Err() == nil {
		select {
		case <-ctx.Done():
			return
		case deviceID := <-m.pairingPolicies:
			m.applyDevicePolicy(ctx, deviceID)
		}
	}
}

func (m *Manager) applyDevicePolicy(ctx context.Context, deviceID string) {
	ctx, cancel := context.WithTimeout(ctx, m.cfg.Timeout)
	defer cancel()
	grants, err := m.store.ListDeviceGrants(ctx, deviceID)
	if err != nil {
		m.metrics.AdmissionReconcileErrors.Inc()
		m.logger.Warn("line: pairing policy read failed", "error", err.Error())
		return
	}
	connection := policy.Build(policy.KindDevice, "", deviceID, grants)
	if m.currentlyApplied(deviceID, connection.Revision) {
		return
	}
	if _, err := m.request(ctx, "set", policy.ControlMessages(connection, broker.ClientIDForDevice(deviceID), int(m.cfg.PolicyTTL.Milliseconds()))...); err != nil {
		if !isNotConnected(err) {
			m.metrics.AdmissionReconcileErrors.Inc()
			m.logger.Warn("line: pairing policy projection failed", "error", err.Error())
		}
		return
	}
	m.recordApplied(deviceID, connection.Revision)
}

// RevokeGrant fences exactly one frozen Host/device grant scope and closes
// only the admitted connections that carried it. A delayed retry re-issues the
// stored generations, so a newer grant or a same-id replacement is untouched.
func (m *Manager) RevokeGrant(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return m.enforce(ctx, scope)
}

// RevokeDevice fences every frozen Host scope of a device-wide revocation and
// closes only the admitted device connections observed for that scope.
func (m *Manager) RevokeDevice(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return m.enforce(ctx, scope)
}

// RevokeHost denies every frozen grant incarnation of one disabled Host and
// closes its admitted Host connection. It is idempotent: an already closed
// session is not an error, and an empty revocation set still fences the scope.
func (m *Manager) RevokeHost(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return m.enforce(ctx, scope)
}

// enforce applies one frozen revocation scope. The base deny installs the
// generation fence even when every frozen connection is already gone; the
// conn-scoped deny closes the exact admitted instance. An absent or replaced
// connection returns ok/absent and counts as enforced for the old scope.
func (m *Manager) enforce(ctx context.Context, frozen store.RevocationScope) (store.EnforcementReceipt, error) {
	scope := frozen.Frozen()
	receipt := store.EnforcementReceipt{Scope: scope}
	grants := append([]store.ScopeGrant(nil), scope.Grants...)
	sort.SliceStable(grants, func(i, j int) bool {
		if grants[i].HostID != grants[j].HostID {
			return grants[i].HostID < grants[j].HostID
		}
		if grants[i].DeviceID != grants[j].DeviceID {
			return grants[i].DeviceID < grants[j].DeviceID
		}
		return grants[i].GrantGeneration < grants[j].GrantGeneration
	})
	for _, grant := range grants {
		deviceID := grant.DeviceID
		if deviceID == "" {
			deviceID = scope.DeviceID
		}
		if grant.HostID == "" || deviceID == "" {
			continue
		}
		m.forget(deviceID)
		// A device-wide revocation has no surviving Host scope on that
		// connection, so it must close at the Broker and let the client
		// observe an authoritative refusal. A single-grant revocation keeps
		// the connection when another Host's authority remains.
		kick := "0"
		if scope.DeviceWide {
			kick = "1"
		}
		base := []string{
			"device " + deviceID,
			fmt.Sprintf("generation %d", grant.Revision()),
			"host " + grant.HostID,
			"kick " + kick,
		}
		if _, err := m.request(ctx, "deny", base...); err != nil && !isNotConnected(err) {
			return receipt, fmt.Errorf("line: fence revoked grant: %w", err)
		}
		for _, connection := range m.currentConnections(grant.Connections) {
			reply, err := m.request(ctx, "deny",
				"device "+deviceID,
				fmt.Sprintf("generation %d", grant.Revision()),
				"host "+grant.HostID,
				fmt.Sprintf("conn %d", connection.Ref.ID),
				"kick 1",
			)
			if err != nil {
				if isNotConnected(err) {
					continue
				}
				return receipt, fmt.Errorf("line: deny revoked grant: %w", err)
			}
			if reply.Fields["matched"] != "0" {
				receipt.Applied = appendScopeConnection(receipt.Applied, connection)
			}
		}
	}
	if scope.HostConnection != nil && scope.HostConnection.Valid() {
		host := scope.HostConnection
		reply, err := m.request(ctx, "remove",
			"client "+host.ClientID,
			fmt.Sprintf("conn %d", host.Ref.ID),
			"kick 1",
		)
		if err != nil {
			if !isNotConnected(err) {
				return receipt, fmt.Errorf("line: close disabled host session: %w", err)
			}
		} else if reply.Fields["absent"] != "1" {
			receipt.Applied = appendScopeConnection(receipt.Applied, *host)
		}
	}
	receipt.Absent = len(receipt.Applied) == 0
	return receipt, nil
}

// currentConnections drops frozen references that belong to a previous broker
// epoch. Connection ids are scoped to one broker process, so a delayed
// enforcement must never target the same numeric id in a later epoch.
func (m *Manager) currentConnections(frozen []store.ScopeConnection) []store.ScopeConnection {
	epoch := m.presence.BrokerEpoch()
	out := make([]store.ScopeConnection, 0, len(frozen))
	seen := map[store.ScopeConnection]struct{}{}
	for _, connection := range frozen {
		if !connection.Valid() {
			continue
		}
		if epoch != "" && connection.Ref.Epoch != epoch {
			continue
		}
		if _, ok := seen[connection]; ok {
			continue
		}
		seen[connection] = struct{}{}
		out = append(out, connection)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].ClientID != out[j].ClientID {
			return out[i].ClientID < out[j].ClientID
		}
		return out[i].Ref.ID < out[j].Ref.ID
	})
	return out
}

func appendScopeConnection(list []store.ScopeConnection, connection store.ScopeConnection) []store.ScopeConnection {
	for _, existing := range list {
		if existing == connection {
			return list
		}
	}
	return append(list, connection)
}

func isNotConnected(err error) bool {
	if err == nil {
		return false
	}
	text := strings.ToLower(err.Error())
	return strings.Contains(text, "not_found") || strings.Contains(text, "client not connected")
}

// ErrUnavailable reports that the broker cannot confirm policy.
var ErrUnavailable = errors.New("line: broker policy unavailable")
