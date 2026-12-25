// Standalone admin plane. The listener is loopback-only and only started in
// Standalone mode; every route requires the existing admin bearer. External
// (Cloud) Access never mounts these handlers.
package standalone

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// maxAdminBodyBytes bounds one admin JSON request. Every admin request is tiny.
const maxAdminBodyBytes = 64 << 10

// AdminAuth verifies the configured admin bearer. *auth.Service implements it.
type AdminAuth interface {
	AuthenticateAdmin(token string) error
}

// AdminStore is the durable admin-plane seam. *store.Store implements it.
type AdminStore interface {
	ListStandaloneHosts(ctx context.Context) ([]store.StandaloneHost, error)
	DisableStandaloneHost(ctx context.Context, hostID string, at time.Time) (time.Time, error)
	ListStandaloneDevices(ctx context.Context, hostID string) ([]store.StandaloneDevice, error)
}

// AdminPresence is the live WebSocket presence seam used for `online` and for
// closing a revoked Host's connections immediately. *ws.Server adapts to it in
// cmd/server.
type AdminPresence interface {
	IsHostOnline(ctx context.Context, hostID string) bool
	DeviceOnline(deviceID string) bool
	KickHost(hostID string) int
}

// DeviceRevoker reuses the existing device revocation logic. *auth.Service
// implements it.
type DeviceRevoker interface {
	RevokeDevice(ctx context.Context, deviceID string) error
}

// AdminDeps wires the admin handler.
type AdminDeps struct {
	Auth       AdminAuth
	Store      AdminStore
	Enrollment *EnrollmentService
	Presence   AdminPresence
	Devices    DeviceRevoker
	Logger     *slog.Logger
	Now        func() time.Time
}

// AdminHandler serves the loopback management API.
type AdminHandler struct {
	deps AdminDeps
	now  func() time.Time
}

// NewAdminHandler validates the admin dependencies.
func NewAdminHandler(deps AdminDeps) (*AdminHandler, error) {
	if deps.Auth == nil {
		return nil, errors.New("standalone: admin auth is required")
	}
	if deps.Store == nil {
		return nil, errors.New("standalone: admin store is required")
	}
	if deps.Enrollment == nil {
		return nil, errors.New("standalone: enrollment service is required")
	}
	if deps.Presence == nil {
		return nil, errors.New("standalone: presence is required")
	}
	if deps.Devices == nil {
		return nil, errors.New("standalone: device revoker is required")
	}
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	if deps.Now == nil {
		deps.Now = func() time.Time { return time.Now().UTC() }
	}
	return &AdminHandler{deps: deps, now: deps.Now}, nil
}

// adminAllowedOrder is the deterministic order of the Allow header, matching
// the public HTTP surface.
var adminAllowedOrder = []string{
	http.MethodOptions, http.MethodGet, http.MethodHead,
	http.MethodPost, http.MethodPut, http.MethodPatch, http.MethodDelete,
}

// adminHeadResponseWriter discards a HEAD response body while keeping its
// status and headers, matching the public surface's HEAD handling.
type adminHeadResponseWriter struct {
	http.ResponseWriter
}

func (w adminHeadResponseWriter) Write(data []byte) (int, error) { return len(data), nil }

// Handler returns the admin mux. Every route requires the admin bearer; an
// unknown path is a JSON 404 rather than the stdlib text response. Known paths
// follow the documented HTTP method matrix: a wrong method is 405 with Allow,
// OPTIONS is 204 with Allow, and HEAD is served by the GET route without a
// body. The admin bearer is checked before routing, so a probe without it is
// still 401 and never learns the method matrix.
func (h *AdminHandler) Handler() http.Handler {
	type adminRoute struct {
		method  string
		pattern string
		handler func(http.ResponseWriter, *http.Request)
	}
	routes := []adminRoute{
		{http.MethodPost, "/v1/standalone/host-enrollment-tokens", h.handleCreateEnrollmentToken},
		{http.MethodGet, "/v1/standalone/hosts", h.handleListHosts},
		{http.MethodPost, "/v1/standalone/hosts/{host_id}/revoke", h.handleRevokeHost},
		{http.MethodGet, "/v1/standalone/devices", h.handleListDevices},
		{http.MethodDelete, "/v1/devices/{device_id}", h.handleDeleteDevice},
	}
	mux := http.NewServeMux()
	byPattern := make(map[string]map[string]bool, len(routes))
	for _, route := range routes {
		route := route
		if byPattern[route.pattern] == nil {
			byPattern[route.pattern] = map[string]bool{}
		}
		byPattern[route.pattern][route.method] = true
		mux.HandleFunc(route.method+" "+route.pattern, func(w http.ResponseWriter, r *http.Request) {
			if r.Method == http.MethodHead {
				w = adminHeadResponseWriter{ResponseWriter: w}
			}
			route.handler(w, r)
		})
	}
	for pattern, methods := range byPattern {
		if methods[http.MethodGet] {
			methods[http.MethodHead] = true
		}
		methods[http.MethodOptions] = true
		allowed := make([]string, 0, len(methods))
		for _, method := range adminAllowedOrder {
			if methods[method] {
				allowed = append(allowed, method)
			}
		}
		allow := strings.Join(allowed, ", ")
		pattern := pattern
		mux.HandleFunc(pattern, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Allow", allow)
			if r.Method == http.MethodOptions {
				w.WriteHeader(http.StatusNoContent)
				return
			}
			writeAdminError(w, http.StatusMethodNotAllowed, "invalid_request", "method not allowed")
		})
	}
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		writeAdminError(w, http.StatusNotFound, "not_found", "route not found")
	})
	return h.requireAdmin(mux)
}

