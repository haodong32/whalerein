package requests

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Get returns the status copy for a request owned by the authenticated device.
func (s *Service) Get(ctx context.Context, deviceID, requestID string) (store.Request, error) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	req, err := s.store.GetRequest(ctx, requestID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return store.Request{}, ErrNotFound
		}
		return store.Request{}, fmt.Errorf("get request: %w", err)
	}
	if req.DeviceID != deviceID {
		return store.Request{}, ErrNotFound
	}
	if !terminalStatus(req.Status) && s.sessions != nil {
		ended, err := s.sessions.SessionCancellationReason(ctx, req.RequestID)
		if err != nil {
			return store.Request{}, err
		}
		if ended {
			req.Status = whalereinv1.OnlineStatus_unknown
			return req, nil
		}
	}
	if !terminalStatus(req.Status) && !s.now().Before(req.ExpiresAt) {
		// A request that never reached a terminal state is expired, not still
		// host_accepted. Returning the row would make the CLI poll a status
		// that can never change.
		s.observeCommand(commandScope(req.HostID, req.DeviceID), req.RequestID, forwardAttemptNumber(req.ForwardAttempts), observation.CommandTerminal, observation.OutcomeExpired, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStageDisposition("command_terminal", string(observation.OutcomeExpired))
		}
		return req, ErrExpired
	}
	if req.ResultReference != nil && s.readableResultReference(ctx, req) == nil {
		req.ResultReference = nil
	}
	if terminalStatus(req.Status) {
		outcome := commandTerminalOutcome(req.Status)
		s.observeCommand(commandScope(req.HostID, req.DeviceID), req.RequestID, forwardAttemptNumber(req.ForwardAttempts), observation.CommandTerminal, outcome, len(req.ResultBody))
		if s.metrics != nil {
			s.metrics.ObserveAccessStageDisposition("command_terminal", string(outcome))
		}
	}
	return req, nil
}

// Release authorizes one ciphertext read in a single durable decision and
// applies the per-kind release policy. QUERY ciphertext fails closed with
// ErrReleaseFenced; COMMAND and Access-authored rows keep their metadata-only
// recovery semantics while their body is withheld.
func (s *Service) Release(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (store.Request, error) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	outcome, err := s.store.ReleaseRequest(ctx, store.ReleaseScope{
		DeviceID:           deviceID,
		SessionID:          sessionID,
		RequestID:          requestID,
		DeliveryLimitBytes: deliveryLimitBytes,
	})
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return store.Request{}, ErrNotFound
		}
		return store.Request{}, fmt.Errorf("release request: %w", err)
	}
	req := outcome.Request
	if !outcome.SessionValid {
		return store.Request{}, ErrForbidden
	}
	if !terminalStatus(req.Status) && !s.now().Before(req.ExpiresAt) {
		return req, ErrExpired
	}
	allowed := outcome.StampPresent && outcome.GrantActive && outcome.StampCurrent &&
		!outcome.BodiesCleared && outcome.WithinResultBound && outcome.WithinDelivery
	fencedKind := req.Kind == whalereinv1.RequestKind_REQUEST_KIND_QUERY ||
		req.Kind == whalereinv1.RequestKind_REQUEST_KIND_COMMAND
	if fencedKind && !allowed {
		s.metrics.ReleaseDenied()
		s.logger.Warn("ciphertext release fenced",
			"host", s.masker.Host(req.HostID), "device", s.masker.Device(req.DeviceID),
			"request", s.masker.Request(req.RequestID), "kind", req.Kind,
			"stamp_present", outcome.StampPresent, "grant_active", outcome.GrantActive,
			"stamp_current", outcome.StampCurrent, "bodies_cleared", outcome.BodiesCleared,
			"within_bound", outcome.WithinResultBound, "within_delivery", outcome.WithinDelivery,
			"bytes", len(req.ResultBody))
	}
	switch req.Kind {
	case whalereinv1.RequestKind_REQUEST_KIND_QUERY:
		// Attachment pulls are queries too: an unfenced query never releases
		// ciphertext, including after a later re-grant. A query without its
		// stamp fails closed even when no body was stored yet.
		if !allowed {
			return store.Request{}, ErrReleaseFenced
		}
	case whalereinv1.RequestKind_REQUEST_KIND_COMMAND:
		if !allowed {
			req.ResultBody = nil
			req.ResultReference = nil
		}
	}
	// The stored reference is returned only while its exact object is
	// readable. Metadata alone never advertises unavailable ciphertext.
	if len(req.ResultReference) > 0 {
		if s.readableResultReference(ctx, req) == nil {
			req.ResultReference = nil
		}
	}
	return req, nil
}

