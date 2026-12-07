// Package httpapi is the public and internal HTTP surface for WhaleRein Access.
//
// It routes requests, checks bearer credentials and encodes protobuf JSON.
// The Access services own durable state, authorization and MQTT operations.
package httpapi

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"regexp"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/policy"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"github.com/whalerein/whalerein/services/access/internal/selfstatus"
)

// Header names fixed by the internal broker callback contract.
const (
	TraceHeader    = "X-Whalerein-Trace-Id"
	InternalHeader = "X-Whalerein-Internal-Token"
)

// traceIDPattern is the accepted client-supplied correlation alphabet. It
// excludes quotes, spaces and newlines so a trace id can never forge a log
// record or an HTTP header value.
var traceIDPattern = regexp.MustCompile(`^[A-Za-z0-9._:-]{1,128}$`)

// AuthService is the auth package boundary used by HTTP.
type AuthService interface {
	AuthenticateAdmin(token string) error
	AuthenticateDeviceToken(ctx context.Context, token string) (auth.Identity, error)
	AuthorizeHost(ctx context.Context, identity auth.Identity, hostID string) error
	ListHosts(ctx context.Context, identity auth.Identity, limit, offset int) ([]auth.HostView, bool, error)
	RevokeDevice(ctx context.Context, deviceID string) error
	AuthenticateHostRequest(ctx context.Context, proof auth.HostProof) error
	RevokeHostGrantProof(ctx context.Context, proof auth.HostProof) error
	AuthenticateBroker(ctx context.Context, clientID, username, password string) (auth.BrokerIdentity, error)
	BrokerPolicy(ctx context.Context, identity auth.BrokerIdentity) (policy.Connection, error)
}

// PairingService is the pairing package boundary used by HTTP.
type PairingService interface {
	CreateInvitation(ctx context.Context, hostID string) (*whalereinv1.PairingInvitation, error)
	Claim(ctx context.Context, request *whalereinv1.PairingClaimRequest) (*whalereinv1.PairingClaimResponse, error)
}

// DirectoryService is the pre-pair Host display directory boundary. It reads
// only the exact unfinished invitation identified by the caller's token.
type DirectoryService interface {
	HostDirectory(ctx context.Context, hostID, invitation string) (*whalereinv1.HostDirectory, error)
}

