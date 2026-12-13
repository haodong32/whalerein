package requests

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func (s *Service) ForwardDue(ctx context.Context) error {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	now := s.now()
	if !s.presence.Available() {
		// Broker state is not established yet. Leave queued rows untouched so
		// the next tick can forward them instead of publishing into a topic
		// with no subscriber or closing them as host_offline.
		return nil
	}
	requeued, err := s.store.RequeueDuePublished(ctx, now, s.cfg.MaxAttempts)
	if err != nil {
		return err
	}
	if requeued > 0 && s.metrics != nil {
		s.metrics.RequestForwardRetries.Add(float64(requeued))
	}
	rows, err := s.store.ClaimDueRequests(ctx, now, s.cfg.BatchSize, s.cfg.Lease)
	if err != nil {
		return err
	}
	for _, row := range rows {
		if ctx.Err() != nil {
			return nil
		}
		rowStarted := time.Now()
		attempt := uint64(row.ForwardAttempts) + 1
		retry := row.ForwardAttempts > 0
		if len(row.BodyReference) > 0 {
			// A referenced request is forwarded only while its exact object is
			// readable. The Host cannot resolve an expired or fenced reference;
			// fail explicitly before publish so the client gets a typed outcome.
			reference, decodeErr := decodeReference(row.BodyReference)
			checkErr := decodeErr
			if checkErr == nil {
				checkErr = s.checkReference(ctx, reference, store.PayloadCheckScope{
					HostID:     row.HostID,
					DeviceID:   row.DeviceID,
					AppSession: row.DeviceSessionID,
					ChannelID:  row.ChannelID,
					Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST,
				})
			}
			if checkErr != nil {
				if _, applyErr := s.store.ApplyHostResult(ctx, store.HostResultUpdate{
					RequestID: row.RequestID, HostID: row.HostID, DeviceID: row.DeviceID,
					Status: whalereinv1.OnlineStatus_rejected, ErrorCode: whalereinv1.ErrorCode_unavailable,
					At: now,
				}); applyErr != nil {
					return applyErr
				}
				s.metrics.ResultRejected()
				s.logger.Warn("referenced request no longer readable",
					"request", s.masker.Request(row.RequestID), "trace_id", row.TraceID)
				continue
			}
		}
		if !s.presence.IsHostOnline(ctx, row.HostID) {
			if row.Kind == whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE {
				// Pairing COMMIT is a durable outbox item. Keep it leased for
				// the next retry instead of publishing while the host is gone.
				continue
			}
			if _, applyErr := s.store.ApplyHostResult(ctx, store.HostResultUpdate{
				RequestID: row.RequestID,
				HostID:    row.HostID,
				DeviceID:  row.DeviceID,
				Status:    whalereinv1.OnlineStatus_host_offline,
				At:        now,
			}); applyErr != nil {
				return applyErr
			}
			s.logger.Info("host request closed while host offline",
				"host", s.masker.Host(row.HostID),
				"request", s.masker.Request(row.RequestID),
				"trace_id", row.TraceID)
			continue
		}
		envelope := s.envelopeFor(row)
		if row.DeviceSessionID != "" {
			// A managed session defaults to proof-required. A transient lookup
			// failure must not silently downgrade it to Access admission.
			envelope.ProofExpected = true
			if reader, ok := s.store.(proofSessionReader); ok {
				if expected, proofErr := reader.DeviceSessionHasProof(ctx, row.DeviceSessionID); proofErr == nil {
					envelope.ProofExpected = expected
				}
			}
		}
		publish := func() error { return s.broker.PublishRequest(ctx, row.HostID, envelope) }
		var err error
		if s.sessions != nil {
			err = s.sessions.PublishDuringDeviceSession(ctx, row.RequestID, publish)
		} else {
			err = publish()
		}
		if errors.Is(err, store.ErrDeviceSessionEnded) || errors.Is(err, store.ErrNotFound) {
			continue
		}
		if err != nil {
			if errors.Is(err, broker.ErrPeerTransportUnsupported) || errors.Is(err, broker.ErrMessageBudget) {
				// Pairing COMMIT is a durable outbox item and must keep retrying
				// until its deadline, including across transient peer capability.
				if row.Kind == whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE {
					if markErr := s.store.MarkPublishFailure(ctx, row.RequestID, now, s.cfg.RetryInterval, s.cfg.MaxAttempts); markErr != nil {
						return markErr
					}
					continue
				}
				code := whalereinv1.ErrorCode_protocol_version_incompatible
				if errors.Is(err, broker.ErrMessageBudget) {
					code = whalereinv1.ErrorCode_payload_too_large
				}
				if _, applyErr := s.store.ApplyHostResult(ctx, store.HostResultUpdate{RequestID: row.RequestID, HostID: row.HostID, DeviceID: row.DeviceID, Status: whalereinv1.OnlineStatus_rejected, TransportPreflight: true, ErrorCode: code, At: now}); applyErr != nil {
					return applyErr
				}
				if retry {
					s.observeCommandRetry(row, attempt, observation.OutcomeError, rowStarted)
				}
				s.logger.Warn("logical transport preflight failed", "trace_id", row.TraceID, "code", code.String(), "bytes", len(row.RequestBody))
				continue
			}
			s.metrics.RouteError()
			if retry {
				s.observeCommandRetry(row, attempt, observation.OutcomeError, rowStarted)
			}
			s.logger.Warn("host request publish failed",
				"host", s.masker.Host(row.HostID),
				"request", s.masker.Request(row.RequestID),
				"attempt", row.ForwardAttempts,
				"trace_id", row.TraceID, "bytes", len(row.RequestBody),
				"error", err.Error())
			if markErr := s.store.MarkPublishFailure(ctx, row.RequestID, now, s.cfg.RetryInterval, s.cfg.MaxAttempts); markErr != nil {
				return markErr
			}
			continue
		}
		if err := s.store.MarkPublished(ctx, row.RequestID, now, s.cfg.RetryInterval); err != nil {
			return err
		}
		if retry {
			s.observeCommandRetry(row, attempt, observation.OutcomeOK, rowStarted)
		}
		s.logger.Info("host request forwarded",
			"host", s.masker.Host(row.HostID),
			"request", s.masker.Request(row.RequestID),
			"status", store.StatusName(row.Status), "trace_id", row.TraceID, "kind", row.Kind, "bytes", len(row.RequestBody))
	}
	return nil
}

