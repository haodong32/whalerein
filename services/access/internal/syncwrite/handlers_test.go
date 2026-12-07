package syncwrite

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

type removeCall struct {
	hostID  string
	request external.RemovalRequest
}

type revokeCall struct {
	workspaceID string
	hostID      string
	deviceID    string
}

type fakeService struct {
	removeCalls  []removeCall
	removeErr    error
	disableCalls []string
	disableErr   error
	revokeCalls  []revokeCall
	revokeErr    error
}

func (f *fakeService) RemoveHost(_ context.Context, hostID string, request external.RemovalRequest) (external.RemovalReceipt, error) {
	f.removeCalls = append(f.removeCalls, removeCall{hostID: hostID, request: request})
	return external.RemovalReceipt{}, f.removeErr
}

func (f *fakeService) DisableHost(_ context.Context, hostID string) (time.Time, error) {
	f.disableCalls = append(f.disableCalls, hostID)
	return time.Unix(1_760_000_000, 0).UTC(), f.disableErr
}

func (f *fakeService) RevokeDeviceGrant(_ context.Context, workspaceID, hostID, deviceID string) error {
	f.revokeCalls = append(f.revokeCalls, revokeCall{workspaceID: workspaceID, hostID: hostID, deviceID: deviceID})
	return f.revokeErr
}

// legacyService implements only the bodyless removal contract.
type legacyService struct {
	disableCalls []string
	disableErr   error
	revokeErr    error
}

func (f *legacyService) DisableHost(_ context.Context, hostID string) (time.Time, error) {
	f.disableCalls = append(f.disableCalls, hostID)
	return time.Unix(1_760_000_000, 0).UTC(), f.disableErr
}

func (f *legacyService) RevokeDeviceGrant(context.Context, string, string, string) error {
	return f.revokeErr
}

// deviceOnlyService implements neither removal contract.
type deviceOnlyService struct {
	revokeErr error
}

func (f *deviceOnlyService) RevokeDeviceGrant(context.Context, string, string, string) error {
	return f.revokeErr
}

func newHandlers(t *testing.T, service Service) *Handlers {
	t.Helper()
	handlers, err := New(Dependencies{Service: service})
	if err != nil {
		t.Fatal(err)
	}
	return handlers
}

func newSyncClient(t *testing.T) *accesssync.Client {
	t.Helper()
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "syncwrite.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	client, err := accesssync.New(accesssync.Config{
		BaseURL: "https://cloud.test", Token: "token", NodeID: "node-a", Incarnation: "inc-1",
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
	return client
}

func removalPayload(payload *whalereinv1.HostRemovalCommand) accesssync.Command {
	return accesssync.Command{
		Kind: KindHostRemoval,
		Payload: &whalereinv1.NodeSyncPayload{
			Body: &whalereinv1.NodeSyncPayload_HostRemoval{HostRemoval: payload},
		},
	}
}

func revocationPayload(payload *whalereinv1.DeviceRevocationCommand) accesssync.Command {
	return accesssync.Command{
		Kind: KindDeviceRevocation,
		Payload: &whalereinv1.NodeSyncPayload{
			Body: &whalereinv1.NodeSyncPayload_DeviceRevocation{DeviceRevocation: payload},
		},
	}
}

func TestNewAndRegisterValidateDependencies(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("missing external service was accepted")
	}
	handlers := newHandlers(t, &fakeService{})
	if err := handlers.Register(nil); err == nil {
		t.Fatal("missing sync client was accepted")
	}
	client := newSyncClient(t)
	if err := handlers.Register(client); err != nil {
		t.Fatal(err)
	}
	if err := handlers.Register(client); err == nil {
		t.Fatal("duplicate command kinds were accepted")
	}
}

func TestHostRemovalPrefersTheFrozenTarget(t *testing.T) {
	service := &fakeService{}
	handlers := newHandlers(t, service)
	receipt, err := handlers.HostRemoval(context.Background(), removalPayload(&whalereinv1.HostRemovalCommand{
		OperationId:           "rem-1",
		WorkspaceId:           "command-workspace",
		HostId:                "command-host",
		EnrollmentRevision:    "3",
		TargetJson:            `{"workspace_id":"frozen-workspace","host_id":"frozen-host","enrollment_operation_id":"enroll-op","enrollment_revision":"7"}`,
		CredentialOperationId: "cred-op",
	}))
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Payload != nil {
		t.Fatalf("unexpected receipt payload %+v", receipt.Payload)
	}
	if len(service.removeCalls) != 1 {
		t.Fatalf("remove calls = %d", len(service.removeCalls))
	}
	call := service.removeCalls[0]
	if call.hostID != "frozen-host" || call.request.RemovalOperationID != "rem-1" {
		t.Fatalf("remove call = %+v", call)
	}
	if call.request.Target == nil {
		t.Fatal("frozen target was not passed through")
	}
	if *call.request.Target != (external.RemovalTarget{
		WorkspaceID:           "frozen-workspace",
		EnrollmentOperationID: "enroll-op",
		EnrollmentRevision:    "7",
	}) {
		t.Fatalf("target = %+v", *call.request.Target)
	}
	if len(service.disableCalls) != 0 {
		t.Fatal("legacy disable was also called")
	}
}

