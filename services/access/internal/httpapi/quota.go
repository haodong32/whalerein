package httpapi

// Typed traffic-quota refusal. A relay block is a cost-control state, not a
// credential error: the response carries a stable code, the meter and the
// absolute reset time so a client backs off instead of dropping its credential.

import (
	"context"
	"net/http"
	"time"
)

const quotaExhaustedCode = "quota_exhausted"

// QuotaChecker reports whether a Device's workspace has an active relay block.
// An error is treated as not blocked (fail open): quota is cost protection,
// never an authorization input.
type QuotaChecker interface {
	RelayBlock(ctx context.Context, deviceID, hostID string) (resetAt time.Time, blocked bool, err error)
}

type quotaExhaustedResponse struct {
	Code    string `json:"code"`
	Reason  string `json:"reason"`
	Meter   string `json:"meter"`
	ResetAt string `json:"resetAt"`
}

// denyRelayQuota writes the typed refusal when the Device's workspace is
// relay-blocked. It reports whether it handled the request.
func (s *Server) denyRelayQuota(w http.ResponseWriter, r *http.Request, deviceID, hostID string) bool {
	if s.deps.Quota == nil {
		return false
	}
	resetAt, blocked, err := s.deps.Quota.RelayBlock(r.Context(), deviceID, hostID)
	if err != nil {
		// Fail open: a local read error must not become a credential or
		// authorization denial.
		meta := requestMetaFrom(r.Context())
		s.deps.Logger.Warn("relay quota check failed",
			"trace_id", traceIDFrom(meta), "error", s.deps.Masker.Redact(err.Error(), s.redactions(meta)))
		return false
	}
	if !blocked {
		return false
	}
	s.denyRelayQuotaReset(w, r, resetAt)
	return true
}

// denyRelayQuotaReset writes the typed relay refusal for an already-resolved
// reset time (for example a relay block found at the access-http object
// boundary).
func (s *Server) denyRelayQuotaReset(w http.ResponseWriter, r *http.Request, resetAt time.Time) {
	if meta := requestMetaFrom(r.Context()); meta != nil {
		meta.errorCode = quotaExhaustedCode
	}
	w.Header().Set("Cache-Control", "no-store")
	s.writeQuotaExhausted(w, "relay", resetAt)
}

// denyObjectQuota writes the same stable quota_exhausted document for an
// active object block. Object admission refuses Reserve and S3 Plan; an
// already-issued signed URL keeps its remaining presign TTL.
func (s *Server) denyObjectQuota(w http.ResponseWriter, r *http.Request, resetAt time.Time) {
	if meta := requestMetaFrom(r.Context()); meta != nil {
		meta.errorCode = quotaExhaustedCode
	}
	w.Header().Set("Cache-Control", "no-store")
	s.writeQuotaExhausted(w, "object", resetAt)
}

// writeQuotaExhausted writes the shared document after the caller has set the
// request metadata and no-store header.
func (s *Server) writeQuotaExhausted(w http.ResponseWriter, meter string, resetAt time.Time) {
	s.writeJSON(w, http.StatusTooManyRequests, quotaExhaustedResponse{
		Code:    quotaExhaustedCode,
		Reason:  quotaExhaustedCode,
		Meter:   meter,
		ResetAt: resetAt.UTC().Format(time.RFC3339),
	})
}

func traceIDFrom(meta *requestMeta) string {
	if meta == nil {
		return ""
	}
	return meta.traceID
}
