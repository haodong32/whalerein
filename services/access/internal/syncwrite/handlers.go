// Package syncwrite maps Cloud's node-sync write commands onto Access's
// external account service. Commands are idempotent on their durable operation
// id or frozen grant scope, so a broadcast command may reach a node that never
// owned the enrollment; that node acknowledges it as a no-op instead of
// retrying forever.
package syncwrite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

// Command kinds accepted by this package. They match the NodeSyncPayload cases
// Cloud attaches to a node-sync command.
const (
	KindHostRemoval      = "host_removal"
	KindDeviceRevocation = "device_revocation"
	KindSessionPermit    = "session_permit"
)

// Session permit actions accepted by SessionPermit.
const (
	SessionPermitInstall = "install"
	SessionPermitRevoke  = "revoke"
)

// Service is the write surface used by the handlers. *external.Service
// implements it; the interface keeps the handlers independent of store
// construction.
type Service interface {
	RevokeDeviceGrant(context.Context, string, string, string) error
}

// HostRemover is the scoped durable removal contract. It is optional so a
// build that has not adopted it can still apply the legacy bodyless disable.
type HostRemover interface {
	RemoveHost(context.Context, string, external.RemovalRequest) (external.RemovalReceipt, error)
}

// LegacyHostDisabler is the bodyless removal contract. It carries no durable
// removal operation or frozen target, so it is used only for an empty target.
type LegacyHostDisabler interface {
	DisableHost(context.Context, string) (time.Time, error)
}

// DeviceSessions is the signed session-permit write surface. *external.Service
// implements it: install verifies Cloud's authorization per node, and revoke is
// an idempotent durable fence.
type DeviceSessions interface {
	InstallDeviceSession(context.Context, string, *whalereinv1.ExternalAuthorization) error
	RevokeDeviceSession(context.Context, string, int64) error
}

// Dependencies wires the write handlers.
type Dependencies struct {
	// Service is the external account write surface. It is required.
	Service Service
	// DeviceSessions installs and revokes Device session permits. It is
	// required when the sync channel is enabled.
	DeviceSessions DeviceSessions
}

// Handlers applies the node-sync write commands.
type Handlers struct {
	service        Service
	deviceSessions DeviceSessions
}

// New validates the write handler dependencies.
func New(deps Dependencies) (*Handlers, error) {
	if deps.Service == nil {
		return nil, errors.New("syncwrite: external service is required")
	}
	if deps.DeviceSessions == nil {
		return nil, errors.New("syncwrite: external device sessions are required")
	}
	return &Handlers{service: deps.Service, deviceSessions: deps.DeviceSessions}, nil
}

// Register installs every write handler on the sync client. A duplicate kind
// is refused by the client rather than silently replaced.
func (h *Handlers) Register(client *accesssync.Client) error {
	if client == nil {
		return errors.New("syncwrite: sync client is required")
	}
	registrations := []struct {
		kind    string
		handler accesssync.Handler
	}{
		{KindHostRemoval, accesssync.HandlerFunc(h.HostRemoval)},
		{KindDeviceRevocation, accesssync.HandlerFunc(h.DeviceRevocation)},
		{KindSessionPermit, accesssync.HandlerFunc(h.SessionPermit)},
	}
	for _, registration := range registrations {
		if err := client.RegisterCommand(registration.kind, registration.handler); err != nil {
			return err
		}
	}
	return nil
}

// removalTargetJSON is the frozen target Cloud embeds in a host_removal
// command. It is a local shape on purpose: Access owns the wire structure of
// this package and does not depend on a Cloud-only serialization type.
type removalTargetJSON struct {
	WorkspaceID           string `json:"workspace_id"`
	HostID                string `json:"host_id"`
	EnrollmentOperationID string `json:"enrollment_operation_id"`
	EnrollmentRevision    string `json:"enrollment_revision"`
}

// HostRemoval durably disables one enrollment and revokes its grants. A node
// that does not own the enrollment acknowledges the broadcast as a no-op, and
// a transient failure is returned so the outbox retries it.
//
// The node-sync payload has no removal-receipt case yet, so an accepted write
// returns an empty receipt; Cloud observes the applied state through the
// enrollment status query. A service that only implements the legacy bodyless
// disable is used only when the command carries no frozen target.
func (h *Handlers) HostRemoval(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	payload := command.Payload.GetHostRemoval()
	if payload == nil {
		return accesssync.Receipt{}, errors.New("syncwrite: host_removal command payload is required")
	}
	operationID := payload.GetOperationId()
	if operationID == "" {
		return accesssync.Receipt{}, errors.New("syncwrite: host_removal command requires an operation id")
	}
	hostID, request, err := removalRequest(payload)
	if err != nil {
		return accesssync.Receipt{}, err
	}
	if remover, ok := h.service.(HostRemover); ok {
		// The frozen target wins; the command fields are only a fallback for
		// an older Cloud payload that predates target_json.
		if request.Target == nil {
			request.Target = commandRemovalTarget(payload)
		}
		if _, err := remover.RemoveHost(ctx, hostID, request); err != nil && !isNotFound(err) {
			return accesssync.Receipt{}, err
		}
		return accesssync.Receipt{}, nil
	}
	if request.Target != nil {
		return accesssync.Receipt{}, errors.New("syncwrite: host_removal target requires the scoped removal contract")
	}
	disabler, ok := h.service.(LegacyHostDisabler)
	if !ok {
		return accesssync.Receipt{}, errors.New("syncwrite: external service does not implement host removal")
	}
	if _, err := disabler.DisableHost(ctx, hostID); err != nil && !isNotFound(err) {
		return accesssync.Receipt{}, err
	}
	return accesssync.Receipt{}, nil
}

// removalRequest decodes the frozen target and the command-level fallback. The
// frozen JSON wins whenever it is present; a malformed target is refused
// instead of being interpreted as a bodyless removal.
func removalRequest(payload *whalereinv1.HostRemovalCommand) (string, external.RemovalRequest, error) {
	hostID := payload.GetHostId()
	request := external.RemovalRequest{RemovalOperationID: payload.GetOperationId()}
	if raw := payload.GetTargetJson(); raw != "" {
		var frozen removalTargetJSON
		if err := json.Unmarshal([]byte(raw), &frozen); err != nil {
			return "", external.RemovalRequest{}, fmt.Errorf("syncwrite: decode host_removal target: %w", err)
		}
		if frozen.HostID != "" {
			hostID = frozen.HostID
		}
		if frozen.WorkspaceID != "" || frozen.EnrollmentOperationID != "" || frozen.EnrollmentRevision != "" {
			request.Target = &external.RemovalTarget{
				WorkspaceID:           frozen.WorkspaceID,
				EnrollmentOperationID: frozen.EnrollmentOperationID,
				EnrollmentRevision:    frozen.EnrollmentRevision,
			}
		}
	}
	if hostID == "" {
		return "", external.RemovalRequest{}, errors.New("syncwrite: host_removal command requires a host id")
	}
	return hostID, request, nil
}

// commandRemovalTarget is the pre-target_json fallback. A command without any
// of those fields is a bodyless removal.
func commandRemovalTarget(payload *whalereinv1.HostRemovalCommand) *external.RemovalTarget {
	if payload.GetWorkspaceId() == "" && payload.GetEnrollmentRevision() == "" {
		return nil
	}
	return &external.RemovalTarget{
		WorkspaceID:        payload.GetWorkspaceId(),
		EnrollmentRevision: payload.GetEnrollmentRevision(),
	}
}

// DeviceRevocation revokes one Device grant. A missing grant, or an enrollment
// this node does not own, is an idempotent no-op so broadcast delivery is safe;
// a transient failure is returned so the outbox retries it.
func (h *Handlers) DeviceRevocation(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	payload := command.Payload.GetDeviceRevocation()
	if payload == nil {
		return accesssync.Receipt{}, errors.New("syncwrite: device_revocation command payload is required")
	}
	if payload.GetWorkspaceId() == "" || payload.GetHostId() == "" || payload.GetDeviceId() == "" {
		return accesssync.Receipt{}, errors.New("syncwrite: device_revocation command requires workspace, host and device ids")
	}
	if err := h.service.RevokeDeviceGrant(ctx, payload.GetWorkspaceId(), payload.GetHostId(), payload.GetDeviceId()); err != nil {
		if errors.Is(err, external.ErrDeviceGrantMissing) || isNotFound(err) {
			return accesssync.Receipt{}, nil
		}
		return accesssync.Receipt{}, err
	}
	return accesssync.Receipt{}, nil
}

// SessionPermit installs or revokes one Device session permit. Install is
// authority-verified per node, so applying the broadcast everywhere is safe;
// revoke is an idempotent durable fence. An unsupported action or shape is
// refused instead of being guessed.
func (h *Handlers) SessionPermit(ctx context.Context, command accesssync.Command) (accesssync.Receipt, error) {
	payload := command.Payload.GetSessionPermit()
	if payload == nil {
		return accesssync.Receipt{}, errors.New("syncwrite: session_permit command payload is required")
	}
	sessionID := payload.GetSessionId()
	if sessionID == "" {
		return accesssync.Receipt{}, errors.New("syncwrite: session_permit command requires a session id")
	}
	switch payload.GetAction() {
	case SessionPermitInstall:
		authorization := payload.GetAuthorization()
		if authorization == nil {
			return accesssync.Receipt{}, errors.New("syncwrite: session_permit install requires an authorization")
		}
		if err := h.deviceSessions.InstallDeviceSession(ctx, sessionID, authorization); err != nil {
			return accesssync.Receipt{}, err
		}
	case SessionPermitRevoke:
		if payload.GetRevision() <= 0 {
			return accesssync.Receipt{}, errors.New("syncwrite: session_permit revoke requires a positive revision")
		}
		if err := h.deviceSessions.RevokeDeviceSession(ctx, sessionID, payload.GetRevision()); err != nil {
			return accesssync.Receipt{}, err
		}
	default:
		return accesssync.Receipt{}, fmt.Errorf("syncwrite: unsupported session_permit action %q", payload.GetAction())
	}
	return accesssync.Receipt{}, nil
}

// isNotFound reports the stable external and store not-found refusals. Both
// mean the same thing for a broadcast command: this node does not own the
// enrollment, so there is nothing to apply.
func isNotFound(err error) bool {
	return errors.Is(err, external.ErrNotFound) || errors.Is(err, store.ErrNotFound)
}
