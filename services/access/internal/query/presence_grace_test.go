package query

import (
	"context"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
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

// TestAdmitReturnsUnavailableDuringWSStartupGrace proves that a fresh ws.Server
// inside registryStartupGrace causes query.Service.Admit to return retryable
// unavailable instead of false host_offline.
func TestAdmitReturnsUnavailableDuringWSStartupGrace(t *testing.T) {
	wsSrv, err := ws.New(ws.Config{}, stubWSAuth{}, stubWSAuth{}, nil)
	if err != nil {
		t.Fatalf("ws.New: %v", err)
	}
	h := newHarness(t)
	h.service.hosts = wsSrv
	h.store.grants[testHost+"\x00"+testDevice] = store.AdmissionGrant{
		HostID: testHost, DeviceID: testDevice, Active: true, GrantGeneration: 1,
	}

	msg := h.queryMessage(t, func(req *whalereinv1.HostRequest, m *ws.ServerMessage) {
		req.RequestId = "q-startup-grace"
		m.Correlation = "q-startup-grace"
	})
	if err := h.service.Admit(context.Background(), msg); err != nil {
		t.Fatalf("Admit: %v", err)
	}
	replies := h.publisher.snapshot()
	if len(replies) != 1 {
		t.Fatalf("published %d replies, want 1", len(replies))
	}
	var res whalereinv1.HostResult
	if err := proto.Unmarshal(replies[0].Body, &res); err != nil {
		t.Fatalf("unmarshal reply: %v", err)
	}
	if res.GetStatus() != whalereinv1.OnlineStatus_failed || res.GetErrorCode() != whalereinv1.ErrorCode_unavailable {
		t.Fatalf("startup grace reply = status:%v code:%v, want failed/unavailable", res.GetStatus(), res.GetErrorCode())
	}
}
