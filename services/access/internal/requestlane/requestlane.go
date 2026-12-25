// Package requestlane serves the durable command lane over the WebSocket
// transport: submission, authoritative read and client-lease heartbeat. It
// authorizes with the authenticated publisher carried on each message and
// publishes its replies on the server-only receipt/state/heartbeat-ack lanes.
package requestlane

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

const (
	maxResourceIdentifierBytes = identifier.MaxOpaqueIDBytes
	maxChannelIdentifierBytes  = identifier.MaxChannelIDBytes
	maxTraceIdentifierBytes    = 64
)

// Reply status codes carried by the frame error code on the server-only state
// and heartbeat-ack lanes. Zero means success; 503 is retryable, every other
// non-zero code is terminal for the addressed request.
const (
	ReplyOK          uint32 = 0
	ReplyNotFound    uint32 = 404
	ReplyForbidden   uint32 = 403
	ReplyConflict    uint32 = 409
	ReplyUnavailable uint32 = 503
)

// Auth authorizes one device session against one host.
type Auth interface {
	AuthorizeHost(ctx context.Context, identity auth.Identity, hostID string) error
}

// Requests is the transport-neutral durable request service.
type Requests interface {
	SubmitReceipt(ctx context.Context, input requests.SubmitInput) (*whalereinv1.RequestReceipt, error)
	ReleaseState(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (*whalereinv1.RequestState, error)
	HostForRequest(ctx context.Context, deviceID, requestID string) (string, error)
	RenewLease(ctx context.Context, deviceID, sessionID, requestID string) error
}

// QuotaChecker reports whether a device's workspace is relay-blocked. An error
// is treated as not blocked: quota is cost protection, never authorization.
type QuotaChecker interface {
	RelayBlock(ctx context.Context, deviceID, hostID string) (time.Time, bool, error)
}

// Publisher writes the authoritative replies on the server-only lanes.
type Publisher interface {
	PublishRequestReceipt(ctx context.Context, hostID, deviceID string, receipt *whalereinv1.RequestReceipt) error
	PublishRequestReceiptError(ctx context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error
	PublishRequestState(ctx context.Context, hostID, deviceID string, state *whalereinv1.RequestState) error
	PublishRequestStateError(ctx context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error
	PublishHeartbeatAck(ctx context.Context, hostID, deviceID, requestID string) error
	PublishHeartbeatAckStatus(ctx context.Context, hostID, deviceID, requestID string, errorCode uint32, hint ws.ReplyHint) error
}

// Dependencies are the request lane's collaborators.
type Dependencies struct {
	Auth         Auth
	Requests     Requests
	Quota        QuotaChecker
	Publisher    Publisher
	MaxBodyBytes int64
	Logger       *slog.Logger
	// Now is the clock used to turn a quota reset time into a retry hint.
	// Nil means time.Now.
	Now func() time.Time
}

// Service serves the durable request lane calls.
type Service struct {
	deps Dependencies
}

// New builds the lane service.
func New(deps Dependencies) (*Service, error) {
	if deps.Auth == nil || deps.Requests == nil || deps.Publisher == nil {
		return nil, errors.New("requestlane: auth, requests and publisher are required")
	}
	return &Service{deps: deps}, nil
}

// Submit admits one durable command and replies with the receipt.
func (s *Service) Submit(ctx context.Context, message ws.ServerMessage) {
	parsed, publisher, ok := s.admit(message, ws.VerbCommand)
	if !ok {
		return
	}
	// The body may be refused before it can be decoded. The transport
	// correlation carries the submission's request identity for command
	// frames, so it is the only addressable identity for a denial; using it
	// keeps the documented "a denial returns status=rejected" contract instead
	// of dropping the frame and leaving the Device to time out.
	requestID := message.Correlation
	if body := message.Body; s.deps.MaxBodyBytes > 0 && int64(len(body)) > s.deps.MaxBodyBytes {
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_payload_too_large)
		return
	}
	var request whalereinv1.HostRequest
	if err := proto.Unmarshal(message.Body, &request); err != nil {
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_invalid_argument)
		return
	}
	requestID = request.GetRequestId()
	if !validResourceID(requestID) {
		// The body decoded but cannot name a valid request identity. The
		// transport correlation still carries the submission's identity (the
		// same address the pre-decode refusals use), so answer the refusal
		// there instead of silently dropping it and leaving the Device to time
		// out. Nothing addressable still drops.
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, message.Correlation, whalereinv1.ErrorCode_invalid_argument)
		return
	}
	if (request.GetCommandId() != "" && !validResourceID(request.GetCommandId())) ||
		!validWireIdentifier(request.GetChannelId(), maxChannelIdentifierBytes) ||
		!validWireIdentifier(request.GetTraceId(), maxTraceIdentifierBytes) ||
		request.GetKind() != whalereinv1.RequestKind_REQUEST_KIND_COMMAND {
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_invalid_argument)
		return
	}
	if request.GetHostId() != "" && request.GetHostId() != parsed.HostID {
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_forbidden)
		return
	}
	if request.GetDeviceId() != "" && request.GetDeviceId() != publisher.DeviceID {
		s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_forbidden)
		return
	}
	request.HostId = parsed.HostID
	request.DeviceId = publisher.DeviceID

	identity := auth.Identity{DeviceID: publisher.DeviceID, SessionID: publisher.SessionID}
	if err := s.deps.Auth.AuthorizeHost(ctx, identity, parsed.HostID); err != nil {
		s.rejectSubmit(ctx, parsed.HostID, parsed.DeviceID, requestID, authorizationErrorCode(err))
		return
	}
	if hint, blocked := s.blocked(ctx, publisher.DeviceID, parsed.HostID); blocked {
		// A quota block rejects this submission but never the Device's
		// authority, so it answers with the retryable receipt status instead
		// of a rejected receipt (which Core maps to a terminal forbidden).
		s.publishReceiptError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyUnavailable, hint)
		return
	}
	receipt, err := s.deps.Requests.SubmitReceipt(ctx, requests.SubmitInput{
		DeviceID:  publisher.DeviceID,
		SessionID: publisher.SessionID,
		HostID:    parsed.HostID,
		Request:   &request,
	})
	if err != nil {
		// Stable outcomes keep their documented receipt status, while input
		// denials are terminal rejected receipts. A protocol-version mismatch
		// and an over-budget forwarded envelope can never succeed on retry;
		// answering 503 would present them as retryable unavailable service
		// failures. Everything else is an infrastructure failure that must
		// stay retryable instead of collapsing into a terminal rejected
		// receipt that Core maps to Forbidden.
		switch {
		case errors.Is(err, requests.ErrUnavailable):
			s.publishReceiptError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyUnavailable, ws.ReplyHint{})
		case errors.Is(err, requests.ErrNotFound):
			s.publishReceiptError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyNotFound, ws.ReplyHint{})
		case errors.Is(err, requests.ErrExpired), errors.Is(err, requests.ErrConflict),
			errors.Is(err, requests.ErrDigestMismatch):
			// A conflicting command identity or payload digest is a stable
			// 409, not a retryable infrastructure failure: the caller must
			// refresh state and submit a new command, never repeat this one.
			s.publishReceiptError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyConflict, ws.ReplyHint{})
		case errors.Is(err, requests.ErrInvalidRequest):
			s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_invalid_argument)
		case errors.Is(err, requests.ErrProtocolVersion):
			s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_protocol_version_incompatible)
		case errors.Is(err, requests.ErrRequestTooLarge):
			s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_payload_too_large)
		case errors.Is(err, requests.ErrForbidden):
			// A stable authority denial is a terminal request refusal.
			s.rejectReceipt(ctx, parsed.HostID, parsed.DeviceID, requestID, whalereinv1.ErrorCode_forbidden)
		default:
			s.publishReceiptError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyUnavailable, ws.ReplyHint{})
		}
		return
	}
	if receipt.GetRequestId() != requestID {
		// The command id was deduplicated against an earlier request identity.
		// A receipt is bound to its request identity, so the earlier receipt
		// cannot answer this submission. Reject this identity explicitly; the
		// caller recovers the durable outcome by command id (same-channel
		// retries with the same request id still return the original receipt).
		rejection := &whalereinv1.RequestReceipt{
			RequestId:       requestID,
			CommandId:       receipt.GetCommandId(),
			Status:          whalereinv1.OnlineStatus_rejected,
			ExpiresAtUnixMs: receipt.GetExpiresAtUnixMs(),
		}
		if err := s.deps.Publisher.PublishRequestReceipt(ctx, parsed.HostID, publisher.DeviceID, rejection); err != nil {
			s.logf("request lane duplicate rejection publish failed", err)
		}
		return
	}
	if err := s.deps.Publisher.PublishRequestReceipt(ctx, parsed.HostID, publisher.DeviceID, receipt); err != nil {
		s.logf("request lane receipt publish failed", err)
	}
}

