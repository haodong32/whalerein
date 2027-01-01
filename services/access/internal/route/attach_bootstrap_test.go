package route

import (
	"context"
	"errors"
	"fmt"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

// TestAttachHealsUnregisteredNodeRefusalByRegisteringAndRetrying is the
// regression for the first-attach bootstrap race: a HostReady arrives before
// this Access incarnation's first heartbeat has registered it, so Central
// answers 409 route_refused for an unregistered/retired node. Access must send
// the registering heartbeat (Register) and retry the exact same attach once;
// skipping that path left the newly signed summary recorded with no route open
// and delayed healing until the Host's next periodic summary.
func TestAttachHealsUnregisteredNodeRefusalByRegisteringAndRetrying(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	attempts := 0
	registered := false
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attempts++
			if !registered {
				return fmt.Errorf("%w: control: /api/v1/nodes/routes/attach returned 409: route operation refused", ErrRouteAttachRefused)
			}
			return nil
		},
		onRegister: func() error {
			registered = true
			return nil
		},
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); err != nil {
		t.Fatalf("Attach after node registration race = %v, want nil", err)
	}
	if client.registers != 1 {
		t.Fatalf("Register calls = %d, want 1", client.registers)
	}
	if attempts != 2 || len(client.attaches) != 2 {
		t.Fatalf("attach attempts = %d (recorded %d), want 2", attempts, len(client.attaches))
	}
	if !proto.Equal(client.attaches[0], client.attaches[1]) {
		t.Fatalf("retry did not forward the exact same attach:\nfirst=%v\nretry=%v", client.attaches[0], client.attaches[1])
	}
	route, open := service.Route("host")
	if !open || route.GetGeneration() != 3 {
		t.Fatalf("route after healed attach = %+v open=%v, want generation 3 open", route, open)
	}
	if service.PendingCount() != 0 {
		t.Fatalf("pending routes after healed attach = %d, want 0", service.PendingCount())
	}
}

// TestAttachKeepsGenuineRefusalTerminalAfterRegisterProbe proves a real route
// conflict stays terminal: after the registering heartbeat the identical attach
// is refused again, so the refusal is returned, never queued, and no route is
// remembered.
func TestAttachKeepsGenuineRefusalTerminalAfterRegisterProbe(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			return fmt.Errorf("%w: control: /api/v1/nodes/routes/attach returned 409: route operation refused", ErrRouteAttachRefused)
		},
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	err := service.Attach(context.Background(), "host", readyProof(private, noise, now))
	if !errors.Is(err, ErrRouteAttachRefused) {
		t.Fatalf("genuine refusal = %v, want ErrRouteAttachRefused", err)
	}
	if client.registers != 1 {
		t.Fatalf("Register calls = %d, want 1 probe", client.registers)
	}
	if len(client.attaches) != 2 {
		t.Fatalf("attach attempts = %d, want exactly 2 (original + one probe retry)", len(client.attaches))
	}
	if service.PendingCount() != 0 {
		t.Fatalf("refused attach was queued: pending=%d", service.PendingCount())
	}
	if route, open := service.Route("host"); open {
		t.Fatalf("refused attach became spendable: %+v", route)
	}
}

// TestAttachDoesNotProbeRegisterForSupersededObservation proves an observation
// older than an already-open newer local route skips the registration probe
// entirely: it is superseded, not a bootstrap race.
func TestAttachDoesNotProbeRegisterForSupersededObservation(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error { return ErrRouteAttachRefused },
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	service.rememberRoute(&whalereinv1.HostRouteAttach{HostId: "host", Generation: 4})
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); !errors.Is(err, ErrRouteAttachRefused) {
		t.Fatalf("superseded observation = %v, want ErrRouteAttachRefused", err)
	}
	if client.registers != 0 || len(client.attaches) != 1 {
		t.Fatalf("superseded observation probed register: registers=%d attaches=%d", client.registers, len(client.attaches))
	}
	if route, open := service.Route("host"); !open || route.GetGeneration() != 4 {
		t.Fatalf("superseded observation replaced newer route: %+v open=%v", route, open)
	}
	if service.PendingCount() != 0 {
		t.Fatalf("superseded observation queued: pending=%d", service.PendingCount())
	}
}

// TestAttachQueuesTransientRetryAfterRegistrationProbe covers a first refusal
// caused by the unregistered node, a successful registering heartbeat, and a
// transient failure on the retry: the attach enters the durable pending queue
// instead of being dropped as terminal, and Reconcile opens it once Central
// recovers.
func TestAttachQueuesTransientRetryAfterRegistrationProbe(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	attempts := 0
	client := &fakeControl{
		onAttach: func(*whalereinv1.HostRouteAttach) error {
			attempts++
			switch attempts {
			case 1:
				return ErrRouteAttachRefused
			case 2:
				return errors.New("route control temporarily unavailable")
			default:
				return nil
			}
		},
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	err := service.Attach(context.Background(), "host", readyProof(private, noise, now))
	if err == nil || errors.Is(err, ErrRouteAttachRefused) {
		t.Fatalf("transient retry error = %v, want non-refusal failure", err)
	}
	if client.registers != 1 {
		t.Fatalf("Register calls = %d, want 1", client.registers)
	}
	if service.PendingCount() != 1 {
		t.Fatalf("pending after transient retry = %d, want 1", service.PendingCount())
	}
	if route, open := service.Route("host"); open {
		t.Fatalf("route opened despite transient retry failure: %+v", route)
	}
	if err := service.Reconcile(context.Background()); err != nil {
		t.Fatalf("reconcile: %v", err)
	}
	if attempts != 3 {
		t.Fatalf("attach attempts after reconcile = %d, want 3", attempts)
	}
	if route, open := service.Route("host"); !open || route.GetGeneration() != 3 {
		t.Fatalf("route after reconcile = %+v open=%v", route, open)
	}
	if service.PendingCount() != 0 {
		t.Fatalf("pending after reconcile = %d, want 0", service.PendingCount())
	}
}

// TestAttachReturnsRefusalWhenRegisteringHeartbeatFails covers a refusal where
// the registration probe itself cannot reach Central: no retry attach is sent
// without a successful registration, the refusal remains terminal, nothing is
// queued and no route opens.
func TestAttachReturnsRefusalWhenRegisteringHeartbeatFails(t *testing.T) {
	_, private, noise, enrollment := fixture(t)
	now := time.Now().UTC()
	client := &fakeControl{
		onAttach:   func(*whalereinv1.HostRouteAttach) error { return ErrRouteAttachRefused },
		onRegister: func() error { return errors.New("heartbeat unavailable") },
	}
	service := &Service{
		Enrollments: enrollmentFake{enrollment: enrollment}, Control: client,
		NodeID: "node-a", Incarnation: "inc-1", Now: func() time.Time { return now },
	}
	if err := service.Attach(context.Background(), "host", readyProof(private, noise, now)); !errors.Is(err, ErrRouteAttachRefused) {
		t.Fatalf("refusal with failed register = %v, want ErrRouteAttachRefused", err)
	}
	if client.registers != 1 || len(client.attaches) != 1 {
		t.Fatalf("register calls=%d attach calls=%d, want 1/1", client.registers, len(client.attaches))
	}
	if service.PendingCount() != 0 {
		t.Fatalf("refusal with failed register queued: pending=%d", service.PendingCount())
	}
	if route, open := service.Route("host"); open {
		t.Fatalf("route opened without a successful retry: %+v", route)
	}
}