// requireAdmin enforces a constant-time admin bearer check before any route.
func (h *AdminHandler) requireAdmin(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		token, err := adminBearerToken(r)
		if err != nil || h.deps.Auth.AuthenticateAdmin(token) != nil {
			writeAdminError(w, http.StatusUnauthorized, "unauthorized", "admin bearer token required")
			return
		}
		next.ServeHTTP(w, r)
	})
}

// handleCreateEnrollmentToken mints one enrollment token and URI.
func (h *AdminHandler) handleCreateEnrollmentToken(w http.ResponseWriter, r *http.Request) {
	var request struct {
		MaxUses    int `json:"maxUses"`
		TTLSeconds int `json:"ttlSeconds"`
	}
	if err := decodeAdminJSON(w, r, &request); err != nil {
		writeAdminError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	token, err := h.deps.Enrollment.CreateToken(r.Context(), request.MaxUses,
		time.Duration(request.TTLSeconds)*time.Second)
	if err != nil {
		var invalid *InvalidRequestError
		if errors.As(err, &invalid) {
			writeAdminError(w, http.StatusBadRequest, "invalid_request", invalid.Message)
			return
		}
		h.logError("create enrollment token", err)
		writeAdminError(w, http.StatusInternalServerError, "internal", "internal error")
		return
	}
	writeAdminJSON(w, http.StatusOK, token)
}

// handleListHosts lists every Standalone Host. The per-Host relay credential
// hash is never exposed: the response has no field for it.
func (h *AdminHandler) handleListHosts(w http.ResponseWriter, r *http.Request) {
	hosts, err := h.deps.Store.ListStandaloneHosts(r.Context())
	if err != nil {
		h.logError("list hosts", err)
		writeAdminError(w, http.StatusInternalServerError, "internal", "internal error")
		return
	}
	type hostView struct {
		HostID           string `json:"hostId"`
		DisplayName      string `json:"displayName"`
		Fingerprint      string `json:"fingerprint"`
		Online           bool   `json:"online"`
		DeviceCount      int    `json:"deviceCount"`
		DisabledAtUnixMs any    `json:"disabledAtUnixMs"`
		UpdatedAtUnixMs  int64  `json:"updatedAtUnixMs"`
	}
	views := make([]hostView, 0, len(hosts))
	for _, host := range hosts {
		var disabledAt any
		if host.DisabledAt != nil {
			disabledAt = host.DisabledAt.UnixMilli()
		}
		views = append(views, hostView{
			HostID:           host.HostID,
			DisplayName:      host.DisplayName,
			Fingerprint:      host.Fingerprint,
			Online:           h.deps.Presence.IsHostOnline(r.Context(), host.HostID),
			DeviceCount:      host.DeviceCount,
			DisabledAtUnixMs: disabledAt,
			UpdatedAtUnixMs:  host.UpdatedAt.UnixMilli(),
		})
	}
	writeAdminJSON(w, http.StatusOK, map[string]any{"hosts": views})
}

// handleRevokeHost marks one Host disabled and closes its live connections. It
// is idempotent and returns the stable disabled timestamp.
func (h *AdminHandler) handleRevokeHost(w http.ResponseWriter, r *http.Request) {
	hostID := r.PathValue("host_id")
	if !identifier.ValidHostID(hostID) {
		writeAdminError(w, http.StatusBadRequest, "invalid_request", "invalid host id")
		return
	}
	disabledAt, err := h.deps.Store.DisableStandaloneHost(r.Context(), hostID, h.now())
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeAdminError(w, http.StatusNotFound, "not_found", "host not found")
			return
		}
		h.logError("revoke host", err)
		writeAdminError(w, http.StatusInternalServerError, "internal", "internal error")
		return
	}
	// Presence is checked against the durable row, so closing live connections
	// after the disable commit cannot leave a reconnecting Host admitted.
	h.deps.Presence.KickHost(hostID)
	writeAdminJSON(w, http.StatusOK, map[string]any{
		"hostId":           hostID,
		"disabledAtUnixMs": disabledAt.UnixMilli(),
	})
}