func TestHostRemovalTargetHostFallsBackToTheCommand(t *testing.T) {
	service := &fakeService{}
	handlers := newHandlers(t, service)
	_, err := handlers.HostRemoval(context.Background(), removalPayload(&whalereinv1.HostRemovalCommand{
		OperationId:        "rem-1",
		HostId:             "command-host",
		EnrollmentRevision: "3",
		TargetJson:         `{"workspace_id":"frozen-workspace","enrollment_revision":"7"}`,
	}))
	if err != nil {
		t.Fatal(err)
	}
	if len(service.removeCalls) != 1 || service.removeCalls[0].hostID != "command-host" {
		t.Fatalf("remove calls = %+v", service.removeCalls)
	}
	if target := service.removeCalls[0].request.Target; target == nil ||
		target.WorkspaceID != "frozen-workspace" || target.EnrollmentRevision != "7" {
		t.Fatalf("target = %+v", target)
	}
}

func TestHostRemovalFallsBackToCommandFields(t *testing.T) {
	service := &fakeService{}
	handlers := newHandlers(t, service)
	_, err := handlers.HostRemoval(context.Background(), removalPayload(&whalereinv1.HostRemovalCommand{
		OperationId:        "rem-1",
		WorkspaceId:        "command-workspace",
		HostId:             "command-host",
		EnrollmentRevision: "3",
	}))
	if err != nil {
		t.Fatal(err)
	}
	if len(service.removeCalls) != 1 {
		t.Fatalf("remove calls = %d", len(service.removeCalls))
	}
	request := service.removeCalls[0].request
	if service.removeCalls[0].hostID != "command-host" || request.Target == nil {
		t.Fatalf("remove call = %+v", service.removeCalls[0])
	}
	if request.Target.WorkspaceID != "command-workspace" || request.Target.EnrollmentOperationID != "" ||
		request.Target.EnrollmentRevision != "3" {
		t.Fatalf("target = %+v", *request.Target)
	}
}

