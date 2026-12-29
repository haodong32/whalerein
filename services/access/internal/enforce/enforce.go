// Package enforce applies frozen revocation scopes to the in-process WebSocket
// transport. Access no longer projects policy onto an external relay: live
// channel authorization reads the durable grant state, so enforcement only has
// to fence admission and close the exact connection instances that a device-
// wide or Host-wide revocation targets.
//
// The caller commits the durable fence first. This package then closes
// connections and reports which instances it actually closed, so a receipt
// never claims an applied connection that did not exist.
package enforce

import (
	"context"
	"errors"
	"sort"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// ErrUnavailable reports an enforcer without the live transport.
var ErrUnavailable = errors.New("enforce: websocket transport is not configured")

// Admission is the in-process grant admission cache.
type Admission interface {
	Allow(ctx context.Context, hostID, deviceID string) error
	Deny(hostID, deviceID string)
	DenyDevice(deviceID string)
	// CompleteDeviceRevoke releases one provisional device-wide fence. A
	// component that installs a device fence must balance it once its own
	// enforcement work is done; otherwise the fence outlives the revocation
	// and a later confirmed pairing for that device ID is refused as if the
	// revocation were still in flight.
	CompleteDeviceRevoke(deviceID string)
}

// Registry is the live connection registry the transport owns.
type Registry interface {
	LiveRefs(match func(ws.Principal) bool) []ws.Ref
	KickRefs(match func(ws.Principal) bool, code int, reason string) []ws.Ref
	KickRef(ref ws.Ref) bool
	// DropHostScope stops deliveries for one revoked Host grant without closing
	// the device's other Host scopes.
	DropHostScope(match func(ws.Principal) bool, hostID string) int
	// DropDeviceScope stops deliveries gated by one revoked Device (including
	// Hosts subscribed to its presence lane) without closing unrelated Hosts.
	DropDeviceScope(match func(ws.Principal) bool, deviceID string) int
}

// Enforcer applies revocation scopes and pairing policy in-process.
type Enforcer struct {
	admission Admission
	registry  Registry
}

// New builds an enforcer. SetRegistry completes it once the transport exists.
func New(admission Admission) *Enforcer {
	return &Enforcer{admission: admission}
}

// SetRegistry installs the live transport. It must run during startup.
func (e *Enforcer) SetRegistry(registry Registry) {
	if e != nil {
		e.registry = registry
	}
}

// ApplyPairing admits a freshly confirmed Host/device grant immediately.
func (e *Enforcer) ApplyPairing(ctx context.Context, hostID, deviceID string) error {
	if e == nil || e.admission == nil {
		return ErrUnavailable
	}
	return e.admission.Allow(ctx, hostID, deviceID)
}

// RevokeGrant fences one exact grant. The connection is kept: the revoked Host
// scope is refused by live channel authorization while other Hosts remain.
func (e *Enforcer) RevokeGrant(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return e.enforce(scope, false, false)
}

// RevokeDevice fences every grant of one device. A device-wide revocation
// closes the device's live connections because no Host scope survives.
func (e *Enforcer) RevokeDevice(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return e.enforce(scope, true, false)
}

// RevokeHost fences a disabled Host enrollment and closes its connection.
func (e *Enforcer) RevokeHost(ctx context.Context, scope store.RevocationScope) (store.EnforcementReceipt, error) {
	return e.enforce(scope, false, true)
}

func (e *Enforcer) enforce(frozen store.RevocationScope, deviceWide, hostWide bool) (store.EnforcementReceipt, error) {
	scope := frozen.Frozen()
	receipt := store.EnforcementReceipt{Scope: scope}
	if scope.EnrollmentSuperseded {
		// A newer enrollment generation already replaced this scope. No current
		// connection, subscription or grant belongs to the old scope, so a
		// delayed retry is an idempotent success: deny nothing, drop no
		// current-generation scope, and kick no connection.
		receipt.Absent = true
		return receipt, nil
	}
	if e == nil || e.admission == nil || e.registry == nil {
		return receipt, ErrUnavailable
	}
	grants := append([]store.ScopeGrant(nil), scope.Grants...)
	sort.SliceStable(grants, func(i, j int) bool {
		if grants[i].HostID != grants[j].HostID {
			return grants[i].HostID < grants[j].HostID
		}
		return grants[i].DeviceID < grants[j].DeviceID
	})
	hostsByDevice := make(map[string]map[string]bool)
	for _, grant := range grants {
		if grant.HostID == "" || grant.DeviceID == "" {
			continue
		}
		if hostsByDevice[grant.DeviceID] == nil {
			hostsByDevice[grant.DeviceID] = make(map[string]bool)
		}
		hostsByDevice[grant.DeviceID][grant.HostID] = true
	}
	closed := map[ws.Ref]struct{}{}
	if deviceWide {
		// A Device-wide revocation closes every connection of that Device even
		// when no active grant row remained to enumerate. The durable deny and
		// the transport close both run before the loop so an empty frozen grant
		// list cannot skip enforcement.
		devices := map[string]struct{}{}
		if scope.DeviceID != "" {
			devices[scope.DeviceID] = struct{}{}
		}
		for _, grant := range grants {
			if grant.DeviceID != "" {
				devices[grant.DeviceID] = struct{}{}
			}
		}
		ids := make([]string, 0, len(devices))
		for deviceID := range devices {
			ids = append(ids, deviceID)
		}
		sort.Strings(ids)
		for _, deviceID := range ids {
			e.admission.DenyDevice(deviceID)
			for _, ref := range e.registry.KickRefs(func(p ws.Principal) bool {
				return p.DeviceID == deviceID
			}, ws.CloseRevoked, "device revoked") {
				closed[ref] = struct{}{}
			}
			// The Device's connections are closed, but a Host that followed
			// its presence lane or cached a publish allow for its data lanes
			// must also lose that Device-gated scope without closing the Host
			// connection for its other Devices.
			hosts := hostsByDevice[deviceID]
			e.registry.DropDeviceScope(func(p ws.Principal) bool {
				if p.Kind == ws.KindDevice {
					return p.DeviceID == deviceID
				}
				return p.Kind == ws.KindHost && hosts[p.HostID]
			}, deviceID)
		}
		// The caller holds its own provisional device fence across the durable
		// revocation. The enforcer's duplicate fence is only needed while its
		// own connection close runs, so release it here: an unmatched fence
		// would permanently refuse a later confirmed repair pairing for the
		// same device ID (and clear only on restart).
		for _, deviceID := range ids {
			e.admission.CompleteDeviceRevoke(deviceID)
		}
	}
	for _, grant := range grants {
		deviceID := grant.DeviceID
		if deviceID == "" {
			deviceID = scope.DeviceID
		}
		if grant.HostID == "" || deviceID == "" {
			continue
		}
		if deviceWide {
			continue
		}
		e.admission.Deny(grant.HostID, deviceID)
		e.registry.DropHostScope(func(p ws.Principal) bool {
			return p.Kind == ws.KindDevice && p.DeviceID == deviceID
		}, grant.HostID)
	}
	if hostWide && scope.HostID != "" {
		// A Host removal withdraws the Host scope from every Device too: a
		// subscription must never outlive the durable fence just because its
		// holder is not the Host connection being closed.
		e.registry.DropHostScope(func(p ws.Principal) bool {
			return p.Kind == ws.KindDevice
		}, scope.HostID)
		// Close exactly the Host connection instances frozen for this
		// enrollment. A reconnect overlap can leave several sockets live, so
		// every frozen ref is targeted. A connection admitted after the freeze
		// may belong to a re-added enrollment generation and must survive a
		// delayed retry; therefore an empty frozen set closes nothing instead
		// of guessing from the current routing table.
		targets := scope.HostConnections
		if len(targets) == 0 && scope.HostConnection != nil && scope.HostConnection.Valid() {
			targets = []store.ScopeConnection{*scope.HostConnection}
		}
		for _, target := range targets {
			if !target.Ref.Valid() {
				continue
			}
			if !e.registry.KickRef(ws.Ref{Epoch: target.Ref.Epoch, ID: target.Ref.ID}) {
				continue
			}
			clientID := target.ClientID
			if clientID == "" {
				clientID = "host:" + scope.HostID
			}
			closed[ws.Ref{Epoch: target.Ref.Epoch, ID: target.Ref.ID,
				ClientID: clientID, Kind: ws.KindHost, HostID: scope.HostID}] = struct{}{}
		}
	}
	for ref := range closed {
		receipt.Applied = append(receipt.Applied, store.ScopeConnection{
			Ref:      store.ConnectionRef{Epoch: ref.Epoch, ID: ref.ID},
			ClientID: ref.ClientID,
		})
	}
	sort.Slice(receipt.Applied, func(i, j int) bool {
		if receipt.Applied[i].ClientID != receipt.Applied[j].ClientID {
			return receipt.Applied[i].ClientID < receipt.Applied[j].ClientID
		}
		return receipt.Applied[i].Ref.ID < receipt.Applied[j].Ref.ID
	})
	receipt.Absent = len(receipt.Applied) == 0
	return receipt, nil
}
