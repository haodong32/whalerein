package httpapi

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/proto"
)

type authorityRelayBody struct {
	Authority string `json:"authority"`
}

// handleRelayAuthority forwards a Cloud-signed scoped authority to its Host on
// behalf of the authenticated Device session.
func (s *Server) handleRelayAuthority(w http.ResponseWriter, r *http.Request, params map[string]string) {
	service, ok := s.deps.External.(interface {
		RelayAuthority(context.Context, string, *whalereinv1.ScopedAuthority) error
	})
	if !ok {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	credential, err := bearerToken(r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	data, err := readBoundedJSONBody(w, r, 64*1024)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	var body authorityRelayBody
	if err := json.Unmarshal(data, &body); err != nil {
		s.writeError(w, r, errInvalidBody)
		return
	}
	if !validHostIDPath(params["host_id"]) {
		s.writeError(w, r, errInvalidID)
		return
	}
	raw, decodeErr := base64.RawURLEncoding.DecodeString(body.Authority)
	if decodeErr != nil || len(raw) == 0 {
		s.writeError(w, r, errInvalidBody)
		return
	}
	authority := &whalereinv1.ScopedAuthority{}
	if err := proto.Unmarshal(raw, authority); err != nil || authority.GetHostId() != params["host_id"] {
		s.writeError(w, r, errInvalidBody)
		return
	}
	if err := service.RelayAuthority(r.Context(), credential, authority); err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeJSON(w, http.StatusOK, map[string]string{"state": "forwarded"})
}