func TestHostRemovalEmptyTargetUsesLegacyDisable(t *testing.T) {
	cases := []struct {
		name    string
		payload *whalereinv1.HostRemovalCommand
	}{
		{"no target", &whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1"}},
		{"empty json", &whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1", TargetJson: "{}"}},
		{
			"command fallback fields",
			&whalereinv1.HostRemovalCommand{
				OperationId: "rem-1", HostId: "host-1", WorkspaceId: "workspace-1", EnrollmentRevision: "2",
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			service := &legacyService{}
			handlers := newHandlers(t, service)
			receipt, err := handlers.HostRemoval(context.Background(), removalPayload(tc.payload))
			if err != nil {
				t.Fatal(err)
			}
			if receipt.Payload != nil {
				t.Fatalf("unexpected receipt payload %+v", receipt.Payload)
			}
			if len(service.disableCalls) != 1 || service.disableCalls[0] != "host-1" {
				t.Fatalf("disable calls = %+v", service.disableCalls)
			}
		})
	}
}

func TestHostRemovalRequiresScopedContractForATarget(t *testing.T) {
	service := &legacyService{}
	handlers := newHandlers(t, service)
	_, err := handlers.HostRemoval(context.Background(), removalPayload(&whalereinv1.HostRemovalCommand{
		OperationId: "rem-1",
		HostId:      "host-1",
		TargetJson:  `{"workspace_id":"workspace-1","enrollment_revision":"2"}`,
	}))
	if err == nil {
		t.Fatal("a scoped target was accepted by the legacy contract")
	}
	if len(service.disableCalls) != 0 {
		t.Fatalf("legacy disable was called: %+v", service.disableCalls)
	}
}

func TestHostRemovalRequiresSomeRemovalContract(t *testing.T) {
	handlers := newHandlers(t, &deviceOnlyService{})
	_, err := handlers.HostRemoval(context.Background(), removalPayload(&whalereinv1.HostRemovalCommand{
		OperationId: "rem-1", HostId: "host-1",
	}))
	if err == nil {
		t.Fatal("a service without removal support accepted host_removal")
	}
}

func TestHostRemovalNotFoundIsAnIdempotentNoOp(t *testing.T) {
	cases := []struct {
		name    string
		service Service
	}{
		{"external not found", &fakeService{removeErr: errors.Join(external.ErrNotFound, store.ErrNotFound)}},
		{"store not found", &fakeService{removeErr: store.ErrNotFound}},
		{"legacy not found", &legacyService{disableErr: external.ErrNotFound}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			handlers := newHandlers(t, tc.service)
			receipt, err := handlers.HostRemoval(context.Background(), removalPayload(
				&whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1"}))
			if err != nil {
				t.Fatalf("not-found error was not treated as a no-op: %v", err)
			}
			if receipt.Payload != nil {
				t.Fatalf("unexpected receipt payload %+v", receipt.Payload)
			}
		})
	}
}

func TestHostRemovalPropagatesTransientErrors(t *testing.T) {
	transient := errors.New("store unavailable")
	remover := &fakeService{removeErr: transient}
	if _, err := newHandlers(t, remover).HostRemoval(context.Background(), removalPayload(
		&whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1"})); !errors.Is(err, transient) {
		t.Fatalf("remover error = %v", err)
	}
	legacy := &legacyService{disableErr: transient}
	if _, err := newHandlers(t, legacy).HostRemoval(context.Background(), removalPayload(
		&whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1"})); !errors.Is(err, transient) {
		t.Fatalf("legacy error = %v", err)
	}
}

func TestHostRemovalRejectsInvalidCommands(t *testing.T) {
	handlers := newHandlers(t, &fakeService{})
	if _, err := handlers.HostRemoval(context.Background(), accesssync.Command{}); err == nil {
		t.Fatal("missing payload was accepted")
	}
	cases := []struct {
		name    string
		payload *whalereinv1.HostRemovalCommand
	}{
		{"missing operation id", &whalereinv1.HostRemovalCommand{HostId: "host-1"}},
		{"missing host", &whalereinv1.HostRemovalCommand{OperationId: "rem-1"}},
		{"malformed target", &whalereinv1.HostRemovalCommand{OperationId: "rem-1", HostId: "host-1", TargetJson: "not-json"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := handlers.HostRemoval(context.Background(), removalPayload(tc.payload)); err == nil {
				t.Fatal("invalid command was accepted")
			}
		})
	}
}

func TestDeviceRevocationCallsTheService(t *testing.T) {
	service := &fakeService{}
	handlers := newHandlers(t, service)
	receipt, err := handlers.DeviceRevocation(context.Background(), revocationPayload(&whalereinv1.DeviceRevocationCommand{
		WorkspaceId: "workspace-1", HostId: "host-1", DeviceId: "device-1", Revision: 4,
	}))
	if err != nil {
		t.Fatal(err)
	}
	if receipt.Payload != nil {
		t.Fatalf("unexpected receipt payload %+v", receipt.Payload)
	}
	if len(service.revokeCalls) != 1 || service.revokeCalls[0] != (revokeCall{
		workspaceID: "workspace-1", hostID: "host-1", deviceID: "device-1",
	}) {
		t.Fatalf("revoke calls = %+v", service.revokeCalls)
	}
}

func TestDeviceRevocationMissingGrantIsAnIdempotentNoOp(t *testing.T) {
	cases := []struct {
		name string
		err  error
	}{
		{"missing grant", external.ErrDeviceGrantMissing},
		{"external not found", errors.Join(external.ErrNotFound, store.ErrNotFound)},
		{"store not found", store.ErrNotFound},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			handlers := newHandlers(t, &fakeService{revokeErr: tc.err})
			receipt, err := handlers.DeviceRevocation(context.Background(), revocationPayload(&whalereinv1.DeviceRevocationCommand{
				WorkspaceId: "workspace-1", HostId: "host-1", DeviceId: "device-1",
			}))
			if err != nil {
				t.Fatalf("no-op error = %v", err)
			}
			if receipt.Payload != nil {
				t.Fatalf("unexpected receipt payload %+v", receipt.Payload)
			}
		})
	}
}

func TestDeviceRevocationPropagatesTransientErrors(t *testing.T) {
	transient := errors.New("broker unavailable")
	handlers := newHandlers(t, &fakeService{revokeErr: transient})
	_, err := handlers.DeviceRevocation(context.Background(), revocationPayload(&whalereinv1.DeviceRevocationCommand{
		WorkspaceId: "workspace-1", HostId: "host-1", DeviceId: "device-1",
	}))
	if !errors.Is(err, transient) {
		t.Fatalf("transient error = %v", err)
	}
}

func TestDeviceRevocationRejectsInvalidCommands(t *testing.T) {
	handlers := newHandlers(t, &fakeService{})
	if _, err := handlers.DeviceRevocation(context.Background(), accesssync.Command{}); err == nil {
		t.Fatal("missing payload was accepted")
	}
	cases := []struct {
		name    string
		payload *whalereinv1.DeviceRevocationCommand
	}{
		{"missing workspace", &whalereinv1.DeviceRevocationCommand{HostId: "host-1", DeviceId: "device-1"}},
		{"missing host", &whalereinv1.DeviceRevocationCommand{WorkspaceId: "workspace-1", DeviceId: "device-1"}},
		{"missing device", &whalereinv1.DeviceRevocationCommand{WorkspaceId: "workspace-1", HostId: "host-1"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := handlers.DeviceRevocation(context.Background(), revocationPayload(tc.payload)); err == nil {
				t.Fatal("invalid command was accepted")
			}
		})
	}
}
