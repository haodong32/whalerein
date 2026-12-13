package httpapi

import (
	"context"
	"net/http"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// RequestLookup is the read-only authoritative request-state boundary.
//
// The durable HTTP submit/heartbeat/forward lane is retired; this lookup only
// answers a Device's read of a request it already owns so Core can decide the
// proven outcome of a foreground wait.
type RequestLookup interface {
	ReleaseState(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (*whalereinv1.RequestState, error)
}

// handleRequestState answers the read-only authoritative status/result lookup.
func (s *Server) handleRequestState(w http.ResponseWriter, r *http.Request, params map[string]string) {
	identity, err := s.requireDevice(r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	requestID := params["request_id"]
	if !validResourceID(requestID) || s.deps.RequestLookup == nil {
		s.writeError(w, r, errRouteNotFound)
		return
	}
	limit := s.deps.MaxBodyBytes
	if limit <= 0 {
		limit = 0
	}
	state, err := s.deps.RequestLookup.ReleaseState(r.Context(), identity.DeviceID, identity.SessionID, requestID, limit)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	// The quota decision was evaluated against the request's own Host by the
	// retired lane. Preserve the same refusal after the durable release read
	// so a blocked Device never receives ciphertext.
	if s.denyRelayQuota(w, r, identity.DeviceID, state.GetHostId()) {
		return
	}
	s.writeProto(w, http.StatusOK, state)
}