// observeCommandRetry records one transport attempt that follows an earlier
// unconfirmed publication. The stable request identity is preserved and the
// attempt distinguishes the retry.
func (s *Service) observeCommandRetry(row store.Request, attempt uint64, outcome observation.Outcome, started time.Time) {
	s.observeCommand(commandScope(row.HostID, row.DeviceID), row.RequestID, attempt, observation.CommandRecover, outcome, len(row.RequestBody))
	if s.metrics != nil {
		s.metrics.ObserveAccessStage("command_recover", time.Since(started), string(outcome))
	}
}

func terminalStatus(status whalereinv1.OnlineStatus) bool {
	switch status {
	case whalereinv1.OnlineStatus_succeeded, whalereinv1.OnlineStatus_failed,
		whalereinv1.OnlineStatus_rejected, whalereinv1.OnlineStatus_host_offline,
		whalereinv1.OnlineStatus_unknown:
		return true
	default:
		return false
	}
}

// Touch renews only the exact request's own live lease using database time.
// Unrelated same-device traffic never renews another request, a wrong device
// is rejected, and a terminal, expired or elapsed row cannot be revived.
func (s *Service) Touch(ctx context.Context, deviceID, requestID string) (bool, error) {
	if deviceID == "" || requestID == "" {
		return false, nil
	}
	renewed, err := s.store.RenewClientLease(ctx, deviceID, requestID, clientPollLease)
	if err != nil {
		return false, fmt.Errorf("touch request: %w", err)
	}
	return renewed, nil
}