// State returns the authoritative request state for one request id carried as
// the frame correlation.
func (s *Service) State(ctx context.Context, message ws.ServerMessage) {
	parsed, publisher, ok := s.admit(message, ws.VerbRead)
	if !ok {
		return
	}
	requestID := message.Correlation
	if !validResourceID(requestID) {
		return
	}
	identity := auth.Identity{DeviceID: publisher.DeviceID, SessionID: publisher.SessionID}
	if err := s.deps.Auth.AuthorizeHost(ctx, identity, parsed.HostID); err != nil {
		s.publishStateError(ctx, parsed.HostID, publisher.DeviceID, requestID, authorizationErrorCode(err), ws.ReplyHint{})
		return
	}
	hostID, err := s.deps.Requests.HostForRequest(ctx, publisher.DeviceID, requestID)
	if err != nil {
		// Unknown and foreign requests share one generic status so the lane
		// never discloses whether another device's request exists; every other
		// failure is retryable infrastructure.
		code := requestErrorCode(err)
		if errors.Is(err, requests.ErrNotFound) {
			code = ReplyNotFound
		}
		s.publishStateError(ctx, parsed.HostID, publisher.DeviceID, requestID, code, ws.ReplyHint{})
		return
	}
	if hostID != parsed.HostID {
		s.publishStateError(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyNotFound, ws.ReplyHint{})
		return
	}
	if hint, blocked := s.blocked(ctx, publisher.DeviceID, hostID); blocked {
		s.publishStateError(ctx, hostID, publisher.DeviceID, requestID, ReplyUnavailable, hint)
		return
	}
	state, err := s.deps.Requests.ReleaseState(ctx, publisher.DeviceID, publisher.SessionID, requestID, s.deps.MaxBodyBytes)
	if err != nil {
		s.publishStateError(ctx, hostID, publisher.DeviceID, requestID, requestErrorCode(err), ws.ReplyHint{})
		return
	}
	if err := s.deps.Publisher.PublishRequestState(ctx, hostID, publisher.DeviceID, state); err != nil {
		s.logf("request lane state publish failed", err)
	}
}

