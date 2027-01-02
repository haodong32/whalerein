package requests

import (
	"context"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// forwardBookkeepingTimeout bounds durable claim bookkeeping that must still
// happen after the caller's forwarding context was cancelled. The writes are
// small single-row updates; the bound only keeps a wedged database from
// holding a request handler open indefinitely.
const forwardBookkeepingTimeout = 5 * time.Second

func (s *Service) ForwardDue(ctx context.Context) error {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	now := s.now()
	if !s.presence.Available() {
		// The presence source cannot report state yet (for example a custom or
		// test transport). Leave queued rows untouched so the next tick can
		// forward them instead of publishing into a channel with no subscriber
		// or closing them as host_offline.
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
	return s.forwardClaimedRows(ctx, now, rows)
}

func (s *Service) forwardSubmitted(ctx context.Context, requestID string) error {
	claimer, ok := s.store.(singleRequestClaimer)
	if !ok {
		return s.ForwardDue(ctx)
	}
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	now := s.now()
	if !s.presence.Available() {
		return nil
	}
	row, claimed, err := claimer.ClaimRequest(ctx, requestID, now, s.cfg.Lease)
	if err != nil || !claimed {
		return err
	}
	return s.forwardClaimedRows(ctx, now, []store.Request{row})
}

func (s *Service) forwardClaimedRows(ctx context.Context, now time.Time, rows []store.Request) error {
	// Claim bookkeeping must survive the caller's cancellation. When Submit
	// triggers this batch, ctx carries the request-lane deadline; if it expires
	// mid-batch, store transitions issued with the cancelled ctx would fail and
	// leave the in-flight row claimed and every later row stranded until the
	// claim lease elapsed. Create a fresh bounded detached timeout per store
	// write so an earlier slow publish/check cannot starve later bookkeeping.
	detachedBase := context.WithoutCancel(ctx)
	newBookkeeping := func() (context.Context, context.CancelFunc) {
		return context.WithTimeout(detachedBase, forwardBookkeepingTimeout)
	}
	applyHostResult := func(update store.HostResultUpdate) error {
		bctx, cancel := newBookkeeping()
		defer cancel()
		_, err := s.store.ApplyHostResult(bctx, update)
		return err
	}
	markPublishFailure := func(requestID string) error {
		bctx, cancel := newBookkeeping()
		defer cancel()
		return s.store.MarkPublishFailure(bctx, requestID, now, s.cfg.RetryInterval, s.cfg.MaxAttempts)
	}
	markPublished := func(requestID string) error {
		bctx, cancel := newBookkeeping()
		defer cancel()
		return s.store.MarkPublished(bctx, requestID, now, s.cfg.RetryInterval)
	}
	claimedUntil := now.Add(s.cfg.Lease)
	// releaseUnattempted returns the batch tail [from:], whose publish was
	// never attempted, to the pending queue at once. Rows already attempted in
	// this batch are never released here: their outcome is owned by
	// MarkPublished/MarkPublishFailure so a possibly delivered frame cannot be
	// made immediately claimable twice.
	releaseUnattempted := func(from int) {
		for _, row := range rows[from:] {
			bctx, cancel := newBookkeeping()
			err := s.store.ReleaseForwardClaim(bctx, row.RequestID, claimedUntil, now)
			cancel()
			if err != nil {
				s.logger.Warn("unattempted claimed request could not be released",
					"request", s.masker.Request(row.RequestID), "error", err.Error())
			}
		}
	}
	for index, row := range rows {
		if ctx.Err() != nil {
			releaseUnattempted(index)
			return nil
		}
		rowStarted := time.Now()
		// ClaimDueRequests returns the post-increment current attempt (1 on the
		// first claim), so the row's number is already the attempt being made.
		attempt := forwardAttemptNumber(row.ForwardAttempts)
		retry := row.ForwardAttempts > 1
		if !store.ClientLeaseLiveAt(row.ClientLeaseUntil, s.now()) {
			// The client lease elapsed between claim and forwarding. Do not
			// publish or finalize a transport outcome; the expiry sweep owns
			// the terminal disposition and clears the pending claim.
			s.logger.Info("host request lease elapsed before forwarding",
				"host", s.masker.Host(row.HostID),
				"request", s.masker.Request(row.RequestID),
				"trace_id", row.TraceID)
			continue
		}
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
				// Only these classes are deterministic facts about the
				// reference; a transient ErrUnavailable (or an unclassified
				// decoding failure) is not evidence that it is unreadable.
				deterministic := true
				code := whalereinv1.ErrorCode_error_code_unspecified
				switch {
				case errors.Is(checkErr, ErrForbidden):
					code = whalereinv1.ErrorCode_forbidden
				case errors.Is(checkErr, ErrExpired):
					code = whalereinv1.ErrorCode_expired
				case errors.Is(checkErr, ErrNotFound):
					code = whalereinv1.ErrorCode_not_found
				case errors.Is(checkErr, ErrInvalidRequest):
					code = whalereinv1.ErrorCode_invalid_argument
				default:
					deterministic = false
				}
				if deterministic {
					// These classes are Access-local deterministic facts
					// decided before any frame could reach the Host, so mark
					// the result as a transport preflight. The store still
					// degrades it to unknown/unavailable when the row may
					// already have been published or retried, because only a
					// first, never-published attempt can claim the request was
					// not executed.
					if applyErr := applyHostResult(store.HostResultUpdate{
						RequestID: row.RequestID, HostID: row.HostID, DeviceID: row.DeviceID,
						Status: whalereinv1.OnlineStatus_rejected, TransportPreflight: true, ErrorCode: code,
						At: now,
					}); applyErr != nil {
						releaseUnattempted(index + 1)
						return applyErr
					}
					s.metrics.ResultRejected()
					s.logger.Warn("referenced request no longer readable",
						"request", s.masker.Request(row.RequestID), "trace_id", row.TraceID)
					continue
				}
				// Defer the transient failure through the bounded
				// publish-retry budget like the host-offline ambiguous path,
				// so a persistent outage exhausts to unknown instead of
				// terminalizing the first attempt as rejected.
				if markErr := markPublishFailure(row.RequestID); markErr != nil {
					releaseUnattempted(index + 1)
					return markErr
				}
				if retry {
					s.observeCommandRetry(row, attempt, observation.OutcomeTimeout, rowStarted)
				}
				s.logger.Warn("referenced request check unavailable; deferring",
					"host", s.masker.Host(row.HostID),
					"request", s.masker.Request(row.RequestID),
					"attempt", attempt,
					"trace_id", row.TraceID, "error", checkErr.Error())
				continue
			}
		}
		if online, known := s.hostPresence(ctx, row.HostID); !online {
			if !known {
				// Presence is uncertain (startup grace or Host reconnect grace).
				// Release the unattempted claim so the next tick forwards once
				// the Host reconnects or finalizes host_offline after grace,
				// without spending a publish attempt.
				bctx, cancel := newBookkeeping()
				releaseErr := s.store.ReleaseForwardClaim(bctx, row.RequestID, claimedUntil, now)
				cancel()
				if releaseErr != nil {
					releaseUnattempted(index + 1)
					return releaseErr
				}
				continue
			}
			// A row that was already published (published_once), that is on a
			// retry after an earlier attempt (forward_attempts includes this
			// claim, so >1 means an earlier claim existed), or that is a
			// PAIRING_AUTHORIZE COMMIT notice may have delivered the frame. An
			// offline Host now makes the outcome uncertain, not never-forwarded.
			// Reuse the bounded publish-retry scheduling: an ambiguous row
			// retries until the budget and then records unknown, while an
			// already-published row stays received, so a later authenticated
			// Host result can still settle it. Kind-5 pairing rows keep retrying
			// until their deadline, matching the pairing evidence outbox;
			// reporting host_offline would be final and discard that lifecycle.
			if row.Kind == whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE || row.PublishedOnce || row.ForwardAttempts > 1 {
				if markErr := markPublishFailure(row.RequestID); markErr != nil {
					releaseUnattempted(index + 1)
					return markErr
				}
				if retry {
					s.observeCommandRetry(row, attempt, observation.OutcomeTimeout, rowStarted)
				}
				s.logger.Info("host request with prior attempt delayed while host offline",
					"host", s.masker.Host(row.HostID),
					"request", s.masker.Request(row.RequestID),
					"kind", row.Kind, "trace_id", row.TraceID)
				continue
			}
			if applyErr := applyHostResult(store.HostResultUpdate{
				RequestID: row.RequestID,
				HostID:    row.HostID,
				DeviceID:  row.DeviceID,
				Status:    whalereinv1.OnlineStatus_host_offline,
				At:        now,
			}); applyErr != nil {
				releaseUnattempted(index + 1)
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
		if !store.ClientLeaseLiveAt(row.ClientLeaseUntil, s.now()) {
			// The proof/session lookup above can take time; recheck immediately
			// before the publish so an elapsed lease cannot race the frame out.
			s.logger.Info("host request lease elapsed before publish",
				"host", s.masker.Host(row.HostID),
				"request", s.masker.Request(row.RequestID),
				"trace_id", row.TraceID)
			continue
		}
		publish := func() error { return s.transport.PublishRequest(ctx, row.HostID, envelope) }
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
			if errors.Is(err, ws.ErrPeerTransportUnsupported) || errors.Is(err, ws.ErrMessageBudget) {
				code := whalereinv1.ErrorCode_protocol_version_incompatible
				if errors.Is(err, ws.ErrMessageBudget) {
					code = whalereinv1.ErrorCode_payload_too_large
				}
				if applyErr := applyHostResult(store.HostResultUpdate{RequestID: row.RequestID, HostID: row.HostID, DeviceID: row.DeviceID, Status: whalereinv1.OnlineStatus_rejected, TransportPreflight: true, ErrorCode: code, At: now}); applyErr != nil {
					releaseUnattempted(index + 1)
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
				"attempt", attempt,
				"trace_id", row.TraceID, "bytes", len(row.RequestBody),
				"error", err.Error())
			if markErr := markPublishFailure(row.RequestID); markErr != nil {
				releaseUnattempted(index + 1)
				return markErr
			}
			continue
		}
		if err := markPublished(row.RequestID); err != nil {
			releaseUnattempted(index + 1)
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

// forwardAttemptNumber maps the store's 1-based current attempt to the
// observation attempt. A row with no claimed attempt yet (0) reports attempt 1;
// claimed rows report exactly the number ClaimDueRequests returned.
func forwardAttemptNumber(attempts int) uint64 {
	if attempts <= 0 {
		return 1
	}
	return uint64(attempts)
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
	// The admitted result bound applies to a reference exactly like an inline
	// body. Legacy rows written before the ingest bound checked references can
	// still carry an over-bound pointer; never advertise it.
	if limit := s.resultIngestLimit(row); limit <= 0 || reference.GetCiphertextBytes() > uint64(limit) {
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

// SweepClientLeases expires elapsed exact-request leases. Expiry stops
// forwarding and records the local poll-timeout disposition; the Host's hard
// request deadline (`expires_at_unix_ms`) is the only cancel path, so Access
// no longer publishes a stale/cancel notice on the presence channel.
func (s *Service) SweepClientLeases(ctx context.Context) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	expired, err := s.store.ExpireClientLeases(ctx, clientSweepBatch)
	if err != nil {
		s.logger.Warn("client lease expiry failed", "error", err.Error())
		return
	}
	if len(expired) == 0 {
		return
	}
	if s.metrics != nil {
		s.metrics.RequestClaimStale()
	}
	for _, row := range expired {
		// Only a lease that this sweep moved to expired is a new terminal
		// disposition; pending cancellations are no longer replayed because
		// the Host enforces the hard deadline itself.
		s.observeCommand(commandScope(row.HostID, row.DeviceID), row.RequestID, forwardAttemptNumber(row.ForwardAttempts), observation.CommandTerminal, observation.OutcomeExpired, 0)
		if s.metrics != nil {
			s.metrics.ObserveAccessStageDisposition("command_terminal", string(observation.OutcomeExpired))
		}
	}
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
		if err := s.transport.PublishDeviceNotice(ctx, row.HostID, row.DeviceID, notice); err != nil {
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
	s.runActive.Add(1)
	defer s.runActive.Add(-1)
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
		case <-s.forwardWake:
			if err := s.ForwardDue(ctx); err != nil && ctx.Err() == nil {
				s.logger.Warn("forward loop failed", "error", err.Error())
			}
		case <-ticker.C:
			// A retry and lease expiry can become due together. Retire the
			// elapsed lease first so its queued command is not sent again.
			s.SweepClientLeases(ctx)
			if err := s.ForwardDue(ctx); err != nil && ctx.Err() == nil {
				s.logger.Warn("forward loop failed", "error", err.Error())
			}
			if err := s.ForwardDuePairingEvidence(ctx); err != nil && ctx.Err() == nil {
				s.logger.Warn("pairing evidence forward failed", "error", err.Error())
			}
		}
	}
}

// ForwardDuePairingEvidence delivers the durable pairing COMMIT outbox. It is
// separate from the command forwarder because pairing evidence retries until
// its deadline and never becomes terminal through attempt exhaustion.
func (s *Service) ForwardDuePairingEvidence(ctx context.Context) error {
	ctx = store.WithDeviceSessionAuthority(ctx, s.cfg.SessionAuthorityRevision)
	now := s.now()
	if !s.presence.Available() {
		return nil
	}
	rows, err := s.store.ClaimDuePairingEvidence(ctx, now, s.cfg.BatchSize, s.cfg.Lease)
	if err != nil {
		return err
	}
	for _, ev := range rows {
		if ctx.Err() != nil {
			return nil
		}
		if !s.presence.IsHostOnline(ctx, ev.HostID) {
			if err := s.store.RetryPairingEvidence(ctx, ev.RequestID, now, now.Add(s.cfg.RetryInterval)); err != nil {
				return err
			}
			continue
		}
		request := &whalereinv1.HostRequest{
			RequestId:       ev.RequestID,
			HostId:          ev.HostID,
			DeviceId:        ev.DeviceID,
			Kind:            whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE,
			ProtocolVersion: ev.Protocol,
			Body:            ev.Notice,
			ExpiresAtUnixMs: ev.ExpiresAt.UnixMilli(),
			TraceId:         ev.TraceID,
			RelayVersion:    RelayEpoch,
			DeviceSessionId: ev.SessionID,
		}
		publish := func() error { return s.transport.PublishRequest(ctx, ev.HostID, request) }
		if err := s.store.PublishDuringPairingEvidence(ctx, ev.RequestID, publish); err != nil {
			if errors.Is(err, store.ErrDeviceSessionEnded) || errors.Is(err, store.ErrNotFound) {
				continue
			}
			if err := s.store.RetryPairingEvidence(ctx, ev.RequestID, now, now.Add(s.cfg.RetryInterval)); err != nil {
				return err
			}
			s.logger.Warn("pairing evidence publish failed", "request", s.masker.Request(ev.RequestID), "trace_id", ev.TraceID)
		}
	}
	return nil
}