// resultIngestLimit bounds an incoming result by the stored request stamp, the
// retained ciphertext cap and the current HTTP delivery budget. A legacy row
// without a stamp falls back to the current Access limits; it can never widen
// beyond them.
func firstNonEmptyString(values ...string) string {
	for _, value := range values {
		if value != "" {
			return value
		}
	}
	return ""
}

func (s *Service) resultIngestLimit(row store.Request) int64 {
	limit := s.resultLimitBase()
	if row.Stamp != nil && row.Stamp.ResultLimitBytes < limit {
		limit = row.Stamp.ResultLimitBytes
	}
	if limit < 0 {
		return 0
	}
	return limit
}

// HandleHostResult validates a host result against the channel host and updates
// only the matching request row using the allowed conditional transitions.

func (s *Service) HandleHostResult(ctx context.Context, channelHost string, result *whalereinv1.HostResult) error {
	started := time.Now()
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	if result == nil || channelHost == "" || result.GetRequestId() == "" {
		return ErrInvalidResult
	}
	if result.GetProtocolVersion() != s.cfg.ProtocolVersion {
		return fmt.Errorf("%w: unsupported application protocol", ErrProtocolVersion)
	}
	if result.GetHostId() != "" && result.GetHostId() != channelHost {
		return fmt.Errorf("%w: host id differs from channel", ErrResultMismatch)
	}
	row, err := s.store.GetRequest(ctx, result.GetRequestId())
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			// Pairing COMMIT evidence is stored separately from command rows;
			// its Host acknowledgement lands in the evidence outbox.
			return s.handlePairingEvidenceResult(ctx, channelHost, result)
		}
		return fmt.Errorf("get request for result: %w", err)
	}
	if row.HostID != channelHost {
		return fmt.Errorf("%w: request belongs to another host", ErrResultMismatch)
	}
	if result.GetDeviceId() != "" && result.GetDeviceId() != row.DeviceID {
		return fmt.Errorf("%w: device id differs", ErrResultMismatch)
	}
	if result.GetCommandId() != "" && result.GetCommandId() != row.CommandID {
		return fmt.Errorf("%w: command id differs", ErrResultMismatch)
	}
	if len(result.GetPayloadDigest()) > 0 && !bytes.Equal(result.GetPayloadDigest(), row.PayloadDigest) {
		return fmt.Errorf("%w: payload digest differs", ErrResultMismatch)
	}
	// A non-empty result channel must match the channel recorded at submission.
	// An empty channel is allowed for control replies without a channel; it is never
	// used to replace a different recorded channel.
	if result.GetChannelId() != "" && row.ChannelID != "" && result.GetChannelId() != row.ChannelID {
		return fmt.Errorf("%w: channel id differs", ErrResultMismatch)
	}
	if !store.ValidStatus(result.GetStatus()) || result.GetStatus() == whalereinv1.OnlineStatus_online_status_unspecified ||
		result.GetStatus() == whalereinv1.OnlineStatus_received {
		return fmt.Errorf("%w: status %s", ErrInvalidResult, whalereinv1.OnlineStatus_name[int32(result.GetStatus())])
	}
	if result.GetRelayVersion() != RelayEpoch {
		return fmt.Errorf("%w: unsupported relay epoch", ErrProtocolVersion)
	}
	// A Host reports a channel failure when a retried durable command reaches a
	// replacement Host connection before the Device channel has been reinstalled,
	// or when the channel is replaced while a response is opened or sealed.
	// Either reply says nothing about an earlier attempt that may already have
	// executed the command, so it must never become a terminal negative
	// outcome. Keep a non-terminal row in its bounded retry lifecycle; an
	// unpublished row exhausts to unknown, while a published row stays
	// received. A row already recorded as unknown also stays unknown: the
	// channel failure is not journal proof, and only a later authenticated
	// succeeded or failed result may settle it.
	if row.Kind == whalereinv1.RequestKind_REQUEST_KIND_COMMAND && hostChannelFailure(result) {
		if !terminalStatus(row.Status) {
			if markErr := s.store.MarkPublishFailure(ctx, row.RequestID, s.now(), s.cfg.RetryInterval, s.cfg.MaxAttempts); markErr != nil {
				return fmt.Errorf("defer command channel failure: %w", markErr)
			}
			s.logger.Info("host command channel failure deferred",
				"host", s.masker.Host(channelHost), "device", s.masker.Device(row.DeviceID),
				"request", s.masker.Request(row.RequestID), "trace_id", row.TraceID,
				"code", result.GetErrorCode().String())
		}
		return nil
	}
	// A result carries exactly one representation when a body exists. A
	// packet-sized terminal result may carry neither when the bulk body could
	// not be admitted.
	hasBody := len(result.GetResultBody()) > 0
	hasReference := result.GetResultReference() != nil
	if hasBody && hasReference {
		return fmt.Errorf("%w: result carries both representations", ErrInvalidResult)
	}
	// The request's admitted result bound applies to both representations. A
	// reference carries the same complete ciphertext as an inline body, so an
	// over-bound reference must not be stored or advertised even though its
	// carrier is small. Refusing the representation never changes the
	// authoritative outcome, error code or command identity.
	resultLimit := s.resultIngestLimit(row)
	var referenceBytes []byte
	if hasReference {
		reference := result.GetResultReference()
		if err := s.validateReference(reference, whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT, nil, 0); err != nil {
			return fmt.Errorf("%w: %v", ErrInvalidResult, err)
		}
		encoded, err := proto.Marshal(reference)
		if err != nil {
			return fmt.Errorf("%w: encode result reference", ErrInvalidResult)
		}
		if resultLimit <= 0 || reference.GetCiphertextBytes() > uint64(resultLimit) {
			s.metrics.ResultRejected()
			s.logger.Warn("host result reference refused; outcome retained",
				"host", s.masker.Host(channelHost), "device", s.masker.Device(row.DeviceID),
				"request", s.masker.Request(row.RequestID), "kind", row.Kind,
				"bytes", reference.GetCiphertextBytes(), "limit", resultLimit, "trace_id", row.TraceID)
		} else {
			referenceBytes = encoded
		}
	}
	if len(referenceBytes) > 0 {
		reference := result.GetResultReference()
		// Persist the reference opaquely even when its object is currently
		// unreadable. The terminal outcome must not be lost to storage
		// availability; GET and notices return the reference only while it is
		// actually readable.
		if err := s.checkReference(ctx, reference, store.PayloadCheckScope{
			HostID:     row.HostID,
			DeviceID:   row.DeviceID,
			AppSession: row.DeviceSessionID,
			ChannelID:  firstNonEmptyString(result.GetChannelId(), row.ChannelID),
			RequestID:  row.RequestID,
			Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		}); err != nil {
			s.metrics.ResultRejected()
			s.logger.Warn("host result reference is not readable; keeping outcome",
				"host", s.masker.Host(channelHost), "device", s.masker.Device(row.DeviceID),
				"request", s.masker.Request(row.RequestID), "trace_id", row.TraceID)
		}
	}
	// A Host reports a duplicate command whose journal row is still Admitted
	// as an explicit host_accepted (in-progress) result. The first execution
	// may still be in flight, and an immediate publish retry can deliver the
	// same request to the reconnected Host after the original ACK was lost.
	// Recording a transport outcome here would make Core stop waiting; keep
	// the row in its bounded retry lifecycle instead so a later duplicate can
	// recover the confirmed journal result. A journal Unknown answer is outer
	// unknown and is persisted as a terminal uncertain outcome by the normal
	// path below. If the retry budget is exhausted without a confirmation,
	// MarkPublishFailure still records unknown for an unpublished row;
	// already-published rows stay received.
	if !terminalStatus(row.Status) &&
		row.Kind == whalereinv1.RequestKind_REQUEST_KIND_COMMAND &&
		result.GetStatus() == whalereinv1.OnlineStatus_host_accepted {
		if markErr := s.store.MarkPublishFailure(ctx, row.RequestID, s.now(), s.cfg.RetryInterval, s.cfg.MaxAttempts); markErr != nil {
			return fmt.Errorf("defer uncertain duplicate result: %w", markErr)
		}
		s.logger.Info("host command in-progress duplicate result deferred",
			"host", s.masker.Host(channelHost), "device", s.masker.Device(row.DeviceID),
			"request", s.masker.Request(row.RequestID), "trace_id", row.TraceID)
		return nil
	}
	resultBody := append([]byte(nil), result.GetResultBody()...)
	if int64(len(resultBody)) > resultLimit {
		// Refusal of the bulk body never changes the authoritative outcome,
		// error code or command identity. It becomes a packet-sized terminal
		// result with scoped recovery guidance.
		s.metrics.ResultRejected()
		s.logger.Warn("host result body refused; outcome retained",
			"host", s.masker.Host(channelHost), "device", s.masker.Device(row.DeviceID),
			"request", s.masker.Request(row.RequestID), "kind", row.Kind,
			"bytes", len(resultBody), "limit", resultLimit, "trace_id", row.TraceID)
		resultBody = nil
	}
	applied, err := s.store.ApplyHostResult(ctx, store.HostResultUpdate{
		RequestID:       row.RequestID,
		HostID:          channelHost,
		DeviceID:        row.DeviceID,
		Status:          result.GetStatus(),
		ResultBody:      resultBody,
		ResultReference: referenceBytes,
		ErrorCode:       result.GetErrorCode(),
		ErrorMessage:    result.GetErrorMessage(),
		ChannelID:       result.GetChannelId(),
		At:              s.now(),
	})
	if err != nil {
		return fmt.Errorf("apply host result: %w", err)
	}
	attempt := forwardAttemptNumber(row.ForwardAttempts)
	if applied {
		s.observeCommand(commandScope(row.HostID, row.DeviceID), row.RequestID, attempt, observation.CommandReceipt, observation.OutcomeOK, len(resultBody)+len(referenceBytes))
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("command_receipt", time.Since(started), string(observation.OutcomeOK))
		}
		s.metrics.ObserveHostResult(result.GetStatus(), result.GetErrorCode())
		s.logger.Info("host result stored",
			"host", s.masker.Host(channelHost),
			"request", s.masker.Request(row.RequestID),
			"status", store.StatusName(result.GetStatus()),
			"trace_id", row.TraceID, "kind", row.Kind, "code", result.GetErrorCode().String(), "layer", "host", "duration_ms", s.now().Sub(row.CreatedAt).Milliseconds())
	} else {
		// A result for an already terminal or expired row is evidence of a late
		// delivery, not a state transition. It cannot turn an observed timeout
		// into success.
		s.observeCommand(commandScope(row.HostID, row.DeviceID), row.RequestID, attempt, observation.CommandReceipt, observation.OutcomeLate, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStage("command_receipt", time.Since(started), string(observation.OutcomeLate))
		}
		s.logger.Debug("host result ignored after terminal or expiry",
			"request", s.masker.Request(row.RequestID))
	}
	return nil
}