// Renew renews the client lease for one live request.
func (s *Service) Renew(ctx context.Context, message ws.ServerMessage) {
	parsed, publisher, ok := s.admit(message, ws.VerbHeartbeat)
	if !ok {
		return
	}
	requestID := message.Correlation
	if !validResourceID(requestID) {
		return
	}
	hostID, err := s.deps.Requests.HostForRequest(ctx, publisher.DeviceID, requestID)
	if err != nil {
		code := requestErrorCode(err)
		if errors.Is(err, requests.ErrNotFound) {
			code = ReplyNotFound
		}
		s.publishHeartbeatStatus(ctx, parsed.HostID, publisher.DeviceID, requestID, code)
		return
	}
	if hostID != parsed.HostID {
		s.publishHeartbeatStatus(ctx, parsed.HostID, publisher.DeviceID, requestID, ReplyNotFound)
		return
	}
	identity := auth.Identity{DeviceID: publisher.DeviceID, SessionID: publisher.SessionID}
	if err := s.deps.Auth.AuthorizeHost(ctx, identity, hostID); err != nil {
		s.publishHeartbeatStatus(ctx, hostID, publisher.DeviceID, requestID, authorizationErrorCode(err))
		return
	}
	// Lost authority wins over a quota block, so a revoked Device sees 403 and
	// no quota detail.
	if hint, blocked := s.blocked(ctx, publisher.DeviceID, hostID); blocked {
		s.publishHeartbeatStatusHint(ctx, hostID, publisher.DeviceID, requestID, ReplyUnavailable, hint)
		return
	}
	if err := s.deps.Requests.RenewLease(ctx, publisher.DeviceID, publisher.SessionID, requestID); err != nil {
		s.publishHeartbeatStatus(ctx, hostID, publisher.DeviceID, requestID, requestErrorCode(err))
		return
	}
	if err := s.deps.Publisher.PublishHeartbeatAck(ctx, hostID, publisher.DeviceID, requestID); err != nil {
		s.logf("request lane heartbeat ack publish failed", err)
	}
}

