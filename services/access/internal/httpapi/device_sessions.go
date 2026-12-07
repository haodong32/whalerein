package httpapi

import (
	"context"
	"net/http"
)

type externalDeviceSessions interface {
	DeviceSessionPairingStatus(context.Context, string, string, string) (string, error)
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
	if !validResourceID(hostID) || !validResourceID(operationID) {
		s.writeError(w, r, errInvalidBody)
		return
	}
	state, err := service.DeviceSessionPairingStatus(r.Context(), token, hostID, operationID)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeJSON(w, http.StatusOK, map[string]string{"state": state})
}