// legacyChannelNotInstalledDetail is the human-readable detail a legacy Host
// returned with status rejected/unauthorized when the Device channel was
// missing before dispatch. It is rolling compatibility for Hosts that predate
// the structured channel_replaced code; delete this matcher once the minimum
// supported Host version always emits channel_replaced.
const legacyChannelNotInstalledDetail = "channel is not installed"

// hostChannelFailure reports a Host result whose command outcome could not be
// carried by the Device channel: the channel was missing before dispatch
// (current Hosts use channel_replaced; legacy Hosts report Unauthorized with
// the canonical channel-lookup detail), rotated before decryption, or replaced
// while the response was being sealed after execution. None of these is a
// command outcome: an earlier ambiguous attempt may still have executed.
func hostChannelFailure(result *whalereinv1.HostResult) bool {
	status := result.GetStatus()
	if status != whalereinv1.OnlineStatus_rejected && status != whalereinv1.OnlineStatus_failed {
		return false
	}
	switch result.GetErrorCode() {
	case whalereinv1.ErrorCode_channel_replaced:
		return true
	case whalereinv1.ErrorCode_unauthorized:
		return result.GetErrorMessage() == legacyChannelNotInstalledDetail
	default:
		return false
	}
}

// observeCommand emits one durable-command boundary. The request identity is
// stable across retries; attempt is the transport attempt.
func (s *Service) observeCommand(scope, request string, attempt uint64, stage observation.CommandStage, outcome observation.Outcome, bytes int) {
	if s.observation == nil {
		return
	}
	event := observation.CommandEvent{
		Scope: scope, Request: request, Attempt: attempt, Stage: stage, Durable: true, Outcome: outcome,
	}
	if bytes > 0 {
		event.Bytes = uint64(bytes)
		event.HasBytes = true
	}
	s.observation.Command(event)
}