func (s *Service) publishStateError(ctx context.Context, hostID, deviceID, requestID string, code uint32, hint ws.ReplyHint) {
	if err := s.deps.Publisher.PublishRequestStateError(ctx, hostID, deviceID, requestID, code, hint); err != nil {
		s.logf("request lane state error publish failed", err)
	}
}

func (s *Service) rejectSubmit(ctx context.Context, hostID, deviceID, requestID string, code uint32) {
	if code == ReplyUnavailable {
		s.publishReceiptError(ctx, hostID, deviceID, requestID, code, ws.ReplyHint{})
		return
	}
	errorCode := whalereinv1.ErrorCode_forbidden
	if code == ReplyConflict {
		errorCode = whalereinv1.ErrorCode_conflict
	} else if code == ReplyNotFound {
		errorCode = whalereinv1.ErrorCode_not_found
	}
	s.rejectReceipt(ctx, hostID, deviceID, requestID, errorCode)
}

func (s *Service) publishReceiptError(ctx context.Context, hostID, deviceID, requestID string, code uint32, hint ws.ReplyHint) {
	if !validResourceID(requestID) {
		return
	}
	if err := s.deps.Publisher.PublishRequestReceiptError(ctx, hostID, deviceID, requestID, code, hint); err != nil {
		s.logf("request lane receipt status publish failed", err)
	}
}

func (s *Service) publishHeartbeatStatus(ctx context.Context, hostID, deviceID, requestID string, code uint32) {
	s.publishHeartbeatStatusHint(ctx, hostID, deviceID, requestID, code, ws.ReplyHint{})
}

func (s *Service) publishHeartbeatStatusHint(ctx context.Context, hostID, deviceID, requestID string, code uint32, hint ws.ReplyHint) {
	if err := s.deps.Publisher.PublishHeartbeatAckStatus(ctx, hostID, deviceID, requestID, code, hint); err != nil {
		s.logf("request lane heartbeat status publish failed", err)
	}
}

// requestErrorCode maps a durable request-service failure to a reply status.
// Only infrastructure failures are retryable; everything the store reports as
// a stable request outcome is terminal for that request.
func requestErrorCode(err error) uint32 {
	switch {
	case errors.Is(err, requests.ErrNotFound):
		return ReplyNotFound
	case errors.Is(err, requests.ErrForbidden):
		return ReplyForbidden
	case errors.Is(err, requests.ErrConflict), errors.Is(err, requests.ErrExpired):
		return ReplyConflict
	default:
		return ReplyUnavailable
	}
}

func authorizationErrorCode(err error) uint32 {
	var denial *auth.AuthorityDenial
	if errors.As(err, &denial) {
		if denial.StatusCode == 503 {
			return ReplyUnavailable
		}
		return ReplyForbidden
	}
	if errors.Is(err, auth.ErrUnavailable) {
		return ReplyUnavailable
	}
	return ReplyForbidden
}

