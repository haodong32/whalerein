package httpapi

// HTTPS relay metering. Relay usage is the sum of MQTT and Access HTTPS body
// bytes, so every authenticated data exchange adds the request and response
// bytes it actually transferred to the workspace's relay window. The counter
// runs after the handler returns, never changes the response and never fails
// it: a missing identity, an unknown workspace or a metering error only leaves
// the bytes unattributed.
//
// Exempt paths (never metered):
//   - operational: /healthz, /readyz, /metrics and every /internal/* callback;
//   - login/logout and pairing: POST /v1/pairing/invitations,
//     POST /v1/pairing/claims, GET /v1/hosts/{host_id}/directory,
//     POST /v1/sessions/{session_id}/proof and the managed-session
//     install/revocation routes, plus every /v1/enrollments/* route;
//   - revocation and removal: DELETE /v1/devices/{device_id},
//     POST /v1/hosts/{host_id}/devices/{device_id}/revocation,
//     POST /v1/enrollments/hosts/{host_id}/disable, credential replacement and
//     the Host attachment fence;
//   - the authority lease check GET /v1/hosts/{host_id}/authority and the Host
//     listing GET /v1/hosts.
//
// A route that authenticates no principal is skipped separately, and a
// quota_exhausted refusal is not relay traffic, so it is never counted.

import (
	"context"
	"io"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"

	"github.com/whalerein/whalerein/services/access/internal/auth"
)

// RelayUsageMeter is the narrow metering seam for HTTPS relay bytes. The meter
// resolves the identity a handler authenticated to its workspace and folds
// already-attributed bytes into that workspace's relay window. A nil
// dependency disables metering and leaves every response unchanged.
type RelayUsageMeter interface {
	WorkspaceForDevice(ctx context.Context, hostID, deviceID string) (string, error)
	WorkspaceForHost(ctx context.Context, hostID string) (string, error)
	RecordRelayBytes(ctx context.Context, workspace string, in, out uint64)
}

// relayUsageExemptRoutes lists the routes that never add relay usage. See the
// package comment above for the policy; an unmatched route (404/405) has no
// authenticated data exchange and is exempt as well.
var relayUsageExemptRoutes = map[string]struct{}{
	"/healthz": {},
	"/readyz":  {},
	"/metrics": {},
	// Host listing and the authority lease check are control plane.
	"/v1/hosts":                     {},
	"/v1/hosts/{host_id}/authority": {},
	// Login/logout equivalents: pairing, directory and enrollment.
	"/v1/pairing/invitations":                              {},
	"/v1/pairing/claims":                                   {},
	"/v1/hosts/{host_id}/directory":                        {},
	"/v1/sessions/{session_id}/proof":                      {},
	"/v1/external/sessions/{session_id}/permission":        {},
	"/v1/external/hosts/{host_id}/pairings/{operation_id}": {},
	"/v1/enrollments/hosts":                                {},
	"/v1/enrollments/devices/pairing":                      {},
	"/v1/enrollments/hosts/{host_id}":                      {},
	"/v1/enrollments/hosts/{host_id}/clients":              {},
	"/v1/enrollments/hosts/{host_id}/devices/{device_id}":  {},
	"/v1/hosts/{host_id}/enrollment":                       {},
	"/v1/operations/{operation_id}":                        {},
	// Revocation, removal and credential lifecycle.
	"/v1/devices/{device_id}":                                        {},
	"/v1/hosts/{host_id}/devices/{device_id}/revocation":             {},
	"/v1/enrollments/hosts/{host_id}/devices/{device_id}/revocation": {},
	"/v1/enrollments/hosts/{host_id}/disable":                        {},
	"/v1/enrollments/hosts/{host_id}/credential":                     {},
	"/v1/external/sessions/{session_id}/revocation":                  {},
	"/v1/relay/attachments/fence":                                    {},
}

// relayUsageExempt reports whether a routed request is outside relay metering.
func relayUsageExempt(route string) bool {
	if route == "" || strings.HasPrefix(route, "/internal/") {
		return true
	}
	_, exempt := relayUsageExemptRoutes[route]
	return exempt
}

// requestUsage is the one mutable per-request usage holder. The metering
// middleware installs it before routing, an authentication helper records the
// principal it already verified, and the body/writer wrappers add the bytes
// actually transferred.
type requestUsage struct {
	in  atomic.Uint64
	out atomic.Uint64

	mu     sync.Mutex
	device auth.Identity
	hostID string
}

func withRequestUsage(ctx context.Context, usage *requestUsage) context.Context {
	return context.WithValue(ctx, requestUsageKey{}, usage)
}

func requestUsageFrom(ctx context.Context) *requestUsage {
	usage, _ := ctx.Value(requestUsageKey{}).(*requestUsage)
	return usage
}

type requestUsageKey struct{}

