package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"

	"github.com/whalerein/whalerein/services/access/internal/standalone"
)

// StandaloneEnrollment is the public enrollment business seam. It is present
// only when Access runs in Standalone mode; External mode registers no
// /v1/standalone route at all, so the public port answers 404.
type StandaloneEnrollment interface {
	Enroll(ctx context.Context, clientKey string, request standalone.EnrollRequest) (standalone.EnrollResponse, error)
}

// maxEnrollBodyBytes bounds the public enrollment submission.
const maxEnrollBodyBytes = 64 << 10

// handleStandaloneEnroll redeems one operator-minted enrollment token. The
// response body and status mapping are fixed by the Standalone contract; the
// generic protojson error envelope is deliberately not used here.
func (s *Server) handleStandaloneEnroll(w http.ResponseWriter, r *http.Request, _ map[string]string) {
	if s.deps.Standalone == nil {
		s.writeError(w, r, errRouteNotFound)
		return
	}
	body, err := readBoundedJSONBody(w, r, maxEnrollBodyBytes)
	if err != nil {
		writeEnrollError(w, http.StatusBadRequest, "invalid_request", "request body is not valid JSON", "")
		return
	}
	var request standalone.EnrollRequest
	decoder := json.NewDecoder(bytes.NewReader(body))
	if err := decoder.Decode(&request); err != nil {
		// Unknown fields from a newer Hub are ignored; only a malformed or
		// wrong-typed body is rejected.
		writeEnrollError(w, http.StatusBadRequest, "invalid_request", "request body is not valid JSON", "")
		return
	}
	// One enrollment request is exactly one JSON document. A second document or
	// trailing bytes are malformed input: without this check the first document
	// would enroll the Host while the rest of the body went unread.
	var trailing json.RawMessage
	if err := decoder.Decode(&trailing); !errors.Is(err, io.EOF) {
		writeEnrollError(w, http.StatusBadRequest, "invalid_request", "request body is not valid JSON", "")
		return
	}
	response, err := s.deps.Standalone.Enroll(r.Context(), s.enrollmentClientKey(r), request)
	if err != nil {
		var invalid *standalone.InvalidRequestError
		var limited *standalone.RateLimitedError
		switch {
		case errors.As(err, &limited):
			writeEnrollError(w, http.StatusTooManyRequests, "rate_limited", "",
				standalone.RetryAfterSeconds(limited.RetryAfter))
		case errors.Is(err, standalone.ErrTokenInvalid):
			writeEnrollError(w, http.StatusUnauthorized, "token_invalid", "", "")
		case errors.Is(err, standalone.ErrTokenExpired):
			writeEnrollError(w, http.StatusGone, "token_expired", "", "")
		case errors.Is(err, standalone.ErrTokenUsed):
			writeEnrollError(w, http.StatusConflict, "token_used", "", "")
		case errors.As(err, &invalid):
			writeEnrollError(w, http.StatusBadRequest, "invalid_request", invalid.Message, "")
		default:
			s.deps.Logger.Error("standalone enrollment failed", "error", err.Error())
			writeEnrollError(w, http.StatusInternalServerError, "internal", "internal error", "")
		}
		return
	}
	s.writeJSON(w, http.StatusOK, response)
}

// enrollmentClientKey is the limiter key. The trusted-proxy resolver is the only
// address authority; an unresolvable address maps to the shared fail-closed
// bucket instead of an unlimited allowance.
func (s *Server) enrollmentClientKey(r *http.Request) string {
	client := s.deps.ClientAddress.Resolve(r.RemoteAddr, r.Header)
	if client.Address.IsValid() {
		return client.Address.String()
	}
	return ""
}

// enrollError is the fixed enrollment error body.
type enrollError struct {
	Error   string `json:"error"`
	Message string `json:"message,omitempty"`
}

// writeEnrollError writes one enrollment error. The body never echoes a token,
// hash, key or signature fragment.
func writeEnrollError(w http.ResponseWriter, status int, code, message, retryAfter string) {
	if retryAfter != "" {
		w.Header().Set("Retry-After", retryAfter)
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	payload, err := json.Marshal(enrollError{Error: code, Message: message})
	if err != nil {
		payload = []byte(`{"error":"internal"}`)
	}
	_, _ = w.Write(payload)
}
