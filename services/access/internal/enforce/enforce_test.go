package enforce

import (
	"context"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

type fakeAdmission struct {
	allowed      []string
	denied       []string
	deniedDev    []string
	completedDev []string
}

func (f *fakeAdmission) Allow(_ context.Context, hostID, deviceID string) error {
	f.allowed = append(f.allowed, hostID+"/"+deviceID)
	return nil
}
func (f *fakeAdmission) Deny(hostID, deviceID string) {
	f.denied = append(f.denied, hostID+"/"+deviceID)
}
func (f *fakeAdmission) DenyDevice(deviceID string) { f.deniedDev = append(f.deniedDev, deviceID) }
func (f *fakeAdmission) CompleteDeviceRevoke(deviceID string) {
	f.completedDev = append(f.completedDev, deviceID)
}

type fakeRegistry struct {
	refs                []ws.Ref
	kicked              []ws.Ref
	kickedM             int
	droppedScopes       []string
	dropMatch           func(ws.Principal) bool
	droppedDeviceScopes []string
	deviceDropMatch     func(ws.Principal) bool
}

func (f *fakeRegistry) LiveRefs(func(ws.Principal) bool) []ws.Ref { return f.refs }

func (f *fakeRegistry) DropHostScope(match func(ws.Principal) bool, hostID string) int {
	f.droppedScopes = append(f.droppedScopes, hostID)
	f.dropMatch = match
	return 0
}
func (f *fakeRegistry) DropDeviceScope(match func(ws.Principal) bool, deviceID string) int {
	f.droppedDeviceScopes = append(f.droppedDeviceScopes, deviceID)
	f.deviceDropMatch = match
	return 0
}
func (f *fakeRegistry) KickRefs(func(ws.Principal) bool, int, string) []ws.Ref {
	f.kickedM++
	return f.refs
}
func (f *fakeRegistry) KickRef(ref ws.Ref) bool {
	for _, live := range f.refs {
		if live.Epoch == ref.Epoch && live.ID == ref.ID {
			f.kicked = append(f.kicked, live)
			return true
		}
	}
	return false
}

func TestApplyPairingAdmitsTheGrant(t *testing.T) {
	admission := &fakeAdmission{}
	enforcer := New(admission)
	if err := enforcer.ApplyPairing(context.Background(), "h1", "d1"); err != nil {
		t.Fatal(err)
	}
	if len(admission.allowed) != 1 || admission.allowed[0] != "h1/d1" {
		t.Fatalf("allowed = %v", admission.allowed)
	}
}

func TestDeviceRevocationKicksAndReportsEveryAppliedConnection(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{refs: []ws.Ref{
		{Epoch: "e", ID: 7, ClientID: "session:s1", Kind: ws.KindDevice, DeviceID: "d1"},
		{Epoch: "e", ID: 8, ClientID: "session:s2", Kind: ws.KindDevice, DeviceID: "d1"},
	}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeDevice(context.Background(), store.RevocationScope{
		DeviceID: "d1", DeviceWide: true,
		Grants: []store.ScopeGrant{{HostID: "h1", DeviceID: "d1"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(admission.deniedDev) != 1 || admission.deniedDev[0] != "d1" {
		t.Fatalf("denied devices = %v", admission.deniedDev)
	}
	if len(admission.completedDev) != 1 || admission.completedDev[0] != "d1" {
		t.Fatalf("device fences were not released after enforcement: %v", admission.completedDev)
	}
	if registry.kickedM != 1 {
		t.Fatalf("kick calls = %d", registry.kickedM)
	}
	if len(registry.droppedDeviceScopes) != 1 || registry.droppedDeviceScopes[0] != "d1" ||
		registry.deviceDropMatch == nil {
		t.Fatalf("device-wide revocation did not drop the Device's gated Host presence scopes: %+v", registry.droppedDeviceScopes)
	}
	for _, tc := range []struct {
		principal ws.Principal
		want      bool
	}{
		{ws.Principal{Kind: ws.KindHost, HostID: "h1"}, true},
		{ws.Principal{Kind: ws.KindHost, HostID: "h2"}, false},
		{ws.Principal{Kind: ws.KindDevice, DeviceID: "d1"}, true},
		{ws.Principal{Kind: ws.KindDevice, DeviceID: "d2"}, false},
	} {
		if got := registry.deviceDropMatch(tc.principal); got != tc.want {
			t.Fatalf("device drop predicate(%+v) = %v, want %v", tc.principal, got, tc.want)
		}
	}
	if receipt.Absent || len(receipt.Applied) != 2 {
		t.Fatalf("receipt = %+v", receipt)
	}
	if receipt.Applied[0].ClientID != "session:s1" || receipt.Applied[0].Ref.ID != 7 ||
		receipt.Applied[1].ClientID != "session:s2" || receipt.Applied[1].Ref.ID != 8 {
		t.Fatalf("applied = %+v", receipt.Applied)
	}
}

func TestExactGrantRevocationFencesWithoutClosingAConnection(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{refs: []ws.Ref{{Epoch: "e", ID: 7, ClientID: "session:s1", DeviceID: "d1"}}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeGrant(context.Background(), store.RevocationScope{
		HostID: "h1", DeviceID: "d1",
		Grants: []store.ScopeGrant{{HostID: "h1", DeviceID: "d1"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(admission.denied) != 1 || admission.denied[0] != "h1/d1" {
		t.Fatalf("denied = %v", admission.denied)
	}
	if registry.kickedM != 0 || len(registry.kicked) != 0 {
		t.Fatal("an exact-grant revocation must not close the shared connection")
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("receipt = %+v", receipt)
	}
}

func TestHostRevocationReportsAbsentWhenTheFrozenConnectionIsGone(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID: "h1",
		HostConnection: &store.ScopeConnection{
			Ref: store.ConnectionRef{Epoch: "old", ID: 3}, ClientID: "host:h1",
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("receipt = %+v", receipt)
	}
}

func TestHostRevocationClosesTheFrozenConnectionInstance(t *testing.T) {
	admission := &fakeAdmission{}
	ref := ws.Ref{Epoch: "e", ID: 3, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	registry := &fakeRegistry{refs: []ws.Ref{ref}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID:         "h1",
		HostConnection: &store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "e", ID: 3}, ClientID: "host:h1"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Absent || len(receipt.Applied) != 1 || receipt.Applied[0].Ref.ID != 3 || receipt.Applied[0].ClientID != "host:h1" {
		t.Fatalf("receipt = %+v", receipt)
	}
}

// A superseded-generation marker makes a delayed Host-removal retry an
// idempotent old-scope success: it must deny no grant, drop no current scope,
// kick no Host connection, and report an absent receipt.
func TestSupersededHostScopeSkipsAllCurrentGenerationEffects(t *testing.T) {
	admission := &fakeAdmission{}
	live := ws.Ref{Epoch: "e", ID: 1, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	registry := &fakeRegistry{refs: []ws.Ref{live}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID:               "h1",
		EnrollmentGeneration: 1,
		EnrollmentSuperseded: true,
		HostConnections: []store.ScopeConnection{
			{Ref: store.ConnectionRef{Epoch: "e", ID: 1}, ClientID: "host:h1"},
		},
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d1", EnrollmentGeneration: 1, GrantGeneration: 2,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("superseded receipt = %+v, want absent old-scope success", receipt)
	}
	if !receipt.Scope.EnrollmentSuperseded {
		t.Fatal("superseded receipt lost the marker")
	}
	if len(admission.denied) != 0 || len(admission.deniedDev) != 0 {
		t.Fatalf("superseded retry denied current admission: %+v", admission)
	}
	if len(registry.droppedScopes) != 0 {
		t.Fatalf("superseded retry dropped current Host scope: %v", registry.droppedScopes)
	}
	if len(registry.kicked) != 0 {
		t.Fatalf("superseded retry kicked current Host connection: %+v", registry.kicked)
	}
}

// A superseded-generation marker on an exact grant revocation is also an
// idempotent old-scope success: no grant denial, no Host-scope drop, no kick.
func TestSupersededGrantScopeSkipsAllCurrentGenerationEffects(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{refs: []ws.Ref{
		{Epoch: "e", ID: 7, ClientID: "session:s1", Kind: ws.KindDevice, DeviceID: "d1"},
	}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeGrant(context.Background(), store.RevocationScope{
		HostID:               "h1",
		DeviceID:             "d1",
		EnrollmentGeneration: 1,
		EnrollmentSuperseded: true,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d1", EnrollmentGeneration: 1, GrantGeneration: 2,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 {
		t.Fatalf("superseded grant receipt = %+v, want absent old-scope success", receipt)
	}
	if !receipt.Scope.EnrollmentSuperseded {
		t.Fatal("superseded grant receipt lost the marker")
	}
	if len(admission.denied) != 0 || len(admission.deniedDev) != 0 {
		t.Fatalf("superseded grant retry denied current admission: %+v", admission)
	}
	if len(registry.droppedScopes) != 0 {
		t.Fatalf("superseded grant retry dropped current Host scope: %v", registry.droppedScopes)
	}
	if len(registry.kicked) != 0 || registry.kickedM != 0 {
		t.Fatalf("superseded grant retry closed connections: kicked=%+v calls=%d", registry.kicked, registry.kickedM)
	}
}

// Without the superseded marker, an exact grant revocation still denies the
// frozen grant and drops the removed Host scope without closing the Device
// connection (other Host scopes survive).
func TestGrantRevocationWithoutSupersededMarkerDropsScopeAndDenies(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{refs: []ws.Ref{
		{Epoch: "e", ID: 7, ClientID: "session:s1", Kind: ws.KindDevice, DeviceID: "d1"},
	}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeGrant(context.Background(), store.RevocationScope{
		HostID:               "h1",
		DeviceID:             "d1",
		EnrollmentGeneration: 1,
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d1", EnrollmentGeneration: 1, GrantGeneration: 2,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(admission.denied) != 1 || admission.denied[0] != "h1/d1" {
		t.Fatalf("frozen grant was not denied: %v", admission.denied)
	}
	if len(registry.droppedScopes) == 0 || registry.droppedScopes[0] != "h1" {
		t.Fatalf("current grant revocation did not drop the Host scope: %v", registry.droppedScopes)
	}
	if len(registry.kicked) != 0 || registry.kickedM != 0 {
		t.Fatalf("exact grant revocation closed the shared connection: kicked=%+v calls=%d", registry.kicked, registry.kickedM)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 || receipt.Scope.EnrollmentSuperseded {
		t.Fatalf("current grant receipt = %+v", receipt)
	}
}

// Without the superseded marker, a current-generation Host removal still
// denies the old grant, drops the Host scope for Devices and closes the frozen
// Host connection.
func TestHostRevocationWithoutSupersededMarkerDropsGrantAndScope(t *testing.T) {
	admission := &fakeAdmission{}
	live := ws.Ref{Epoch: "e", ID: 1, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	registry := &fakeRegistry{refs: []ws.Ref{live}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID:               "h1",
		EnrollmentGeneration: 1,
		HostConnections: []store.ScopeConnection{
			{Ref: store.ConnectionRef{Epoch: "e", ID: 1}, ClientID: "host:h1"},
		},
		Grants: []store.ScopeGrant{{
			HostID: "h1", DeviceID: "d1", EnrollmentGeneration: 1, GrantGeneration: 2,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(admission.denied) != 1 || admission.denied[0] != "h1/d1" {
		t.Fatalf("current grant was not denied: %v", admission.denied)
	}
	if len(registry.droppedScopes) == 0 {
		t.Fatal("current-generation Host removal did not drop the Device Host scope")
	}
	if len(registry.kicked) != 1 || registry.kicked[0].ID != 1 {
		t.Fatalf("frozen Host connection was not kicked: %+v", registry.kicked)
	}
	if receipt.Absent || len(receipt.Applied) != 1 || receipt.Scope.EnrollmentSuperseded {
		t.Fatalf("current-generation receipt = %+v", receipt)
	}
}

// A reconnect overlap can leave several live Host sockets for one enrollment.
// The frozen HostConnections set names all of them, and every frozen instance
// must close and appear in the receipt.
func TestHostRevocationClosesEveryFrozenHostConnection(t *testing.T) {
	admission := &fakeAdmission{}
	older := ws.Ref{Epoch: "e", ID: 1, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	newer := ws.Ref{Epoch: "e", ID: 2, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	registry := &fakeRegistry{refs: []ws.Ref{older, newer}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID: "h1",
		HostConnections: []store.ScopeConnection{
			{Ref: store.ConnectionRef{Epoch: "e", ID: 1}, ClientID: "host:h1"},
			{Ref: store.ConnectionRef{Epoch: "e", ID: 2}, ClientID: "host:h1"},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(registry.kicked) != 2 || len(receipt.Applied) != 2 || receipt.Absent {
		t.Fatalf("overlap receipt = %+v kicked = %+v", receipt, registry.kicked)
	}
}

// A connection admitted after the Host-disable freeze (a re-added enrollment
// generation) is not part of the frozen set and must survive a delayed retry.
func TestHostRevocationLeavesAConnectionAdmittedAfterTheFreeze(t *testing.T) {
	admission := &fakeAdmission{}
	older := ws.Ref{Epoch: "e", ID: 1, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	newer := ws.Ref{Epoch: "e", ID: 2, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	readded := ws.Ref{Epoch: "e", ID: 3, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}
	registry := &fakeRegistry{refs: []ws.Ref{older, newer, readded}}
	enforcer := New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID:               "h1",
		EnrollmentGeneration: 1,
		HostConnections: []store.ScopeConnection{
			{Ref: store.ConnectionRef{Epoch: "e", ID: 1}, ClientID: "host:h1"},
			{Ref: store.ConnectionRef{Epoch: "e", ID: 2}, ClientID: "host:h1"},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(registry.kicked) != 2 || len(receipt.Applied) != 2 || receipt.Absent {
		t.Fatalf("retry receipt = %+v kicked = %+v", receipt, registry.kicked)
	}
	for _, kicked := range registry.kicked {
		if kicked.ID == readded.ID {
			t.Fatalf("delayed retry closed the re-added Host connection: %+v", kicked)
		}
	}
}

func TestEnforcementWithoutATransportFailsClosed(t *testing.T) {
	enforcer := New(&fakeAdmission{})
	if _, err := enforcer.RevokeDevice(context.Background(), store.RevocationScope{DeviceID: "d1"}); err == nil {
		t.Fatal("enforcement without a transport was accepted")
	}
}

// TestHostRevocationWithdrawsDeviceSubscriptions proves a Host removal drops
// the Host scope for Devices too, so a Device subscription never outlives the
// durable fence that removed the Host.
func TestHostRevocationWithdrawsDeviceSubscriptions(t *testing.T) {
	admission := &fakeAdmission{}
	registry := &fakeRegistry{}
	enforcer := New(admission)
	enforcer.registry = registry
	if _, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{HostID: "h1"}); err != nil {
		t.Fatal(err)
	}
	if len(registry.droppedScopes) != 1 || registry.droppedScopes[0] != "h1" {
		t.Fatalf("dropped scopes = %v", registry.droppedScopes)
	}
	if registry.dropMatch == nil ||
		!registry.dropMatch(ws.Principal{Kind: ws.KindDevice, DeviceID: "d"}) ||
		registry.dropMatch(ws.Principal{Kind: ws.KindHost, HostID: "h1"}) {
		t.Fatal("host removal did not target every Device of the removed scope")
	}
}

// TestEnforcerFailsClosedOnMissingDependenciesAndTargetsOnlyNamedInstances
// proves a nil admission or registry is refused, empty grant segments are
// skipped, and a Host-wide revocation matches only the frozen connection.
func TestEnforcerFailsClosedOnMissingDependenciesAndTargetsOnlyNamedInstances(t *testing.T) {
	if err := New(nil).ApplyPairing(context.Background(), "h1", "d1"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("pairing without admission error = %v", err)
	}
	if _, err := New(nil).RevokeGrant(context.Background(), store.RevocationScope{HostID: "h1"}); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("grant without admission error = %v", err)
	}
	admission := &fakeAdmission{}
	enforcer := New(admission)
	enforcer.SetRegistry(&fakeRegistry{})
	if _, err := enforcer.RevokeGrant(context.Background(), store.RevocationScope{
		Grants: []store.ScopeGrant{{HostID: "", DeviceID: "d1"}, {HostID: "h1", DeviceID: ""}},
	}); err != nil {
		t.Fatalf("empty grant segments were not skipped: %v", err)
	}
	if len(admission.denied) != 0 {
		t.Fatalf("empty grant was denied: %v", admission.denied)
	}

	// A Host-wide revocation with no frozen Host connections closes nothing:
	// a connection admitted after the freeze may belong to a re-added
	// enrollment generation and must survive a delayed retry. An absent
	// connection is still a successful (retired) outcome.
	live := []ws.Ref{
		{Epoch: "e", ID: 1, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"},
		{Epoch: "e", ID: 2, ClientID: "host:h2", Kind: ws.KindHost, HostID: "h2"},
	}
	registry := &fakeRegistry{refs: live}
	enforcer = New(admission)
	enforcer.SetRegistry(registry)
	receipt, err := enforcer.RevokeHost(context.Background(), store.RevocationScope{HostID: "h1"})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(receipt.Applied) != 0 || len(registry.kicked) != 0 {
		t.Fatalf("unfrozen host-wide revocation closed live Hosts: receipt = %+v kicked = %+v", receipt, registry.kicked)
	}

	// A frozen connection instance is matched exactly; a stale ref is left
	// alone rather than closing a newer connection that reused the id.
	registry = &fakeRegistry{refs: []ws.Ref{{Epoch: "e", ID: 2, ClientID: "host:h1", Kind: ws.KindHost, HostID: "h1"}}}
	enforcer = New(admission)
	enforcer.SetRegistry(registry)
	receipt, err = enforcer.RevokeHost(context.Background(), store.RevocationScope{
		HostID: "h1", HostConnection: &store.ScopeConnection{Ref: store.ConnectionRef{Epoch: "e", ID: 1}, ClientID: "host:h1"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !receipt.Absent || len(registry.kicked) != 0 {
		t.Fatalf("stale frozen ref receipt = %+v kicked = %+v", receipt, registry.kicked)
	}
}
