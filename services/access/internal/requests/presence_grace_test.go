package requests

import (
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

type stubWSAuth struct{}

func (stubWSAuth) AuthenticateDeviceToken(context.Context, string) (ws.DeviceIdentity, error) {
	return ws.DeviceIdentity{}, ws.ErrUnauthorized
}
func (stubWSAuth) AuthorizeHost(context.Context, ws.DeviceIdentity, string) error {
	return ws.ErrForbidden
}
func (stubWSAuth) AuthenticateHost(context.Context, string, string) (ws.HostIdentity, error) {
	return ws.HostIdentity{}, ws.ErrUnauthorized
}

// TestSubmitQueuesInsteadOfHostOfflineDuringWSStartupGrace proves that a fresh
// ws.Server within registryStartupGrace causes Submit to queue the command as
// received/pending instead of permanently poisoning command_id with terminal
// host_offline.
func TestSubmitQueuesInsteadOfHostOfflineDuringWSStartupGrace(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	wsSrv, err := ws.New(ws.Config{}, stubWSAuth{}, stubWSAuth{}, nil)
	if err != nil {
		t.Fatalf("ws.New: %v", err)
	}
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1},
	}}
	relay := &fakeRelay{}
	service := newRealStoreRequestsService(t, data, relay, wsSrv, grants, now)
	service.now = func() time.Time { return now }

	req := validRequest(now, "cmd-startup-grace")
	row, created, err := service.Submit(ctx, input(req))
	if err != nil || !created {
		t.Fatalf("Submit: row=%+v created=%v err=%v", row, created, err)
	}
	if row.Status != whalereinv1.OnlineStatus_received || row.ForwardState != store.ForwardPending {
		t.Fatalf("startup grace Submit persisted status=%v forward_state=%q, want received/pending", row.Status, row.ForwardState)
	}
	stored, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatalf("GetRequest: %v", err)
	}
	if stored.Status != whalereinv1.OnlineStatus_received || stored.ForwardState != store.ForwardPending {
		t.Fatalf("startup grace stored row = status:%v forward_state:%q, want received/pending", stored.Status, stored.ForwardState)
	}

	// ForwardDue during startup grace must release the unattempted claim
	// without burning forward_attempts or finalizing host_offline.
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatalf("ForwardDue during grace: %v", err)
	}
	afterGraceTick, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatalf("GetRequest after grace ForwardDue: %v", err)
	}
	if afterGraceTick.Status != whalereinv1.OnlineStatus_received ||
		afterGraceTick.ForwardState != store.ForwardPending ||
		afterGraceTick.ForwardAttempts != 0 {
		t.Fatalf("after grace ForwardDue = status:%v forward_state:%q attempts:%d, want received/pending/0",
			afterGraceTick.Status, afterGraceTick.ForwardState, afterGraceTick.ForwardAttempts)
	}
}
