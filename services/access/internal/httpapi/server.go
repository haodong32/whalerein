// Package httpapi is the public HTTP surface for WhaleRein Access.
//
// It routes requests, checks bearer credentials and encodes protobuf JSON.
// The Access services own durable state, authorization and WebSocket operations.
package httpapi

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"regexp"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/selfstatus"
)

// Header names fixed by the HTTP tracing contract.
const (
	TraceHeader = "X-Whalerein-Trace-Id"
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

// SelfStatusService is the bounded bootstrap relay boundary. A nil service
// keeps the route registered and answers unsupported_capability.
type SelfStatusService interface {
	Submit(ctx context.Context, input selfstatus.Input) (*whalereinv1.SelfStatus, error)
}

// Dependencies wires the HTTP server.
type Dependencies struct {
	SeparateMetrics          bool
	RequireDeviceSession     bool
	SessionAuthorityRevision string
	Auth                     AuthService
	Pairing                  PairingService
	// Directory serves the pre-pair Host display directory. A nil value keeps
	// the route registered and answers unavailable.
	Directory       DirectoryService
	Readiness       *diagnostics.Readiness
	Metrics         *diagnostics.Metrics
	Masker          *diagnostics.Masker
	Logger          *slog.Logger
	MaxBodyBytes    int64
	ClientAddress   *clientaddr.Resolver
	ClientReference *clientaddr.Referencer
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
	// Standalone is the public Host enrollment seam. It is set only in
	// Standalone mode: External mode leaves it nil and registers no
	// /v1/standalone route, so the public port answers 404 for every admin or
	// enrollment path.
	Standalone StandaloneEnrollment
}

// ExternalService is the external account mode boundary.
type ExternalService interface {
	EnrollHost(ctx context.Context, request *whalereinv1.HostEnrollmentRequest) (*whalereinv1.HostEnrollmentResponse, error)
	EnrollmentStatusForHost(ctx context.Context, hostID string, proof external.HostOwnershipProof) (*whalereinv1.HostEnrollmentStatus, error)
	OperationStatus(ctx context.Context, operationID string) (*whalereinv1.OperationStatus, error)
	RecoverCredential(ctx context.Context, hostID string, authorization *whalereinv1.ExternalAuthorization, proof external.HostOwnershipProof) (*external.CredentialReplacement, error)
}

// Server owns the public HTTP handler.
type Server struct {
	deps            Dependencies
	public          http.Handler
	controlRequests chan struct{}
	// controlMu guards controlBySource, the bounded per-source accounting for
	// the global controlRequests pool. Entries exist only while their source
	// holds at least one slot, so the map never grows beyond the pool size.
	controlMu       sync.Mutex
	controlBySource map[string]int
}

const (
	// controlSlots is the node-wide ceiling on concurrent public control
	// requests admitted before their body, signature or portable authorization
	// is checked.
	controlSlots = 32
	// controlSlotsPerSource is the share of that pool one resolved client
	// address may hold at once. The rest stays available to other sources, so
	// a single caller parking incomplete bodies cannot deny pairing,
	// enrollment, recovery, authority or fence traffic from elsewhere. The
	// shared pool still bounds distributed abuse.
	controlSlotsPerSource = 8
)

// New constructs the HTTP server.
func New(deps Dependencies) (*Server, error) {
	if deps.Auth == nil || deps.Pairing == nil {
		return nil, errors.New("httpapi: auth and pairing are required")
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
	s := &Server{
		deps:            deps,
		controlRequests: make(chan struct{}, controlSlots),
		controlBySource: make(map[string]int),
	}
	notFound := func(w http.ResponseWriter, r *http.Request) { s.writeError(w, r, errRouteNotFound) }
	methodError := func(w http.ResponseWriter, r *http.Request) { s.writeError(w, r, errMethod) }
	s.public = s.instrument(newRouterWithFallbacks(s.publicRoutes(), notFound, methodError))
	return s, nil
}

// PublicHandler returns the handler bound to the configured public listener.
func (s *Server) PublicHandler() http.Handler { return s.public }

func (s *Server) publicRoutes() []routeSpec {
	routes := []routeSpec{
		{method: http.MethodPost, pattern: "/v1/pairing/invitations", handler: s.limitControl(s.handleInvitation)},
		{method: http.MethodPost, pattern: "/v1/pairing/claims", handler: s.limitControl(s.handleClaim)},
		{method: http.MethodGet, pattern: "/v1/hosts", handler: s.handleHosts},
		{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/directory", handler: s.handleHostDirectory},
		{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/self-status", handler: s.handleSelfStatus},
		{method: http.MethodDelete, pattern: "/v1/devices/{device_id}", handler: s.handleDeleteDevice},
		{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/devices/{device_id}/revocation", handler: s.limitControl(s.handleHostRevocation)},
		{method: http.MethodPost, pattern: "/v1/relay/objects", handler: s.handleRelayReserve},
		{method: http.MethodPut, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayUpload},
		{method: http.MethodPost, pattern: "/v1/relay/objects/{object_id}/finish", handler: s.handleRelayFinish},
		// Relay ciphertext downloads are read-only GET, never HEAD: the handler
		// opens the object's leased reader and streams/meters every byte, so a
		// bodyless HEAD would still read and charge the whole object.
		{method: http.MethodGet, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayFetch, noHead: true},
		{method: http.MethodPost, pattern: "/v1/relay/objects/{object_id}/verify", handler: s.handleRelayVerify},
		{method: http.MethodDelete, pattern: "/v1/relay/objects/{object_id}", handler: s.handleRelayDelete},
		{method: http.MethodPost, pattern: "/v1/relay/attachments/fence", handler: s.limitControl(s.handleRelayAttachmentFence)},
		{method: http.MethodGet, pattern: "/healthz", handler: s.handleHealth},
		{method: http.MethodGet, pattern: "/readyz", handler: s.handleReady},
	}
	if !s.deps.SeparateMetrics {
		routes = append(routes, routeSpec{method: http.MethodGet, pattern: "/metrics", handler: s.handleMetrics})
	}
	// The public Standalone port exposes exactly one enrollment route. Every
	// management path lives on the separate loopback admin listener, and
	// External mode registers no /v1/standalone route at all.
	if s.deps.Standalone != nil {
		routes = append(routes, routeSpec{method: http.MethodPost,
			pattern: "/v1/standalone/hosts/enroll", handler: s.limitControl(s.handleStandaloneEnroll)})
	}
	// External endpoints are registered in every build. A deployment that did
	// not enable external account mode answers 501 unsupported_capability, so
	// a mistyped path (404) stays distinguishable from a disabled mode.
	return append(routes,
		routeSpec{method: http.MethodGet, pattern: "/v1/external/hosts/{host_id}/pairings/{operation_id}", handler: s.handleExternalPairingStatus},
		routeSpec{method: http.MethodPost, pattern: "/v1/sessions/{session_id}/proof", handler: s.limitControl(s.handleSessionProof)},
		routeSpec{method: http.MethodPost, pattern: "/v1/hosts/{host_id}/authority", handler: s.limitControl(s.handleRelayAuthority)},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts", handler: s.limitControl(s.handleEnrollHost)},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/devices/pairing", handler: s.limitControl(s.handleCloudPairing)},
		routeSpec{method: http.MethodPost, pattern: "/v1/enrollments/hosts/{host_id}/credential", handler: s.limitControl(s.handleCredentialReplacement)},
		routeSpec{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/authority", handler: s.handleHostAuthority},
		routeSpec{method: http.MethodGet, pattern: "/v1/hosts/{host_id}/enrollment", handler: s.limitControl(s.handleHostEnrollmentProofStatus)},
		routeSpec{method: http.MethodGet, pattern: "/v1/operations/{operation_id}", handler: s.handleOperationStatus},
	)
}

// limitControl bounds concurrent work performed before a control request's
// signature or portable authorization can be checked. Both the node-wide pool
// and the resolved source's share are acquired before the handler runs and are
// released together on return, including a panic or an abandoned body read.
func (s *Server) limitControl(handler func(http.ResponseWriter, *http.Request, map[string]string)) func(http.ResponseWriter, *http.Request, map[string]string) {
	return func(w http.ResponseWriter, r *http.Request, params map[string]string) {
		source := s.controlSourceKey(r)
		if !s.acquireControlSlot(source) {
			// A rejected caller may still be sending an incomplete body.
			// net/http otherwise drains up to 256 KiB of that body before it
			// flushes the response, which would delay the shed 429 and pin the
			// connection. HTTP/2 has no such drain and forbids this header.
			if r.ProtoMajor < 2 {
				w.Header().Set("Connection", "close")
			}
			s.writeError(w, r, errControlBusy)
			return
		}
		defer s.releaseControlSlot(source)
		handler(w, r, params)
	}
}

// controlSourceKey returns the per-source admission key. It uses the identity
// the request pipeline already resolved with the trusted-proxy rules, and
// falls back to the same resolver when a handler wrapper is exercised without
// the observer. An unavailable identity maps to one shared fail-closed bucket,
// matching the standalone enrollment limiter, rather than an unlimited budget.
func (s *Server) controlSourceKey(r *http.Request) string {
	var client clientaddr.Identity
	if meta := requestMetaFrom(r.Context()); meta != nil {
		client = meta.client
	} else {
		client = s.deps.ClientAddress.Resolve(r.RemoteAddr, r.Header)
	}
	if client.Address.IsValid() {
		return client.Address.Unmap().String()
	}
	return ""
}

// acquireControlSlot reserves one global control slot and one unit of the
// source's budget. It never waits: either both are held or neither is.
func (s *Server) acquireControlSlot(source string) bool {
	s.controlMu.Lock()
	defer s.controlMu.Unlock()
	if s.controlBySource[source] >= controlSlotsPerSource {
		return false
	}
	select {
	case s.controlRequests <- struct{}{}:
		s.controlBySource[source]++
		return true
	default:
		return false
	}
}

// releaseControlSlot returns one unit of the source's budget and the matching
// global slot. It removes the source entry once its count reaches zero, so the
// accounting map stays bounded by the held slots and needs no expiry sweep.
func (s *Server) releaseControlSlot(source string) {
	s.controlMu.Lock()
	defer s.controlMu.Unlock()
	if held := s.controlBySource[source]; held <= 1 {
		delete(s.controlBySource, source)
	} else {
		s.controlBySource[source] = held - 1
	}
	<-s.controlRequests
}

func newRouterWithFallbacks(routes []routeSpec, notFound, methodError func(http.ResponseWriter, *http.Request)) *router {
	r := newRouter(routes)
	r.notFound = notFound
	r.methodError = methodError
	return r
}

func (s *Server) instrument(router *router) http.Handler {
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
			s.deps.Metrics.ObserveBusinessHTTP(r.Method, meta.route, status, duration)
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
