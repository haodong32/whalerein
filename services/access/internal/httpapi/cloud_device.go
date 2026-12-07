package httpapi

import (
	"context"
	"encoding/json"
	"net/http"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/external"
)

type externalDeviceService interface {
	PairDevice(context.Context, *whalereinv1.ExternalAuthorization, *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error)
}

func (s *Server) handleCloudPairing(w http.ResponseWriter, r *http.Request, _ map[string]string) {
	service, ok := s.deps.External.(externalDeviceService)
	if !ok {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	body, err := s.readJSONBody(w, r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	var envelope map[string]json.RawMessage
	if err := json.Unmarshal(body, &envelope); err != nil || len(envelope) != 2 {
		s.writeError(w, r, errInvalidBody)
		return
	}
	var authorization whalereinv1.ExternalAuthorization
	var claim whalereinv1.PairingClaimRequest
	if err := decodeJSONMessage(envelope["authorization"], &authorization); err != nil {
		s.writeError(w, r, err)
		return
	}
	if err := decodeJSONMessage(envelope["claim"], &claim); err != nil {
		s.writeError(w, r, err)
		return
	}
	ctx := r.Context()
	if token, err := bearerToken(r); err == nil {
		ctx = external.WithDeviceSessionCredential(ctx, token)
	}
	response, err := service.PairDevice(ctx, &authorization, &claim)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	s.writeProto(w, http.StatusOK, response)
}