func commandAdmissionOutcome(err error) observation.Outcome {
	return observation.OutcomeForError(err, ErrExpired)
}

func commandTerminalOutcome(status whalereinv1.OnlineStatus) observation.Outcome {
	switch status {
	case whalereinv1.OnlineStatus_succeeded:
		return observation.OutcomeOK
	case whalereinv1.OnlineStatus_failed, whalereinv1.OnlineStatus_rejected:
		return observation.OutcomeError
	case whalereinv1.OnlineStatus_host_offline, whalereinv1.OnlineStatus_unknown:
		return observation.OutcomeTimeout
	default:
		return observation.OutcomeError
	}
}

// commandScope binds a durable request token to the authenticated host/device
// pair. A same-id command from another device never joins this operation.
func commandScope(hostID, deviceID string) string {
	return observation.Scope(hostID, deviceID)
}

// handlePairingEvidenceResult applies the Host acknowledgement for a pairing
// COMMIT that is no longer a requests row. A late or duplicate acknowledgement
// is not a state transition and is acknowledged without changing the row.
func (s *Service) handlePairingEvidenceResult(ctx context.Context, channelHost string, result *whalereinv1.HostResult) error {
	evidence, err := s.store.PairingEvidence(ctx, result.GetRequestId())
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrNotFound
		}
		return fmt.Errorf("get pairing evidence: %w", err)
	}
	if evidence.HostID != channelHost {
		return fmt.Errorf("%w: evidence belongs to another host", ErrResultMismatch)
	}
	if result.GetDeviceId() != "" && result.GetDeviceId() != evidence.DeviceID {
		return fmt.Errorf("%w: device id differs", ErrResultMismatch)
	}
	if !store.ValidStatus(result.GetStatus()) || result.GetStatus() == whalereinv1.OnlineStatus_online_status_unspecified ||
		result.GetStatus() == whalereinv1.OnlineStatus_received {
		return fmt.Errorf("%w: status %s", ErrInvalidResult, whalereinv1.OnlineStatus_name[int32(result.GetStatus())])
	}
	// Only a terminal outcome may leave the evidence outbox's claimable state.
	// Non-terminal statuses (host_accepted/host_offline/unknown) are transport
	// observations and must not stop the retry loop.
	switch result.GetStatus() {
	case whalereinv1.OnlineStatus_succeeded, whalereinv1.OnlineStatus_rejected, whalereinv1.OnlineStatus_failed:
	default:
		return fmt.Errorf("%w: non-terminal pairing status %s", ErrInvalidResult, whalereinv1.OnlineStatus_name[int32(result.GetStatus())])
	}
	if result.GetRelayVersion() != RelayEpoch {
		return fmt.Errorf("%w: unsupported relay epoch", ErrProtocolVersion)
	}
	if result.GetResultReference() != nil {
		return fmt.Errorf("%w: pairing result cannot carry a reference", ErrInvalidResult)
	}
	body := append([]byte(nil), result.GetResultBody()...)
	if limit := s.resultLimitBase(); int64(len(body)) > limit {
		return fmt.Errorf("%w: pairing result exceeds %d bytes", ErrInvalidResult, limit)
	}
	applied, err := s.store.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID:    evidence.RequestID,
		Status:       result.GetStatus(),
		ErrorCode:    result.GetErrorCode(),
		ErrorMessage: result.GetErrorMessage(),
		Result:       body,
		At:           s.now(),
	})
	if err != nil {
		return fmt.Errorf("apply pairing evidence result: %w", err)
	}
	if !applied {
		s.logger.Info("pairing evidence result is late or duplicate", "request", s.masker.Request(evidence.RequestID), "trace_id", evidence.TraceID)
	}
	return nil
}