// RequestService is the requests package boundary used by HTTP.
type RequestService interface {
	SubmitReceipt(ctx context.Context, input requests.SubmitInput) (*whalereinv1.RequestReceipt, error)
	ReleaseState(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (*whalereinv1.RequestState, error)
	HostForRequest(ctx context.Context, deviceID, requestID string) (string, error)
	RenewLease(ctx context.Context, deviceID, sessionID, requestID string) error
}

// SelfStatusService is the bounded bootstrap relay boundary. A nil service
// keeps the route registered and answers unsupported_capability.
type SelfStatusService interface {
	Submit(ctx context.Context, input selfstatus.Input) (*whalereinv1.SelfStatus, error)
}

// Dependencies wires the HTTP server.
type Dependencies struct {
	RequireDeviceSession     bool
	SessionAuthorityRevision string
	Auth                     AuthService
	Pairing                  PairingService
	Requests                 RequestService
	// Directory serves the pre-pair Host display directory. A nil value keeps
	// the route registered and answers unavailable.
	Directory       DirectoryService
	Readiness       *diagnostics.Readiness
	Metrics         *diagnostics.Metrics
	Masker          *diagnostics.Masker
	Logger          *slog.Logger
	InternalToken   string
	MaxBodyBytes    int64
	ClientAddress   *clientaddr.Resolver
	ClientReference *clientaddr.Referencer
	HostPresence    external.HostPresence
	// SelfStatus is the bounded HTTPS bootstrap relay for a Device that lost the
	// last ordinary grant receipt. It is not an ordinary submission path.
	SelfStatus SelfStatusService
	// SelfStatusMaxBytes bounds the bootstrap envelope. Zero takes the package
	// ceiling.
	SelfStatusMaxBytes int64
	// Relay is the temporary ciphertext directory. A nil value keeps the
	// routes registered and answers unsupported_capability.
	Relay RelayService
	// External serves external account mode when it is configured. Standalone
	// deployments leave it nil and keep the invitation routes only.
	External ExternalService
	// Quota answers the typed relay refusal. A nil value keeps quota
	// enforcement absent and every route behaves as before.
	Quota QuotaChecker
	// Meter receives HTTPS relay body bytes after an authenticated data
	// exchange. A nil value keeps metering absent and every route unchanged.
	Meter RelayUsageMeter
}

// ExternalService is the external account mode boundary.
type ExternalService interface {
	EnrollHost(ctx context.Context, request *whalereinv1.HostEnrollmentRequest) (*whalereinv1.HostEnrollmentResponse, error)
	EnrollmentStatus(ctx context.Context, hostID string) (*whalereinv1.HostEnrollmentStatus, error)
	EnrollmentStatusForHost(ctx context.Context, hostID string, proof external.HostOwnershipProof) (*whalereinv1.HostEnrollmentStatus, error)
	OperationStatus(ctx context.Context, operationID string) (*whalereinv1.OperationStatus, error)
	DisableHost(ctx context.Context, hostID string) (time.Time, error)
	RecoverCredential(ctx context.Context, hostID string, authorization *whalereinv1.ExternalAuthorization, proof external.HostOwnershipProof) (*external.CredentialReplacement, error)
}

// Server owns the public and internal HTTP handlers.
type Server struct {
	deps            Dependencies
	public          http.Handler
	internal        http.Handler
	controlRequests chan struct{}
}

// New constructs the HTTP server.
func New(deps Dependencies) (*Server, error) {
	if deps.Auth == nil || deps.Pairing == nil || deps.Requests == nil {
		return nil, errors.New("httpapi: auth, pairing and requests are required")
	}
	if deps.Readiness == nil {
		return nil, errors.New("httpapi: readiness is required")
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	if deps.Masker == nil {
		deps.Masker = diagnostics.NewMasker()
	}
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	if deps.MaxBodyBytes <= 0 {
		deps.MaxBodyBytes = 24 << 20
	}
	if deps.Relay == nil {
		deps.Relay = disabledRelay{}
	}
	if deps.ClientAddress == nil {
		resolver, err := clientaddr.NewResolver(nil)
		if err != nil {
			return nil, err
		}
		deps.ClientAddress = resolver
	}
	s := &Server{deps: deps, controlRequests: make(chan struct{}, 32)}
	notFound := func(w http.ResponseWriter, r *http.Request) { s.writeError(w, r, errRouteNotFound) }
	methodError := func(w http.ResponseWriter, r *http.Request) { s.writeError(w, r, errMethod) }
	s.public = s.instrument(newRouterWithFallbacks(s.publicRoutes(), notFound, methodError), false)
	s.internal = s.instrument(newRouterWithFallbacks(s.internalRoutes(), notFound, methodError), true)
	return s, nil
}

// PublicHandler returns the handler bound to the configured public listener.
func (s *Server) PublicHandler() http.Handler { return s.public }

// InternalHandler returns the handler bound to the internal listener. Every
// route requires the fixed internal callback header.
func (s *Server) InternalHandler() http.Handler { return s.internal }

func (s *Server) publicRoutes() []routeSpec {
	routes := []routeSpec{
		{method: http.MethodPost, pattern: "/v1/pairing/invitations", handler: s.limitControl(s.handleInvitation)},
		{method: http.MethodPost, pattern: "/v1/pairing/claims", handler: s.limitControl(s.handleClaim)},
		{method: http.MethodGet, pattern: "/v1/hosts", handler: s.handleHosts},
		{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/directory", handler: s.handleHostDirectory},
		{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/requests", handler: s.handleSubmit},
		{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/self-status", handler: s.handleSelfStatus},
		{method: http.MethodGet, pattern: "/v1/requests/{request_id}", handler: s.handleGetRequest},
		{method: http.MethodPost, pattern: "/v1/requests/{request_id}/heartbeat", handler: s.handleHeartbeat},
		{method: http.MethodDelete, pattern: "/v1/devices/{device_id}", handler: s.handleDeleteDevice},
		{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/devices/{device_id}/revocation", handler: s.limitControl(s.handleHostRevocation)},
		{method: http.MethodPost, pattern: "/v1/relay/objects", handler: s.handleRelayReserve},
		{method: http.MethodPut, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayUpload},
		{method: http.MethodPost, pattern: "/v1/relay/objects/{object_id}/finish", handler: s.handleRelayFinish},
		{method: http.MethodGet, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayFetch},
		{method: http.MethodPost, pattern: "/v1/relay/objects/{object_id}/verify", handler: s.handleRelayVerify},
		{method: http.MethodDelete, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayDelete},
		{method: http.MethodPost, pattern: "/v1/relay/attachments/fence", handler: s.limitControl(s.handleRelayAttachmentFence)},
		{method: http.MethodGet, pattern: "/healthz", handler: s.handleHealth},
		{method: http.MethodGet, pattern: "/readyz", handler: s.handleReady},
		{method: http.MethodGet, pattern: "/metrics", handler: s.handleMetrics},
	}
	// External endpoints are registered in every build. A deployment that did
	// not enable external account mode answers 501 unsupported_capability, so
	// a mistyped path (404) stays distinguishable from a disabled mode.
	return append(routes,
		routeSpec{method: http.MethodGet, pattern: "/v1/external/hosts/{host_id}/pairings/{operation_id}", handler: s.handleExternalPairingStatus},
		routeSpec{method: http.MethodPost, pattern: "/v1/external/sessions/{session_id}/permission", handler: s.handleInstallExternalDeviceSession},
		routeSpec{method: http.MethodPost, pattern: "/v1/external/sessions/{session_id}/revocation", handler: s.handleRevokeExternalDeviceSession},
		routeSpec{method: http.MethodPost, pattern: "/v1/sessions/{session_id}/proof", handler: s.limitControl(s.handleSessionProof)},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts", handler: s.limitControl(s.handleEnrollHost)},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/devices/pairing", handler: s.limitControl(s.handleCloudPairing)},
		routeSpec{method: http.MethodGet, pattern: "/v1/enrollments/hosts/{host_id}/devices/{device_id}", handler: s.handleCloudDeviceStatus},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts/{host_id}/devices/{device_id}/revocation", handler: s.handleCloudDeviceRevocation},
		routeSpec{method: http.MethodGet, pattern: "/v1/enrollments/hosts/{host_id}", handler: s.handleEnrollmentStatus},
		routeSpec{method: http.MethodGet, pattern: "/v1/enrollments/hosts/{host_id}/clients", handler: s.handleHostClients},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts/{host_id}/disable", handler: s.handleDisableHostEnrollment},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts/{host_id}/credential", handler: s.limitControl(s.handleCredentialReplacement)},
		routeSpec{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/authority", handler: s.handleHostAuthority},
		routeSpec{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/enrollment", handler: s.limitControl(s.handleHostEnrollmentProofStatus)},
		routeSpec{method: http.MethodGet, pattern: "/v1/operations/{operation_id}", handler: s.handleOperationStatus},
	)
}

// limitControl bounds concurrent work performed before a control request's
// signature or portable authorization can be checked.
func (s *Server) limitControl(handler func(http.ResponseWriter, *http.Request, map[string]string)) func(http.ResponseWriter, *http.Request, map[string]string) {
	return func(w http.ResponseWriter, r *http.Request, params map[string]string) {
		select {
		case s.controlRequests <- struct{}{}:
			defer func() { <-s.controlRequests }()
			handler(w, r, params)
		default:
			s.writeError(w, r, errControlBusy)
		}
	}
}

func (s *Server) internalRoutes() []routeSpec {
	return []routeSpec{
		{method: http.MethodPost, pattern: "/internal/broker/connect", handler: s.handleBrokerConnect},
	}
}

func newRouterWithFallbacks(routes []routeSpec, notFound, methodError func(http.ResponseWriter, *http.Request)) *router {
	r := newRouter(routes)
	r.notFound = notFound
	r.methodError = methodError
	return r
}

func (s *Server) instrument(router *router, internal bool) http.Handler {
	if internal {
		base := router
		guard := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if !s.internalTokenOK(r.Header.Get(InternalHeader)) {
				s.writeError(w, r, errInternalToken)
				return
			}
			base.ServeHTTP(w, r)
		})
		return s.observe(s.recordRelayUsage(guard))
	}
	return s.observe(s.recordRelayUsage(router))
}

func (s *Server) observe(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		client := s.deps.ClientAddress.Resolve(r.RemoteAddr, r.Header)
		meta := &requestMeta{traceID: traceID(r), client: client}
		ctx := withRequestMeta(diagnostics.WithTraceID(r.Context(), meta.traceID), meta)
		r = r.WithContext(ctx)
		w.Header().Set(TraceHeader, meta.traceID)
		recorder := &statusWriter{ResponseWriter: w}
		started := time.Now()
		defer func() {
			if recovered := recover(); recovered != nil {
				s.deps.Logger.Error("http handler panic", "trace_id", meta.traceID)
				if !recorder.wrote {
					s.writeError(recorder, r, errPanic)
				}
			}
			duration := time.Since(started)
			status := recorder.Status()
			s.deps.Metrics.ObserveHTTP(duration, meta.errorCode)
			s.deps.Metrics.ObserveHTTPRoute(meta.route, status, duration)
			attrs := []any{
				"method", r.Method,
				"route", meta.route,
				"status", status,
				"code", meta.errorCode,
				"duration_ms", duration.Milliseconds(),
				"trace_id", meta.traceID,
				"client_addr_status", string(client.Source),
			}
			if ref, window := s.deps.ClientReference.Reference(client.Address, started); ref != "" {
				attrs = append(attrs, "client_ref", ref, "client_ref_window", window)
			}
			if meta.requestID != "" {
				attrs = append(attrs, "request", s.deps.Masker.Request(meta.requestID))
			}
			if status >= 500 {
				s.deps.Logger.Error("http request", attrs...)
			} else if status >= 400 {
				s.deps.Logger.Warn("http request", attrs...)
			} else {
				s.deps.Logger.Info("http request", attrs...)
			}
		}()
		next.ServeHTTP(recorder, r)
	})
}

func traceID(r *http.Request) string {
	if value := r.Header.Get(TraceHeader); validTraceID(value) {
		return value
	}
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err == nil {
		return hex.EncodeToString(raw)
	}
	return fmt.Sprintf("t-%d", time.Now().UnixNano())
}

// validTraceID accepts the bounded correlation-id alphabet. Arbitrary client
// text is rejected and replaced with a fresh server id, so a caller cannot
// inject log structure or make two operations share a trace.
func validTraceID(value string) bool {
	return traceIDPattern.MatchString(value)
}

func (s *Server) internalTokenOK(value string) bool {
	if value == "" || s.deps.InternalToken == "" {
		return false
	}
	left := sha256.Sum256([]byte(value))
	right := sha256.Sum256([]byte(s.deps.InternalToken))
	return subtle.ConstantTimeCompare(left[:], right[:]) == 1
}

type requestMeta struct {
	traceID   string
	client    clientaddr.Identity
	route     string
	requestID string
	errorCode string
	params    map[string]string
}

type statusWriter struct {
	http.ResponseWriter
	status int
	wrote  bool
}

func (w *statusWriter) WriteHeader(code int) {
	if !w.wrote {
		w.status = code
		w.wrote = true
	}
	w.ResponseWriter.WriteHeader(code)
}

func (w *statusWriter) Write(data []byte) (int, error) {
	if !w.wrote {
		w.WriteHeader(http.StatusOK)
	}
	return w.ResponseWriter.Write(data)
}

func (w *statusWriter) Status() int {
	if !w.wrote {
		return http.StatusOK
	}
	return w.status
}

func (w *statusWriter) Flush() {
	if flusher, ok := w.ResponseWriter.(http.Flusher); ok {
		flusher.Flush()
	}
}

func (w *statusWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }
