// Package query implements the transient WebSocket query and handshake lane.
//
// A Device publishes a deadline-bound HostRequest on
// host/{host}/device/{device}/query. Access admits it only with the
// transport-stamped connection reference, the current grant and enrollment, the
// exact correlation data and the fixed reply channel, then forwards the same
// envelope on the Host request channel. No durable request row is created. A
// matching HostResult resolves the transient waiter, issues any ciphertext
// reference and publishes the reply on the Device reply channel with the
// original connection target.
package query

import (
	"context"
	"crypto/subtle"
	"errors"
	"fmt"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

// Typed admission and completion refusals. They never carry a channel, peer
// identity or payload byte.
var (
	ErrInvalidChannel = errors.New("query: invalid channel")
	ErrInvalidKind    = errors.New("query: unsupported request kind")
	ErrInvalidBody    = errors.New("query: invalid body representation")
	ErrCorrelation    = errors.New("query: missing or mismatched correlation data")
	ErrMessageExpiry  = errors.New("query: missing or invalid message expiry")
	ErrExpired        = errors.New("query: request deadline has passed")
	ErrStaleConn      = errors.New("query: connection reference is not current")
	ErrScope          = errors.New("query: request scope does not match its channel")
	ErrGrant          = errors.New("query: grant is not active")
	ErrDuplicate      = errors.New("query: request id is already waiting")
	ErrCapacity       = errors.New("query: waiter bound reached")
	ErrProtocol       = errors.New("query: unsupported protocol or relay epoch")
	ErrNoWaiter       = errors.New("query: no matching waiter")
	ErrObject         = errors.New("query: result reference is not authorized")
)

// reserveExpiryRoundingMs tolerates the Host's whole-second expiry rounding
// when it reserves a result object for an admitted query.
const reserveExpiryRoundingMs = 1_000

// Store is the durable authority this service reads and updates.
type Store interface {
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
	GetPayload(ctx context.Context, objectID string) (store.PayloadObject, error)
	MarkPayloadIssued(ctx context.Context, scope store.PayloadIssueScope, now time.Time) (bool, error)
}

// proofSessionReader is the optional durable policy read that tells the query
// lane whether a managed App session has an App-session proof key. The concrete
// node store implements it; a store that omits it leaves managed sessions
// proof-required, which fails closed at the Host's dispatch gate.
type proofSessionReader interface {
	DeviceSessionHasProof(ctx context.Context, sessionID string) (bool, error)
}

// Connections reports the transport connection instances Access currently
// observes. An old epoch or a replaced connection never satisfies a query.
type Connections interface {
	DeviceConnectionSession(deviceID string, ref store.ConnectionRef) (string, bool)
}

// Hosts reports transport-derived Host presence.
type Hosts interface {
	HostPresence(hostID string) (online, known bool)
}

// Publisher publishes one complete WebSocket message.
type Publisher interface {
	PublishMessage(ctx context.Context, message ws.ServerMessage) error
}

// Config bounds the transient waiter registry and the accepted TTL.
type Config struct {
	MaxWaiters              int
	MaxWaitersPerConnection int
	MaxTTL                  time.Duration
	Now                     func() time.Time
}

type waiterKey struct {
	HostID, DeviceID, RequestID string
}

// A waiter retains only the immutable scope needed after forwarding.
type waiter struct {
	waiterKey
	DeviceSessionID string
	ChannelID       string
	Conn            store.ConnectionRef
	Grant           store.AdmissionGrant
	Deadline        time.Time
	Route           observation.Route
}

// Service owns the transient query waiters.
type Service struct {
	store       Store
	connections Connections
	hosts       Hosts
	publisher   Publisher
	config      Config
	metrics     *diagnostics.Metrics
	observation *observation.Sink

	mu      sync.Mutex
	waiters map[waiterKey]*waiter
}

// Dependencies wires the transient query service.
type Dependencies struct {
	Store       Store
	Connections Connections
	Hosts       Hosts
	Publisher   Publisher
	Config      Config
	Metrics     *diagnostics.Metrics
	Observation *observation.Sink
}

// New builds the transient query service.
func New(deps Dependencies) (*Service, error) {
	if deps.Store == nil || deps.Connections == nil || deps.Publisher == nil {
		return nil, errors.New("query: store, connections and publisher are required")
	}
	config := deps.Config
	if config.MaxWaiters <= 0 {
		config.MaxWaiters = 4096
	}
	if config.MaxWaitersPerConnection <= 0 {
		config.MaxWaitersPerConnection = 128
	}
	if config.MaxTTL <= 0 {
		config.MaxTTL = 10 * time.Minute
	}
	if config.Now == nil {
		config.Now = func() time.Time { return time.Now().UTC() }
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	return &Service{
		store:       deps.Store,
		connections: deps.Connections,
		hosts:       deps.Hosts,
		publisher:   deps.Publisher,
		config:      config,
		metrics:     deps.Metrics,
		observation: deps.Observation,
		waiters:     map[waiterKey]*waiter{},
	}, nil
}

// Admit validates one inbound query envelope and forwards it to the Host. The
// waiter is registered before publication so a fast result cannot race it.
func (s *Service) Admit(ctx context.Context, message ws.ServerMessage) (err error) {
	started := time.Now()
	requestID := ""
	requestScope := ""
	route := observation.RouteInline
	admitted := false
	defer func() {
		if admitted {
			return
		}
		outcome := admitOutcome(err)
		if requestID != "" {
			s.observeQuery(requestScope, requestID, route, 1, observation.QueryAdmit, outcome, 0)
		}
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("query_admit", time.Since(started), string(outcome))
		}
	}()
	parsed, err := ws.ParseChannel(message.Channel)
	if err != nil || parsed.Kind != ws.ChannelDevice || parsed.Verb != ws.VerbQuery {
		return ErrInvalidChannel
	}
	var request whalereinv1.HostRequest
	if err := proto.Unmarshal(message.Body, &request); err != nil {
		return ErrInvalidChannel
	}
	requestID = request.GetRequestId()
	requestScope = operationScope(parsed.HostID, parsed.DeviceID)
	route = queryRoute(&request)
	if request.GetProtocolVersion() != config.MinSupportedProtocolVersion || request.GetRelayVersion() != ws.RelayEpoch {
		return ErrProtocol
	}
	if request.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_QUERY &&
		request.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE {
		return ErrInvalidKind
	}
	if request.GetRequestId() == "" {
		return ErrInvalidBody
	}
	if request.GetHostId() != "" && request.GetHostId() != parsed.HostID {
		return ErrScope
	}
	if request.GetDeviceId() != "" && request.GetDeviceId() != parsed.DeviceID {
		return ErrScope
	}
	if err := validBody(&request); err != nil {
		return err
	}
	if message.Correlation == "" ||
		subtle.ConstantTimeCompare([]byte(message.Correlation), []byte(request.GetRequestId())) != 1 {
		return ErrCorrelation
	}
	if message.Deadline.IsZero() {
		return ErrMessageExpiry
	}
	now := s.config.Now()
	deadline := time.UnixMilli(request.GetExpiresAtUnixMs()).UTC()
	if request.GetExpiresAtUnixMs() <= 0 || !deadline.After(now) {
		return ErrExpired
	}
	if deadline.After(now.Add(s.config.MaxTTL)) {
		return ErrExpired
	}
	// The transport frame deadline can only shorten the application deadline.
	if message.Deadline.Before(deadline) {
		if !message.Deadline.After(now) {
			return ErrExpired
		}
		deadline = message.Deadline
	}
	// The connection reference must be the transport-stamped instance Access
	// currently observes for this Device.
	ref := store.ConnectionRef{
		Epoch: message.Publisher.Connection.Epoch,
		ID:    message.Publisher.Connection.ID,
	}
	if !ref.Valid() {
		return ErrStaleConn
	}
	deviceSession, active := s.connections.DeviceConnectionSession(parsed.DeviceID, ref)
	if !active {
		return ErrStaleConn
	}
	grant, err := s.store.AdmissionGrantFor(ctx, parsed.HostID, parsed.DeviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrGrant
		}
		return err
	}
	if !grant.Active || grant.HostID != parsed.HostID || grant.DeviceID != parsed.DeviceID {
		return ErrGrant
	}
	request.HostId = parsed.HostID
	request.DeviceId = parsed.DeviceID
	scope := &waiter{
		waiterKey:       waiterKey{parsed.HostID, parsed.DeviceID, request.GetRequestId()},
		DeviceSessionID: deviceSession, ChannelID: request.GetChannelId(),
		Conn: ref, Grant: grant, Deadline: deadline, Route: route,
	}
	if s.hosts != nil {
		if online, known := s.hosts.HostPresence(scope.HostID); !online {
			result := &whalereinv1.HostResult{
				Status: whalereinv1.OnlineStatus_host_offline,
			}
			if !known {
				result.Status = whalereinv1.OnlineStatus_failed
				result.ErrorCode = whalereinv1.ErrorCode_unavailable
			}
			s.recordQueryAdmission(scope, started)
			admitted = true
			return s.publishReply(ctx, scope, result, message.Deadline)
		}
	}
	needsForward, err := s.register(scope)
	if err != nil {
		return err
	}
	s.recordQueryAdmission(scope, started)
	admitted = true
	if !needsForward {
		return nil
	}
	if err := s.forward(ctx, scope, &request, message.Deadline); err != nil {
		s.removeWaiter(scope)
		return err
	}
	return nil
}

// validBody enforces the per-kind body representation: a handshake is always a
// small inline bootstrap body; a query is exactly one of inline or reference.
func validBody(request *whalereinv1.HostRequest) error {
	switch request.GetKind() {
	case whalereinv1.RequestKind_REQUEST_KIND_HANDSHAKE:
		if len(request.GetBody()) == 0 || request.GetBodyReference() != nil {
			return ErrInvalidBody
		}
		if request.GetCommandId() != "" || len(request.GetPayloadDigest()) != 0 {
			return ErrInvalidBody
		}
	case whalereinv1.RequestKind_REQUEST_KIND_QUERY:
		body := len(request.GetBody()) > 0
		reference := request.GetBodyReference() != nil
		if body == reference {
			return ErrInvalidBody
		}
	default:
		return ErrInvalidKind
	}
	return nil
}

// register installs one waiter before forwarding so a fast result cannot race
// admission. It reports whether this admission owns the forward; a repeated
// publication of the same request on the same connection is idempotent and
// must not ask the Host twice.
func (s *Service) register(scope *waiter) (bool, error) {
	key := scope.waiterKey
	s.mu.Lock()
	defer s.mu.Unlock()
	if existing, ok := s.waiters[key]; ok {
		if existing.Conn == scope.Conn {
			return false, nil
		}
		return false, ErrDuplicate
	}
	if len(s.waiters) >= s.config.MaxWaiters || s.connectionWaitersLocked(scope.Conn) >= s.config.MaxWaitersPerConnection {
		return false, ErrCapacity
	}
	s.waiters[key] = scope
	return true, nil
}

func (s *Service) removeWaiter(scope *waiter) {
	s.mu.Lock()
	if s.waiters[scope.waiterKey] == scope {
		delete(s.waiters, scope.waiterKey)
	}
	s.mu.Unlock()
}

// recordQueryAdmission emits the admission boundary once, after the waiter is
// registered and before forwarding begins.
func (s *Service) recordQueryAdmission(scope *waiter, started time.Time) {
	s.observeQuery(operationScope(scope.HostID, scope.DeviceID), scope.RequestID, scope.Route, 1, observation.QueryAdmit, observation.OutcomeOK, 0)
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("query_admit", time.Since(started), string(observation.OutcomeOK))
	}
}

func (s *Service) observeQuery(scope, request string, route observation.Route, attempt uint64, stage observation.QueryStage, outcome observation.Outcome, bytes int) {
	if s.observation == nil {
		return
	}
	event := observation.QueryEvent{
		Scope: scope, Request: request, Attempt: attempt, Route: route, Stage: stage, Outcome: outcome,
	}
	if bytes > 0 {
		event.Bytes = uint64(bytes)
		event.HasBytes = true
	}
	s.observation.Query(event)
}

func admitOutcome(err error) observation.Outcome {
	return observation.OutcomeForError(err, ErrExpired)
}

func queryRoute(request *whalereinv1.HostRequest) observation.Route {
	if request.GetBodyReference() != nil {
		return observation.RouteReference
	}
	return observation.RouteInline
}

func (s *Service) forward(ctx context.Context, scope *waiter, request *whalereinv1.HostRequest, upstream time.Time) (err error) {
	started := time.Now()
	defer func() {
		outcome := admitOutcome(err)
		s.observeQuery(operationScope(scope.HostID, scope.DeviceID), scope.RequestID, scope.Route, 1, observation.QueryForward, outcome, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("query_forward", time.Since(started), string(outcome))
		}
	}()
	request.ConnectionRef = scope.Conn.String()
	request.GrantGeneration = scope.Grant.GrantGeneration
	request.EnrollmentGeneration = scope.Grant.EnrollmentGeneration
	// Mirror the durable command lane: the client-supplied session/proof fields
	// are never relayed. Access names the managed App session that admitted
	// this query and enables the Host's proof_expected dispatch gate whenever
	// that session has an App-session proof key, so the Host requires its
	// installed, unexpired ScopedAuthority for this exact scope before dispatch.
	// A missing proof reader or a lookup failure keeps the gate on (fail
	// closed); only an explicit proof-less legacy session clears it. Standalone
	// connections carry no session and always forward proof_expected=false.
	request.DeviceSessionId = scope.DeviceSessionID
	request.ProofExpected = false
	if scope.DeviceSessionID != "" {
		request.ProofExpected = true
		if reader, ok := s.store.(proofSessionReader); ok {
			if expected, proofErr := reader.DeviceSessionHasProof(ctx, scope.DeviceSessionID); proofErr == nil {
				request.ProofExpected = expected
			}
		}
	}
	transport := request.GetTransport()
	if transport == nil {
		transport = &whalereinv1.RequestTransportMetadata{}
	}
	transport.GrantGeneration = scope.Grant.GrantGeneration
	transport.RevocationGeneration = scope.Grant.RevocationGeneration
	transport.EnrollmentGeneration = scope.Grant.EnrollmentGeneration
	request.Transport = transport
	payload, err := proto.Marshal(request)
	if err != nil {
		return fmt.Errorf("%w: marshal: %v", ErrInvalidBody, err)
	}
	deadline := effectiveDeadline(scope.Deadline, s.config.Now(), upstream)
	if deadline.IsZero() {
		return ErrExpired
	}
	err = s.publisher.PublishMessage(ctx, ws.ServerMessage{
		Channel:     ws.HostRequestChannel(scope.HostID),
		Body:        payload,
		Correlation: scope.RequestID,
		Deadline:    deadline,
	})
	if err == nil && s.metrics != nil {
		s.metrics.ObserveAccessStageBytes("query_forward", int64(len(payload)))
	}
	return err
}

func (s *Service) connectionWaitersLocked(ref store.ConnectionRef) int {
	count := 0
	for _, waiter := range s.waiters {
		if waiter.Conn == ref {
			count++
		}
	}
	return count
}

// Complete resolves one HostResult against a transient waiter. It returns true
// when the result belonged to the query lane (published or deliberately
// dropped); false lets the relay continue to the durable command path.
func (s *Service) Complete(ctx context.Context, hostID string, message ws.ServerMessage) bool {
	var result whalereinv1.HostResult
	if err := proto.Unmarshal(message.Body, &result); err != nil {
		return false
	}
	if result.GetRequestId() == "" {
		return false
	}
	scope, matched := s.takeResultWaiter(hostID, &result, message)
	if scope == nil {
		return matched
	}
	now := s.config.Now()
	if !now.Before(scope.Deadline) {
		s.observeQuery(operationScope(scope.HostID, scope.DeviceID), scope.RequestID, scope.Route, 1, observation.QueryExpire, observation.OutcomeLate, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStageDisposition("query_expire", string(observation.OutcomeLate))
		}
		return true
	}
	grant, err := s.store.AdmissionGrantFor(ctx, scope.HostID, scope.DeviceID)
	if err != nil || !grant.Active || !sameGrant(grant, scope.Grant) {
		return true
	}
	if reference := result.GetResultReference(); reference != nil {
		if err := s.issueReference(ctx, scope, grant, reference); err != nil {
			return true
		}
	}
	_ = s.publishReply(ctx, scope, &result, message.Deadline)
	return true
}

// Match and consume one waiter under the same lock. A mismatched result
// leaves the waiter available for its own reply.
func (s *Service) takeResultWaiter(hostID string, result *whalereinv1.HostResult, message ws.ServerMessage) (*waiter, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	key := waiterKey{hostID, result.GetDeviceId(), result.GetRequestId()}
	if key.DeviceID == "" {
		for candidate := range s.waiters {
			if candidate.HostID == hostID && candidate.RequestID == key.RequestID {
				if key.DeviceID != "" {
					return nil, false // Ambiguous across devices.
				}
				key = candidate
			}
		}
	}
	w := s.waiters[key]
	if w == nil || (result.GetChannelId() != "" && w.ChannelID != "" && result.GetChannelId() != w.ChannelID) {
		return nil, false
	}
	if (message.Correlation != "" || !message.Deadline.IsZero()) &&
		(message.Correlation != w.RequestID || message.Deadline.IsZero()) {
		return nil, true
	}
	delete(s.waiters, key)
	return w, true
}

// publishReply sends a terminal result to the Device's reply channel.
func (s *Service) publishReply(ctx context.Context, scope *waiter, reply *whalereinv1.HostResult, upstream time.Time) (err error) {
	started := time.Now()
	observedBytes := 0
	defer func() {
		outcome := admitOutcome(err)
		s.observeQuery(operationScope(scope.HostID, scope.DeviceID), scope.RequestID, scope.Route, 1, observation.QueryReply, outcome, observedBytes)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("query_reply", time.Since(started), string(outcome))
		}
	}()
	reply.HostId = scope.HostID
	reply.DeviceId = scope.DeviceID
	reply.RequestId = scope.RequestID
	reply.ChannelId = scope.ChannelID
	reply.RelayVersion = ws.RelayEpoch
	payload, err := proto.Marshal(reply)
	if err != nil {
		return err
	}
	deadline := effectiveDeadline(scope.Deadline, s.config.Now(), upstream)
	if deadline.IsZero() {
		return ErrExpired
	}
	err = s.publisher.PublishMessage(ctx, ws.ServerMessage{
		Channel:     ws.DeviceReplyChannel(scope.HostID, scope.DeviceID),
		Body:        payload,
		Correlation: scope.RequestID,
		Deadline:    deadline,
	})
	if err == nil {
		observedBytes = len(payload)
		if s.metrics != nil {
			s.metrics.ObserveAccessStageBytes("query_reply", int64(len(payload)))
		}
	}
	return err
}

func sameGrant(left, right store.AdmissionGrant) bool {
	return left.GrantGeneration == right.GrantGeneration &&
		left.RevocationGeneration == right.RevocationGeneration &&
		left.DeviceRevocationGeneration == right.DeviceRevocationGeneration &&
		left.EnrollmentGeneration == right.EnrollmentGeneration
}

// issueReference verifies that a ready result object is still bound to the
// waiter's original query scope, grant and enrollment, then durably marks it
// issued before any reply is published.
func (s *Service) issueReference(ctx context.Context, scope *waiter, grant store.AdmissionGrant, reference *whalereinv1.PayloadReference) error {
	objectID := reference.GetObjectId()
	switch reference.GetPurpose() {
	case whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE:
	default:
		return ErrObject
	}
	object, err := s.store.GetPayload(ctx, objectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrObject
		}
		return err
	}
	// The Host's whole-second expiry rounding can push a result object just
	// past the admitted deadline; the same tolerance accepted at reserve time
	// applies here so a staged result is still handed over.
	if object.State != store.PayloadReady || !object.ExpiresAt.After(s.config.Now()) ||
		object.ExpiresAt.After(scope.Deadline.Add(reserveExpiryRoundingMs*time.Millisecond)) {
		return ErrObject
	}
	if object.HostID != scope.HostID || object.DeviceID != scope.DeviceID ||
		object.ChannelID != scope.ChannelID || object.RequestID != scope.RequestID || object.AppSession != scope.DeviceSessionID {
		return ErrObject
	}
	switch object.Purpose {
	case whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT)],
		whalereinv1.PayloadPurpose_name[int32(whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_HISTORY_PAGE)]:
	default:
		return ErrObject
	}
	// The reply carries the caller-supplied reference, while issuance is
	// recorded against the stored object. Require the two to describe the same
	// purpose so a RESULT/HISTORY_PAGE swap cannot issue one object as another.
	if object.Purpose != whalereinv1.PayloadPurpose_name[int32(reference.GetPurpose())] {
		return ErrObject
	}
	if object.ConnectionRef == "" || object.ConnectionRef != scope.Conn.String() {
		return ErrObject
	}
	if object.EnrollmentGeneration == nil || *object.EnrollmentGeneration < 0 ||
		uint64(*object.EnrollmentGeneration) != scope.Grant.EnrollmentGeneration {
		return ErrObject
	}
	if object.GrantGeneration == nil || object.RevocationGeneration == nil ||
		object.DeviceRevocationGeneration == nil {
		return ErrObject
	}
	if uint64(*object.GrantGeneration) != scope.Grant.GrantGeneration ||
		uint64(*object.RevocationGeneration) != scope.Grant.RevocationGeneration ||
		uint64(*object.DeviceRevocationGeneration) != scope.Grant.DeviceRevocationGeneration {
		return ErrObject
	}
	issued, err := s.store.MarkPayloadIssued(ctx, store.PayloadIssueScope{
		ObjectID:                   object.ObjectID,
		HostID:                     scope.HostID,
		DeviceID:                   scope.DeviceID,
		AppSession:                 scope.DeviceSessionID,
		ChannelID:                  scope.ChannelID,
		RequestID:                  scope.RequestID,
		ConnectionRef:              scope.Conn.String(),
		Purpose:                    object.Purpose,
		GrantGeneration:            grant.GrantGeneration,
		RevocationGeneration:       grant.RevocationGeneration,
		DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
		EnrollmentGeneration:       grant.EnrollmentGeneration,
	}, s.config.Now())
	if err != nil {
		return err
	}
	if !issued {
		return ErrObject
	}
	return nil
}

// AuthorizeObjectReserve checks that a query-scoped ciphertext reservation
// still matches one live waiter. relay calls it before reserving bytes.
func (s *Service) AuthorizeObjectReserve(ctx context.Context, hostID, deviceID, channelID, requestID, connectionRef string, enrollment uint64, expiresAtUnixMs int64) (string, error) {
	if requestID == "" {
		return "", ErrNoWaiter
	}
	s.mu.Lock()
	scope := s.waiters[waiterKey{hostID, deviceID, requestID}]
	s.mu.Unlock()
	if scope == nil {
		return "", ErrNoWaiter
	}
	if !s.config.Now().Before(scope.Deadline) {
		return "", ErrExpired
	}
	if scope.ChannelID != channelID {
		return "", ErrScope
	}
	if connectionRef != scope.Conn.String() || enrollment != scope.Grant.EnrollmentGeneration {
		return "", ErrScope
	}
	// The object may not outlive the original admitted deadline.
	// The Host derives the object expiry from whole-second message-expiry
	// arithmetic, so it can overshoot the admitted deadline by under a second.
	// That rounding is not a scope violation; a larger overshoot still is.
	if expiresAtUnixMs <= 0 || expiresAtUnixMs > scope.Deadline.UnixMilli()+reserveExpiryRoundingMs {
		return "", ErrExpired
	}
	grant, err := s.store.AdmissionGrantFor(ctx, hostID, deviceID)
	if err != nil || !grant.Active || !sameGrant(grant, scope.Grant) {
		return "", ErrGrant
	}
	return scope.DeviceSessionID, nil
}

// CancelConnection drops every waiter owned by one transport connection.
func (s *Service) CancelConnection(ref store.ConnectionRef) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for key, waiter := range s.waiters {
		if waiter.Conn == ref {
			delete(s.waiters, key)
		}
	}
}

// CancelAll drops every waiter. It is called when Access loses its WebSocket
// session and when the process restarts; safe reads retry.
func (s *Service) CancelAll() {
	s.mu.Lock()
	defer s.mu.Unlock()
	clear(s.waiters)
}

// Sweep removes waiters whose deadline has passed and returns the count.
func (s *Service) Sweep() int {
	now := s.config.Now()
	s.mu.Lock()
	defer s.mu.Unlock()
	removed := 0
	for key, waiter := range s.waiters {
		if !now.Before(waiter.Deadline) {
			delete(s.waiters, key)
			s.observeQuery(operationScope(waiter.HostID, waiter.DeviceID), waiter.RequestID, waiter.Route, 1, observation.QueryExpire, observation.OutcomeExpired, 0)
			removed++
		}
	}
	if removed > 0 && s.metrics != nil {
		s.metrics.ObserveAccessStageDisposition("query_expire", string(observation.OutcomeExpired))
	}
	return removed
}

// effectiveDeadline returns the earlier of the waiter deadline and any
// positive upstream deadline, or zero if the deadline has already passed.
func effectiveDeadline(deadline, now, upstream time.Time) time.Time {
	effective := deadline
	if !upstream.IsZero() && upstream.Before(effective) {
		effective = upstream
	}
	if !effective.After(now) {
		return time.Time{}
	}
	return effective
}

// operationScope binds a request token to the authenticated host/device pair
// so the same client-generated request id on two devices stays distinct.
func operationScope(hostID, deviceID string) string {
	return observation.Scope(hostID, deviceID)
}