// Heartbeat renews only the exact live, non-terminal, unexpired request for
// the authenticated device and session. It returns a typed non-renewal
// (404 not found, 410 expired, 409 conflict) instead of a silent success and
// never extends expires_at.
func (s *Service) Heartbeat(ctx context.Context, deviceID, sessionID, requestID string) (store.Request, error) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	outcome, err := s.store.HeartbeatRequest(ctx, deviceID, sessionID, requestID, clientPollLease)
	if err != nil {
		return store.Request{}, fmt.Errorf("heartbeat request: %w", err)
	}
	if outcome.Renewed {
		return outcome.Request, nil
	}
	switch outcome.Failure {
	case store.HeartbeatNotFound, store.HeartbeatDeviceForeign:
		return store.Request{}, ErrNotFound
	case store.HeartbeatHardDeadline, store.HeartbeatLeaseElapsed:
		return store.Request{}, ErrExpired
	case store.HeartbeatTerminal, store.HeartbeatSessionEnded:
		return store.Request{}, ErrConflict
	default:
		return store.Request{}, ErrConflict
	}
}

// readableResultReference returns the stored result reference only while its
// exact object is readable under the recorded scope. An opaque reference is
// never advertised from metadata alone.
func (s *Service) readableResultReference(ctx context.Context, row store.Request) *whalereinv1.PayloadReference {
	reference, err := decodeReference(row.ResultReference)
	if err != nil || reference == nil {
		return nil
	}
	scope := store.PayloadCheckScope{
		HostID:     row.HostID,
		DeviceID:   row.DeviceID,
		AppSession: row.DeviceSessionID,
		ChannelID:  row.ChannelID,
		RequestID:  row.RequestID,
		Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	if err := s.checkReference(ctx, reference, scope); err != nil {
		return nil
	}
	return reference
}

// cancellationPayload is the bounded exact-scope cancellation published to the
// owning Host presence topic. It carries identity and deadline metadata only;
// no question, answer, request body or result content is included.
type cancellationPayload struct {
	Event     string `json:"event"`
	RequestID string `json:"request_id"`
	HostID    string `json:"host_id"`
	DeviceID  string `json:"device_id"`
	CommandID string `json:"command_id,omitempty"`
	// Digest binds a command notice to the exact payload; absent for queries.
	Digest          string `json:"digest,omitempty"`
	ExpiresAtUnixMs int64  `json:"expires_at_unix_ms"`
	Reason          string `json:"reason"`
	ObservedAt      string `json:"observed_at"`
}

// SweepClientLeases durably expires elapsed exact-request leases and replays
// pending exact cancellations. Expiry and renewal have one transaction winner;
// a failed or unavailable publish leaves cancel_pending set so a later sweep
// (including after restart) retries the same exact identity. Publication alone
// is never reported as native release.
func (s *Service) SweepClientLeases(ctx context.Context) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	now := s.now()
	expired, err := s.store.ExpireClientLeases(ctx, clientSweepBatch)
	if err != nil {
		s.logger.Warn("client lease expiry failed", "error", err.Error())
		return
	}
	if len(expired) > 0 && s.metrics != nil {
		s.metrics.RequestClaimStale()
	}
	candidates := expired
	if len(expired) < clientSweepBatch {
		pending, err := s.store.PendingCancelRequests(ctx, clientSweepBatch)
		if err != nil {
			s.logger.Warn("pending cancellation query failed", "error", err.Error())
			return
		}
		seen := make(map[string]bool, len(expired)+len(pending))
		for _, row := range expired {
			seen[row.RequestID] = true
		}
		for _, row := range pending {
			if !seen[row.RequestID] {
				candidates = append(candidates, row)
			}
		}
	}
	for index, row := range candidates {
		if ctx.Err() != nil {
			return
		}
		if index < len(expired) {
			// Only a lease that this sweep moved to expired is a new terminal
			// disposition. A replayed pending cancellation keeps its earlier
			// terminal fact and must not inflate the count every pass.
			s.observeCommand(commandScope(row.HostID, row.DeviceID), row.RequestID, uint64(row.ForwardAttempts)+1, observation.CommandTerminal, observation.OutcomeExpired, 0)
			if s.metrics != nil {
				s.metrics.ObserveAccessStageDisposition("command_terminal", string(observation.OutcomeExpired))
			}
		}
		s.publishCancellation(ctx, row, now)
	}
}

// cancellationDigest renders the exact command payload digest for a notice.
// Queries and handshakes have no digest and carry no executable command scope.
func cancellationDigest(row store.Request) string {
	if row.CommandID == "" || len(row.PayloadDigest) == 0 {
		return ""
	}
	return hex.EncodeToString(row.PayloadDigest)
}

func (s *Service) publishCancellation(ctx context.Context, row store.Request, now time.Time) {
	if !s.presence.Available() || !s.presence.IsHostOnline(ctx, row.HostID) {
		// Unknown/offline transport is a retryable delivery condition, not a
		// reason to drop the retained cancellation.
		return
	}
	reason := "client_poll_expired"
	if s.sessions != nil {
		ended, err := s.sessions.SessionCancellationReason(ctx, row.RequestID)
		if err != nil {
			return
		}
		if ended {
			reason = "cloud_session_ended"
		}
	}
	payload, err := json.Marshal(cancellationPayload{
		Event:           "request_stale",
		RequestID:       row.RequestID,
		HostID:          row.HostID,
		DeviceID:        row.DeviceID,
		CommandID:       row.CommandID,
		Digest:          cancellationDigest(row),
		ExpiresAtUnixMs: row.ExpiresAt.UnixMilli(),
		Reason:          reason,
		ObservedAt:      now.UTC().Format(time.RFC3339Nano),
	})
	if err != nil {
		return
	}
	if err := s.broker.PublishPresence(ctx, row.HostID, payload); err != nil {
		s.logger.Warn("request stale publish failed",
			"host", s.masker.Host(row.HostID), "device", s.masker.Device(row.DeviceID),
			"request", s.masker.Request(row.RequestID), "attempt", row.CancelAttempts+1, "error", err.Error())
		if markErr := s.store.MarkCancelAttempt(ctx, row.RequestID); markErr != nil {
			s.logger.Warn("request stale attempt not recorded",
				"request", s.masker.Request(row.RequestID), "error", markErr.Error())
		}
		return
	}
	if err := s.store.MarkCancelPublished(ctx, row.RequestID); err != nil {
		// The notice may already have reached the Host; retaining pending
		// metadata can duplicate a harmless exact notice, never reopen R.
		s.logger.Warn("request stale publish not recorded",
			"request", s.masker.Request(row.RequestID), "error", err.Error())
		return
	}
	s.logger.Info("request stale released",
		"host", s.masker.Host(row.HostID), "device", s.masker.Device(row.DeviceID),
		"request", s.masker.Request(row.RequestID), "command", s.masker.Request(row.CommandID))
}

// NoticeRetryDelay is the capped backoff between publication attempts for one
// durable intent. Duplicate notices are harmless, so retries stay bounded in
// frequency rather than being dropped.
func NoticeRetryDelay(attempts int) time.Duration {
	if attempts < 1 {
		attempts = 1
	}
	if attempts > 6 {
		attempts = 6
	}
	delay := 500 * time.Millisecond << uint(attempts-1)
	if delay > 30*time.Second {
		delay = 30 * time.Second
	}
	return delay
}