// recordDeviceIdentity stores the Device identity requireDevice just
// authenticated, so the metering middleware neither re-parses the token nor
// authenticates it a second time.
func recordDeviceIdentity(ctx context.Context, identity auth.Identity) {
	if usage := requestUsageFrom(ctx); usage != nil {
		usage.setDevice(identity)
	}
}

// recordHostIdentity stores a Host principal authenticated by a Host-signed
// data route. No such public route exists in this build (Host enrollment,
// authority and fence routes are control plane), so the Device path is the
// only production attribution; the seam stays complete for the Host branch.
func recordHostIdentity(ctx context.Context, hostID string) {
	if usage := requestUsageFrom(ctx); usage != nil {
		usage.setHost(hostID)
	}
}

func (u *requestUsage) setDevice(identity auth.Identity) {
	u.mu.Lock()
	u.device = identity
	u.mu.Unlock()
}

func (u *requestUsage) setHost(hostID string) {
	u.mu.Lock()
	u.hostID = hostID
	u.mu.Unlock()
}

func (u *requestUsage) principal() (auth.Identity, string) {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.device, u.hostID
}

func (u *requestUsage) counts() (uint64, uint64) { return u.in.Load(), u.out.Load() }

// recordRelayUsage installs the per-request holder and wraps the body and
// response writer. After the handler returns it resolves the recorded
// principal and adds the transferred bytes to the relay meter.
func (s *Server) recordRelayUsage(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if s.deps.Meter == nil {
			next.ServeHTTP(w, r)
			return
		}
		usage := &requestUsage{}
		r = r.WithContext(withRequestUsage(r.Context(), usage))
		if r.Body != nil {
			r.Body = &usageRequestBody{source: r.Body, usage: usage}
		}
		next.ServeHTTP(&usageResponseWriter{ResponseWriter: w, usage: usage}, r)
		s.publishRelayUsage(r, usage)
	})
}

// publishRelayUsage resolves the recorded principal after the response has
// been written. It never blocks on or fails the response: every error leaves
// the bytes unattributed.
func (s *Server) publishRelayUsage(r *http.Request, usage *requestUsage) {
	in, out := usage.counts()
	if in == 0 && out == 0 {
		return
	}
	meta := requestMetaFrom(r.Context())
	if meta == nil || relayUsageExempt(meta.route) || meta.errorCode == quotaExhaustedCode {
		return
	}
	// An aborted request cancels its context, but the bytes already sent still
	// belong to the workspace. Attribution outlives that cancellation.
	ctx := context.WithoutCancel(r.Context())
	workspace, err := s.relayUsageWorkspace(ctx, usage, meta)
	if err != nil {
		s.deps.Logger.Debug("relay usage not attributed",
			"trace_id", meta.traceID,
			"error", s.deps.Masker.Redact(err.Error(), s.redactions(meta)))
		return
	}
	if workspace == "" {
		return
	}
	s.deps.Meter.RecordRelayBytes(ctx, workspace, in, out)
}

func (s *Server) relayUsageWorkspace(ctx context.Context, usage *requestUsage, meta *requestMeta) (string, error) {
	identity, hostID := usage.principal()
	if hostID != "" {
		return s.deps.Meter.WorkspaceForHost(ctx, hostID)
	}
	if identity.DeviceID == "" {
		return "", nil
	}
	// Prefer the Host named by the route so a Device with grants to several
	// workspaces is charged to the one it just talked to.
	if routeHostID := meta.params["host_id"]; routeHostID != "" {
		hostID = routeHostID
	}
	return s.deps.Meter.WorkspaceForDevice(ctx, hostID, identity.DeviceID)
}

// usageRequestBody counts request bytes as the handler reads them, so a
// streamed, truncated or rejected upload is charged for what the client
// actually sent rather than its Content-Length.
type usageRequestBody struct {
	source io.ReadCloser
	usage  *requestUsage
}

func (b *usageRequestBody) Read(data []byte) (int, error) {
	n, err := b.source.Read(data)
	if n > 0 {
		b.usage.in.Add(uint64(n))
	}
	return n, err
}

func (b *usageRequestBody) Close() error { return b.source.Close() }

// usageResponseWriter counts response bytes as they are accepted by the
// connection. A short write counts only the bytes the client received, and
// Flush keeps streaming behavior unchanged.
type usageResponseWriter struct {
	http.ResponseWriter
	usage *requestUsage
}

func (w *usageResponseWriter) Write(data []byte) (int, error) {
	n, err := w.ResponseWriter.Write(data)
	if n > 0 {
		w.usage.out.Add(uint64(n))
	}
	return n, err
}

func (w *usageResponseWriter) Flush() {
	if flusher, ok := w.ResponseWriter.(http.Flusher); ok {
		flusher.Flush()
	}
}

func (w *usageResponseWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }
