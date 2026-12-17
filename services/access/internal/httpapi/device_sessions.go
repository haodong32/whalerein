package httpapi

import (
	"context"
	"net/http"

	"github.com/whalerein/whalerein/services/access/internal/external"
)

type externalDeviceSessions interface {
	DeviceSessionPairingStatus(context.Context, string, string, string) (string, error)
}

type externalDeviceSessionOutcomes interface {
	DeviceSessionPairingOutcome(context.Context, string, string, string) (external.PairingStatus, error)
}

func (s *Server) handleExternalPairingStatus(w http.ResponseWriter, r *http.Request, params map[string]string) {
	service, ok := s.deps.External.(externalDeviceSessions)
	if !ok {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	token, err := bearerToken(r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	hostID, operationID := params["host_id"], params["operation_id"]
	if !validHostIDPath(hostID) || !validOpaqueIDPath(operationID) {
		s.writeError(w, r, errInvalidID)
		return
	}
	status := external.PairingStatus{}
	if detailed, ok := service.(externalDeviceSessionOutcomes); ok {
		outcome, err := detailed.DeviceSessionPairingOutcome(r.Context(), token, hostID, operationID)
		if err != nil {
			s.writeError(w, r, classifyExternal(err))
			return
		}
		status = outcome
	} else {
		state, err := service.DeviceSessionPairingStatus(r.Context(), token, hostID, operationID)
		if err != nil {
			s.writeError(w, r, classifyExternal(err))
			return
		}
		status.State = state
	}
	payload := map[string]string{"state": status.State}
	if status.State == "ready" && status.GrantID != "" {
		payload["grantId"] = status.GrantID
	}
	s.writeJSON(w, http.StatusOK, payload)
}
