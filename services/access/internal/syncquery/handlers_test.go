package syncquery

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	sq "github.com/whalerein/whalerein/services/access/internal/sync"
)

type fakeService struct {
	enrollment     *whalereinv1.HostEnrollmentStatus
	enrollmentErr  error
	revocations    int
	revocationsErr error
	deviceState    string
	deviceErr      error
	clients        external.HostClientList
	clientsErr     error
}

func (f *fakeService) EnrollmentStatus(context.Context, string) (*whalereinv1.HostEnrollmentStatus, error) {
	return f.enrollment, f.enrollmentErr
}

func (f *fakeService) EnrollmentRevocationCount(context.Context, string) (int, error) {
	return f.revocations, f.revocationsErr
}

func (f *fakeService) DeviceGrantStatus(context.Context, string, string, string) (string, error) {
	return f.deviceState, f.deviceErr
}

func (f *fakeService) HostClients(context.Context, string, string, string) (external.HostClientList, error) {
	return f.clients, f.clientsErr
}

type fakePresence struct {
	online bool
	known  bool
}

func (p fakePresence) HostPresence(string) (bool, bool) { return p.online, p.known }

func newQueryClient(t *testing.T) *sq.Client {
	t.Helper()
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "queries.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	client, err := sq.New(sq.Config{
		BaseURL: "https://cloud.test", Token: "token", NodeID: "node-a", Incarnation: "inc-1",
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
	return client
}

func newHandlers(t *testing.T, service *fakeService, presence external.HostPresence) *Handlers {
	t.Helper()
	handlers, err := New(Dependencies{Service: service, Presence: presence})
	if err != nil {
		t.Fatal(err)
	}
	return handlers
}

func commandFor(kind string, payload *whalereinv1.NodeSyncPayload) sq.Command {
	return sq.Command{Kind: kind, Payload: payload}
}

func TestNewAndRegisterValidateDependencies(t *testing.T) {
	if _, err := New(Dependencies{}); err == nil {
		t.Fatal("missing external service was accepted")
	}
	handlers := newHandlers(t, &fakeService{}, nil)
	if err := handlers.Register(nil); err == nil {
		t.Fatal("missing sync client was accepted")
	}
	client := newQueryClient(t)
	if err := handlers.Register(client); err != nil {
		t.Fatal(err)
	}
	if err := handlers.Register(client); err == nil {
		t.Fatal("duplicate query kinds were accepted")
	}
}

func TestEnrollmentStatusMapsEveryField(t *testing.T) {
	enforcedAt := time.UnixMilli(1_760_000_000_000).UTC()
	service := &fakeService{
		enrollment: &whalereinv1.HostEnrollmentStatus{
			HostId:                       "host-1",
			WorkspaceId:                  "workspace-1",
			EnrollmentRevision:           "4",
			State:                        whalereinv1.EnrollmentState_enrollment_ready,
			OperationId:                  "op-1",
			RemovalState:                 "enforced",
			RemovalOperationId:           "rem-1",
			CredentialGeneration:         3,
			CurrentCredentialOperationId: "op-cred",
			HostSigningPublicKey:         []byte("sign"),
			HostPqPublicKey:              []byte("pq"),
			RemovalEnforcedAtUnixMs:      enforcedAt.UnixMilli(),
		},
		revocations: 2,
	}
	handlers := newHandlers(t, service, fakePresence{online: true, known: true})
	receipt, err := handlers.EnrollmentStatus(context.Background(), commandFor(KindEnrollmentStatus,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusQuery{
			EnrollmentStatusQuery: &whalereinv1.EnrollmentStatusQuery{HostId: "host-1"},
		}}))
	if err != nil {
		t.Fatal(err)
	}
	result := receipt.Payload.GetEnrollmentStatusResult()
	if result == nil {
		t.Fatalf("result payload = %#v", receipt.Payload)
	}
	if result.GetHostId() != "host-1" || result.GetWorkspaceId() != "workspace-1" ||
		result.GetEnrollmentRevision() != "4" || result.GetState() != "enrollment_ready" ||
		result.GetOperationId() != "op-1" || result.GetRemovalState() != "enforced" ||
		result.GetRemovalOperationId() != "rem-1" || result.GetCredentialGeneration() != 3 ||
		result.GetCurrentCredentialOperationId() != "op-cred" ||
		string(result.GetHostSigningPublicKey()) != "sign" || string(result.GetHostPqPublicKey()) != "pq" ||
		result.GetRemovalEnforcedAtUnixMs() != enforcedAt.UnixMilli() ||
		result.GetRevocationCount() != 2 || result.GetPresence() != "online" {
		t.Fatalf("unexpected result %+v", result)
	}
}

func TestEnrollmentStatusPresenceFollowsTheHTTPRule(t *testing.T) {
	cases := []struct {
		name     string
		state    whalereinv1.EnrollmentState
		presence external.HostPresence
		want     string
	}{
		{"ready online", whalereinv1.EnrollmentState_enrollment_ready, fakePresence{online: true, known: true}, "online"},
		{"ready offline", whalereinv1.EnrollmentState_enrollment_ready, fakePresence{known: true}, "offline"},
		{"ready unknown", whalereinv1.EnrollmentState_enrollment_ready, fakePresence{}, "unavailable"},
		{"ready without a source", whalereinv1.EnrollmentState_enrollment_ready, nil, "unavailable"},
		{"pending", whalereinv1.EnrollmentState_enrollment_pending, fakePresence{online: true, known: true}, "offline"},
		{"disabled", whalereinv1.EnrollmentState_enrollment_disabled, fakePresence{online: true, known: true}, "offline"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			handlers := newHandlers(t, &fakeService{
				enrollment: &whalereinv1.HostEnrollmentStatus{HostId: "host-1", State: tc.state},
			}, tc.presence)
			receipt, err := handlers.EnrollmentStatus(context.Background(), commandFor(KindEnrollmentStatus,
				&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusQuery{
					EnrollmentStatusQuery: &whalereinv1.EnrollmentStatusQuery{HostId: "host-1"},
				}}))
			if err != nil {
				t.Fatal(err)
			}
			if got := receipt.Payload.GetEnrollmentStatusResult().GetPresence(); got != tc.want {
				t.Fatalf("presence = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestEnrollmentStatusReportsMissingAndSurfacesFailures(t *testing.T) {
	handlers := newHandlers(t, &fakeService{}, nil)
	if _, err := handlers.EnrollmentStatus(context.Background(), commandFor(KindEnrollmentStatus, nil)); err == nil {
		t.Fatal("missing payload was accepted")
	}
	query := commandFor(KindEnrollmentStatus,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusQuery{
			EnrollmentStatusQuery: &whalereinv1.EnrollmentStatusQuery{HostId: "host-1"},
		}})
	handlers = newHandlers(t, &fakeService{enrollmentErr: external.ErrNotFound}, nil)
	receipt, err := handlers.EnrollmentStatus(context.Background(), query)
	if err != nil {
		t.Fatalf("missing enrollment returned error: %v", err)
	}
	result := receipt.Payload.GetEnrollmentStatusResult()
	if result == nil || !result.GetMissing() || result.GetHostId() != "host-1" {
		t.Fatalf("missing enrollment result = %+v", result)
	}
	handlers = newHandlers(t, &fakeService{enrollmentErr: errors.New("store unavailable")}, nil)
	if _, err := handlers.EnrollmentStatus(context.Background(), query); err == nil {
		t.Fatal("enrollment store failure was ignored")
	}
	handlers = newHandlers(t, &fakeService{
		enrollment:     &whalereinv1.HostEnrollmentStatus{HostId: "host-1"},
		revocationsErr: external.ErrNotFound,
	}, nil)
	receipt, err = handlers.EnrollmentStatus(context.Background(), query)
	if err != nil {
		t.Fatalf("missing revocation enrollment returned error: %v", err)
	}
	result = receipt.Payload.GetEnrollmentStatusResult()
	if result == nil || !result.GetMissing() || result.GetHostId() != "host-1" {
		t.Fatalf("missing revocation result = %+v", result)
	}
	service := &fakeService{
		enrollment:     &whalereinv1.HostEnrollmentStatus{HostId: "host-1"},
		revocationsErr: errors.New("revocation read failed"),
	}
	handlers = newHandlers(t, service, nil)
	if _, err := handlers.EnrollmentStatus(context.Background(), query); err == nil {
		t.Fatal("revocation count failure was ignored")
	}
}

func TestDeviceStatusMapping(t *testing.T) {
	query := &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_DeviceStatusQuery{
		DeviceStatusQuery: &whalereinv1.DeviceStatusQuery{
			WorkspaceId: "workspace-1", HostId: "host-1", DeviceId: "device-1",
		},
	}}
	cases := []struct {
		name      string
		service   *fakeService
		wantState string
		wantMiss  bool
		wantErr   bool
	}{
		{"state", &fakeService{deviceState: "active"}, "active", false, false},
		{"missing", &fakeService{deviceErr: external.ErrDeviceGrantMissing}, "", true, false},
		{"failure", &fakeService{deviceErr: errors.New("store failed")}, "", false, true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			handlers := newHandlers(t, tc.service, nil)
			receipt, err := handlers.DeviceStatus(context.Background(), commandFor(KindDeviceStatus, query))
			if tc.wantErr {
				if err == nil {
					t.Fatal("expected an error")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			result := receipt.Payload.GetDeviceStatusResult()
			if result.GetState() != tc.wantState || result.GetMissing() != tc.wantMiss {
				t.Fatalf("result = %+v", result)
			}
		})
	}
	handlers := newHandlers(t, &fakeService{}, nil)
	if _, err := handlers.DeviceStatus(context.Background(), commandFor(KindDeviceStatus,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_DeviceStatusQuery{
			DeviceStatusQuery: &whalereinv1.DeviceStatusQuery{HostId: "host-1"},
		}})); err == nil {
		t.Fatal("incomplete query was accepted")
	}
}

func TestHostClientsMapping(t *testing.T) {
	query := &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostClientsQuery{
		HostClientsQuery: &whalereinv1.HostClientsQuery{
			WorkspaceId: "workspace-1", HostId: "host-1", EnrollmentRevision: "2",
		},
	}}
	service := &fakeService{clients: external.HostClientList{
		Presence: "known",
		Devices: []external.HostClient{
			{DeviceID: "device-1", Connected: true},
			{DeviceID: "device-2"},
			{DeviceID: ""},
		},
	}}
	handlers := newHandlers(t, service, nil)
	receipt, err := handlers.HostClients(context.Background(), commandFor(KindHostClients, query))
	if err != nil {
		t.Fatal(err)
	}
	result := receipt.Payload.GetHostClients()
	if result.GetPresence() != "known" || len(result.GetObservingDeviceIds()) != 2 ||
		result.GetObservingDeviceIds()[0] != "device-1" ||
		!result.GetConnected()["device-1"] || result.GetConnected()["device-2"] {
		t.Fatalf("host clients result = %+v", result)
	}
	service = &fakeService{clientsErr: errors.New("client read failed")}
	handlers = newHandlers(t, service, nil)
	if _, err := handlers.HostClients(context.Background(), commandFor(KindHostClients, query)); err == nil {
		t.Fatal("client read failure was ignored")
	}
	handlers = newHandlers(t, &fakeService{}, nil)
	if _, err := handlers.HostClients(context.Background(), commandFor(KindHostClients,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostClientsQuery{
			HostClientsQuery: &whalereinv1.HostClientsQuery{HostId: "host-1"},
		}})); err == nil {
		t.Fatal("incomplete query was accepted")
	}
}
