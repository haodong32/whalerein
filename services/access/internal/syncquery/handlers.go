// Package syncquery maps Cloud's node-sync read queries onto Access's external
// account service and the local presence source. Results are ephemeral: they
// are returned to the sync client for the next request and never persisted.
package syncquery

import (
	"context"
	"errors"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

// Query kinds accepted by this package. They match the NodeSyncPayload cases
// Cloud attaches to a node-sync query.
const (
	KindEnrollmentStatus = "enrollment_status"
	KindDeviceStatus     = "device_status"
	KindHostClients      = "host_clients"
)

// Service is the read surface used by the query handlers. *external.Service
// implements it; the interface keeps the handlers independent of store
// construction.
type Service interface {
	EnrollmentStatus(context.Context, string) (*whalereinv1.HostEnrollmentStatus, error)
	EnrollmentRevocationCount(context.Context, string) (int, error)
	DeviceGrantStatus(context.Context, string, string, string) (string, error)
	HostClients(context.Context, string, string, string) (external.HostClientList, error)
}

// Dependencies wires the query handlers.
type Dependencies struct {
	// Service is the external account read surface. It is required.
	Service Service
	// Presence reports the live Host connection used for enrollment presence.
	// A nil source reports unavailable.
	Presence external.HostPresence
}

// Handlers answers the node-sync read queries.
type Handlers struct {
	service  Service
	presence external.HostPresence
}

// New validates the query handler dependencies.
func New(deps Dependencies) (*Handlers, error) {
	if deps.Service == nil {
		return nil, errors.New("syncquery: external service is required")
	}
	return &Handlers{service: deps.Service, presence: deps.Presence}, nil
}

// Register installs every query handler on the sync client. A duplicate kind
// is refused by the client rather than silently replaced.
func (h *Handlers) Register(client *accesssync.Client) error {
	if client == nil {
		return errors.New("syncquery: sync client is required")
	}
	registrations := []struct {
		kind    string
		handler accesssync.QueryHandler
	}{
		{KindEnrollmentStatus, accesssync.QueryHandlerFunc(h.EnrollmentStatus)},
		{KindDeviceStatus, accesssync.QueryHandlerFunc(h.DeviceStatus)},
		{KindHostClients, accesssync.QueryHandlerFunc(h.HostClients)},
	}
	for _, registration := range registrations {
		if err := client.RegisterQuery(registration.kind, registration.handler); err != nil {
			return err
		}
	}
	return nil
}

// EnrollmentStatus answers one durable enrollment read. Confirmed absence is a
// successful `missing` result; any other store failure is an error result.
func (h *Handlers) EnrollmentStatus(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	query := command.Payload.GetEnrollmentStatusQuery()
	if query.GetHostId() == "" {
		return accesssync.Receipt{}, errors.New("syncquery: enrollment_status_query requires a host id")
	}
	status, err := h.service.EnrollmentStatus(ctx, query.GetHostId())
	if errors.Is(err, external.ErrNotFound) {
		return accesssync.Receipt{Payload: enrollmentStatusPayload(&whalereinv1.EnrollmentStatusResult{
			HostId:  query.GetHostId(),
			Missing: true,
		})}, nil
	}
	if err != nil {
		return accesssync.Receipt{}, err
	}
	revocations, err := h.service.EnrollmentRevocationCount(ctx, query.GetHostId())
	if errors.Is(err, external.ErrNotFound) {
		return accesssync.Receipt{Payload: enrollmentStatusPayload(&whalereinv1.EnrollmentStatusResult{
			HostId:  query.GetHostId(),
			Missing: true,
		})}, nil
	}
	if err != nil {
		return accesssync.Receipt{}, err
	}
	result := &whalereinv1.EnrollmentStatusResult{
		HostId:                       status.GetHostId(),
		WorkspaceId:                  status.GetWorkspaceId(),
		EnrollmentRevision:           status.GetEnrollmentRevision(),
		State:                        enrollmentStateName(status.GetState()),
		OperationId:                  status.GetOperationId(),
		RemovalState:                 status.GetRemovalState(),
		RemovalOperationId:           status.GetRemovalOperationId(),
		CredentialGeneration:         status.GetCredentialGeneration(),
		CurrentCredentialOperationId: status.GetCurrentCredentialOperationId(),
		HostSigningPublicKey:         status.GetHostSigningPublicKey(),
		HostPqPublicKey:              status.GetHostPqPublicKey(),
		Presence:                     h.enrollmentPresence(query.GetHostId(), status),
		RemovalEnforcedAtUnixMs:      status.GetRemovalEnforcedAtUnixMs(),
		RevocationCount:              int32(revocations),
	}
	return accesssync.Receipt{Payload: enrollmentStatusPayload(result)}, nil
}

func enrollmentStatusPayload(result *whalereinv1.EnrollmentStatusResult) *whalereinv1.NodeSyncPayload {
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusResult{
		EnrollmentStatusResult: result,
	}}
}