// admit verifies that the message arrived on the expected device channel from
// an authenticated device publisher and that the channel segments match it.
func (s *Service) admit(message ws.ServerMessage, verb string) (ws.ParsedChannel, ws.Publisher, bool) {
	parsed, err := ws.ParseChannel(message.Channel)
	if err != nil || parsed.Kind != ws.ChannelDevice || parsed.Verb != verb || parsed.DeviceID == "" {
		return ws.ParsedChannel{}, ws.Publisher{}, false
	}
	publisher := message.Publisher
	if publisher.Kind != ws.KindDevice || publisher.DeviceID == "" || publisher.DeviceID != parsed.DeviceID {
		return ws.ParsedChannel{}, ws.Publisher{}, false
	}
	if publisher.HostID != "" && publisher.HostID != parsed.HostID {
		return ws.ParsedChannel{}, ws.Publisher{}, false
	}
	return parsed, publisher, true
}

// blocked applies the relay quota check with the same fail-open rule as HTTP:
// a local read error is not an authorization denial.
//
// A block is cost protection, not a credential or grant decision, so the lanes
// report it as retryable infrastructure (ReplyUnavailable, 503) with
// reason=quota_exhausted and the meter reset as the retry hint. This mirrors
// the HTTP lane, where an exhausted workspace answers 429 quota_exhausted and
// keeps its pairing, while only lost authority answers 403. Reusing
// ReplyForbidden here would make a quota-blocked read or heartbeat look like a
// revoked Device to Core.
func (s *Service) blocked(ctx context.Context, deviceID, hostID string) (ws.ReplyHint, bool) {
	if s.deps.Quota == nil {
		return ws.ReplyHint{}, false
	}
	resetAt, blocked, err := s.deps.Quota.RelayBlock(ctx, deviceID, hostID)
	if err != nil {
		s.logf("request lane quota check failed", err)
		return ws.ReplyHint{}, false
	}
	if !blocked {
		return ws.ReplyHint{}, false
	}
	return ws.ReplyHint{
		Reason:       uint32(whalereinv1.ErrorCode_quota_exhausted),
		RetryAfterMs: s.retryAfterMs(resetAt),
	}, true
}

// retryAfterMs converts the quota meter reset into the retry hint. An unknown
// or already elapsed reset is zero (no hint); an oversized delta is clamped.
func (s *Service) retryAfterMs(resetAt time.Time) uint32 {
	if resetAt.IsZero() {
		return 0
	}
	now := time.Now
	if s.deps.Now != nil {
		now = s.deps.Now
	}
	delta := resetAt.Sub(now()).Milliseconds()
	switch {
	case delta <= 0:
		return 0
	case delta > math.MaxUint32:
		return math.MaxUint32
	default:
		return uint32(delta)
	}
}

// rejectReceipt publishes a typed rejected receipt when the request id is
// valid, so the client gets a deterministic answer instead of a timeout. A
// malformed id has no addressable reply and is dropped.
func (s *Service) rejectReceipt(ctx context.Context, hostID, deviceID, requestID string, errorCode whalereinv1.ErrorCode) {
	if !validResourceID(requestID) {
		return
	}
	receipt := &whalereinv1.RequestReceipt{
		RequestId: requestID,
		Status:    whalereinv1.OnlineStatus_rejected,
		ErrorCode: errorCode,
	}
	if err := s.deps.Publisher.PublishRequestReceipt(ctx, hostID, deviceID, receipt); err != nil {
		s.logf("request lane rejection publish failed", err)
	}
}

func (s *Service) logf(message string, err error) {
	if s.deps.Logger == nil || err == nil {
		return
	}
	s.deps.Logger.Warn(fmt.Sprintf("%s: %v", message, err))
}

// validResourceID enforces the shared opaque identifier contract: non-empty
// printable ASCII without the canonical "|" separator, bounded to 128 bytes.
// Request and command IDs travel in message bodies and frame correlation
// fields, never as channel segments, so channel punctuation ("/", "#", "+",
// "*") remains valid here.
func validResourceID(value string) bool {
	return identifier.ValidOpaqueID(value, maxResourceIdentifierBytes)
}

// validWireIdentifier applies the same shared opaque alphabet to optional
// request fields (channel_id, trace_id) where an absent value is allowed.
func validWireIdentifier(value string, maxBytes int) bool {
	return identifier.ValidOpaqueField(value, maxBytes)
}