// PublishDueNotices claims a bounded batch of durable notice intents and
// publishes one packet-sized RequestStateNotice each. Publication happens
// after the authoritative commit and coalesces to the latest stored state.
func (s *Service) PublishDueNotices(ctx context.Context) error {
	now := s.now()
	batch := s.cfg.NoticeBatch
	if batch <= 0 {
		batch = 50
	}
	rows, err := s.store.ClaimNoticeIntents(ctx, now, batch, s.cfg.NoticeLease)
	if err != nil {
		return err
	}
	for _, row := range rows {
		if ctx.Err() != nil {
			return nil
		}
		updatedAt := row.UpdatedAt
		if row.NoticeUpdatedAt != nil {
			updatedAt = *row.NoticeUpdatedAt
		}
		if row.DeviceID == "" || row.NoticeStatus == whalereinv1.OnlineStatus_online_status_unspecified {
			// An Access-internal control row has no device receiver. Record the
			// intent as handled instead of retrying a notice nobody can read.
			if _, err := s.store.MarkNoticePublished(ctx, row.RequestID, row.NoticeStatus, updatedAt, now); err != nil {
				return err
			}
			continue
		}
		notice := &whalereinv1.RequestStateNotice{
			RequestId:       row.RequestID,
			HostId:          row.HostID,
			DeviceId:        row.DeviceID,
			Status:          row.NoticeStatus,
			CommandId:       row.CommandID,
			UpdatedAtUnixMs: updatedAt.UnixMilli(),
			RelayVersion:    RelayEpoch,
		}
		if reference := s.readableResultReference(ctx, row); reference != nil {
			notice.ResultReference = reference
		}
		if err := s.broker.PublishDeviceNotice(ctx, row.HostID, row.DeviceID, notice); err != nil {
			if s.metrics != nil {
				s.metrics.NoticePublishRetry()
			}
			next := now.Add(NoticeRetryDelay(row.NoticeAttempts))
			if markErr := s.store.MarkNoticeFailure(ctx, row.RequestID, now, next); markErr != nil {
				s.logger.Warn("notice retry not recorded",
					"request", s.masker.Request(row.RequestID), "error", markErr.Error())
			}
			s.logger.Warn("request state notice publish failed",
				"host", s.masker.Host(row.HostID), "device", s.masker.Device(row.DeviceID),
				"request", s.masker.Request(row.RequestID), "attempt", row.NoticeAttempts,
				"status", store.StatusName(row.NoticeStatus))
			continue
		}
		if _, err := s.store.MarkNoticePublished(ctx, row.RequestID, row.NoticeStatus, updatedAt, now); err != nil {
			s.logger.Warn("notice publication not recorded",
				"request", s.masker.Request(row.RequestID), "error", err.Error())
		}
	}
	s.observeNoticeBacklog(ctx)
	return nil
}

func (s *Service) observeNoticeBacklog(ctx context.Context) {
	if s.metrics == nil {
		return
	}
	stats, err := s.store.NoticeStats(ctx)
	if err != nil {
		return
	}
	s.metrics.NoticeBacklog(stats.Pending, stats.OldestAge.Seconds())
}

// RunNotices drives durable notice publication until ctx is cancelled. It
// runs one pass immediately so a restart drains committed intents before the
// first interval.
func (s *Service) RunNotices(ctx context.Context) error {
	interval := s.cfg.NoticeInterval
	if interval <= 0 {
		interval = time.Second
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	publish := func() {
		if err := s.PublishDueNotices(ctx); err != nil && ctx.Err() == nil {
			s.logger.Warn("notice loop failed", "error", err.Error())
		}
	}
	publish()
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
			publish()
		}
	}
}

// Run drives the forwarding retry loop until ctx is cancelled.
func (s *Service) Run(ctx context.Context) error {
	interval := s.cfg.ForwardInterval
	if interval <= 0 {
		interval = 500 * time.Millisecond
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
			// A retry and lease expiry can become due together. Retire the
			// elapsed lease first so its queued command is not sent again.
			s.SweepClientLeases(ctx)
			if err := s.ForwardDue(ctx); err != nil && ctx.Err() == nil {
				s.logger.Warn("forward loop failed", "error", err.Error())
			}
		}
	}
}