// handleListDevices lists Host-scoped paired devices, optionally for one Host.
// Access stores no device display name or platform in Standalone mode, so those
// fields are reported empty instead of invented.
func (h *AdminHandler) handleListDevices(w http.ResponseWriter, r *http.Request) {
	hostID := strings.TrimSpace(r.URL.Query().Get("hostId"))
	if hostID != "" && !identifier.ValidHostID(hostID) {
		writeAdminError(w, http.StatusBadRequest, "invalid_request", "invalid host id")
		return
	}
	devices, err := h.deps.Store.ListStandaloneDevices(r.Context(), hostID)
	if err != nil {
		h.logError("list devices", err)
		writeAdminError(w, http.StatusInternalServerError, "internal", "internal error")
		return
	}
	type deviceView struct {
		DeviceID    string `json:"deviceId"`
		HostID      string `json:"hostId"`
		DisplayName string `json:"displayName"`
		Platform    string `json:"platform"`
		Revoked     bool   `json:"revoked"`
		Online      bool   `json:"online"`
	}
	views := make([]deviceView, 0, len(devices))
	for _, device := range devices {
		views = append(views, deviceView{
			DeviceID: device.DeviceID,
			HostID:   device.HostID,
			Revoked:  device.Revoked,
			Online:   h.deps.Presence.DeviceOnline(device.DeviceID),
		})
	}
	writeAdminJSON(w, http.StatusOK, map[string]any{"devices": views})
}

// handleDeleteDevice reuses the existing device revocation logic.
func (h *AdminHandler) handleDeleteDevice(w http.ResponseWriter, r *http.Request) {
	deviceID := r.PathValue("device_id")
	if !identifier.ValidDeviceID(deviceID) {
		writeAdminError(w, http.StatusBadRequest, "invalid_request", "invalid device id")
		return
	}
	if err := h.deps.Devices.RevokeDevice(r.Context(), deviceID); err != nil {
		if errors.Is(err, auth.ErrNotFound) || errors.Is(err, store.ErrNotFound) {
			writeAdminError(w, http.StatusNotFound, "not_found", "device not found")
			return
		}
		h.logError("revoke device", err)
		writeAdminError(w, http.StatusInternalServerError, "internal", "internal error")
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (h *AdminHandler) logError(operation string, err error) {
	h.deps.Logger.Error("standalone admin request failed", "operation", operation, "error", err.Error())
}

// adminBearerToken extracts the single admin bearer value.
func adminBearerToken(r *http.Request) (string, error) {
	header := strings.TrimSpace(r.Header.Get("Authorization"))
	const prefix = "Bearer "
	if len(header) <= len(prefix) || !strings.EqualFold(header[:len(prefix)], prefix) {
		return "", errors.New("missing bearer token")
	}
	token := strings.TrimSpace(header[len(prefix):])
	if token == "" {
		return "", errors.New("missing bearer token")
	}
	return token, nil
}

// decodeAdminJSON accepts an omitted body (documented defaults) and rejects a
// malformed one; unknown fields are ignored for cross-version tolerance.
func decodeAdminJSON(w http.ResponseWriter, r *http.Request, target any) error {
	body := http.MaxBytesReader(w, r.Body, maxAdminBodyBytes)
	decoder := json.NewDecoder(body)
	if err := decoder.Decode(target); err != nil {
		if errors.Is(err, io.EOF) {
			return nil
		}
		return adminBodyDecodeError(err)
	}
	// One request carries exactly one JSON document. A second document or any
	// trailing bytes are malformed input and must not be silently ignored:
	// without this check the first document would still create a token or
	// revoke a Host while the rest of the body went unread.
	var trailing json.RawMessage
	if err := decoder.Decode(&trailing); !errors.Is(err, io.EOF) {
		if err == nil {
			return errors.New("request body is not valid JSON")
		}
		return adminBodyDecodeError(err)
	}
	return nil
}

// adminBodyDecodeError maps a JSON/body-bound decode failure to the stable
// admin error text.
func adminBodyDecodeError(err error) error {
	var maxErr *http.MaxBytesError
	if errors.As(err, &maxErr) {
		return errors.New("request body too large")
	}
	return errors.New("request body is not valid JSON")
}

// adminError is the stable admin-plane error body.
type adminError struct {
	Error   string `json:"error"`
	Message string `json:"message,omitempty"`
}

func writeAdminError(w http.ResponseWriter, status int, code, message string) {
	writeAdminJSON(w, status, adminError{Error: code, Message: message})
}

func writeAdminJSON(w http.ResponseWriter, status int, value any) {
	data, err := json.Marshal(value)
	if err != nil {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = io.WriteString(w, `{"error":"internal","message":"internal error"}`)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_, _ = w.Write(data)
}

// RetryAfterSeconds converts a limiter delay into a Retry-After header value.
func RetryAfterSeconds(delay time.Duration) string {
	seconds := int64((delay + time.Second - 1) / time.Second)
	if seconds < 1 {
		seconds = 1
	}
	return strconv.FormatInt(seconds, 10)
}