// enrollmentStateName renders the control enum using the wire names the admin
// HTTP response already exposes.
func enrollmentStateName(state whalereinv1.EnrollmentState) string {
	switch state {
	case whalereinv1.EnrollmentState_enrollment_ready:
		return "enrollment_ready"
	case whalereinv1.EnrollmentState_enrollment_disabled:
		return "enrollment_disabled"
	default:
		return "enrollment_pending"
	}
}

// enrollmentPresence mirrors the durable enrollment semantics: a pending or
// disabled enrollment is offline; a ready enrollment follows the live Host
// presence, and an unknown source is unavailable rather than silently offline.
func (h *Handlers) enrollmentPresence(hostID string, status *whalereinv1.HostEnrollmentStatus) string {
	switch status.GetState() {
	case whalereinv1.EnrollmentState_enrollment_pending, whalereinv1.EnrollmentState_enrollment_disabled:
		return "offline"
	case whalereinv1.EnrollmentState_enrollment_ready:
		if h.presence != nil {
			if online, known := h.presence.HostPresence(hostID); known {
				if online {
					return "online"
				}
				return "offline"
			}
		}
	}
	return "unavailable"
}

// DeviceStatus answers one Device grant read. A known scope without a grant is
// a successful `missing` result; any other store failure is an error result.
func (h *Handlers) DeviceStatus(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	query := command.Payload.GetDeviceStatusQuery()
	if query.GetWorkspaceId() == "" || query.GetHostId() == "" || query.GetDeviceId() == "" {
		return accesssync.Receipt{}, errors.New("syncquery: device_status_query requires workspace, host and device ids")
	}
	state, err := h.service.DeviceGrantStatus(ctx, query.GetWorkspaceId(), query.GetHostId(), query.GetDeviceId())
	if errors.Is(err, external.ErrDeviceGrantMissing) {
		return accesssync.Receipt{Payload: deviceStatusPayload(&whalereinv1.DeviceStatusResult{Missing: true})}, nil
	}
	if err != nil {
		return accesssync.Receipt{}, err
	}
	return accesssync.Receipt{Payload: deviceStatusPayload(&whalereinv1.DeviceStatusResult{State: state})}, nil
}

func deviceStatusPayload(result *whalereinv1.DeviceStatusResult) *whalereinv1.NodeSyncPayload {
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_DeviceStatusResult{
		DeviceStatusResult: result,
	}}
}

// HostClients answers one Host client observation read. The result carries the
// paired Device ids, the observation presence and each Device's connected
// state; it never contains Session or channel identifiers.
func (h *Handlers) HostClients(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	query := command.Payload.GetHostClientsQuery()
	if query.GetWorkspaceId() == "" || query.GetHostId() == "" || query.GetEnrollmentRevision() == "" {
		return accesssync.Receipt{}, errors.New("syncquery: host_clients_query requires workspace, host and enrollment revision")
	}
	list, err := h.service.HostClients(ctx, query.GetWorkspaceId(), query.GetHostId(), query.GetEnrollmentRevision())
	if err != nil {
		return accesssync.Receipt{}, err
	}
	result := &whalereinv1.HostClients{
		ObservingDeviceIds: make([]string, 0, len(list.Devices)),
		Presence:           list.Presence,
		Connected:          make(map[string]bool, len(list.Devices)),
	}
	for _, device := range list.Devices {
		if device.DeviceID == "" {
			continue
		}
		result.ObservingDeviceIds = append(result.ObservingDeviceIds, device.DeviceID)
		result.Connected[device.DeviceID] = device.Connected
	}
	return accesssync.Receipt{Payload: &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_HostClients{HostClients: result},
	}}, nil
}
