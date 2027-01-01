package s3payload

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/objectcleanup"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Plan authorizes one direct read. Only a ready, unexpired object owned by this
// destination can be planned; the URL lifetime is bounded by the remaining
// object lifetime so a plan can never outlive the metadata it came from.
func (s *Service) Plan(ctx context.Context, objectID string, now time.Time) (DownloadPlan, error) {
	if s == nil || s.store == nil {
		return DownloadPlan{}, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := validateObjectID(objectID); err != nil {
		return DownloadPlan{}, err
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	object, err := s.loadObject(ctx, objectID)
	if err != nil {
		return DownloadPlan{}, err
	}
	switch object.State {
	case store.PayloadReady:
	case store.PayloadReserved:
		return DownloadPlan{}, ErrNotReady
	case store.PayloadExpired, store.PayloadDeleted:
		return DownloadPlan{}, ErrExpired
	default:
		return DownloadPlan{}, ErrNotFound
	}
	if !object.ExpiresAt.After(now) {
		return DownloadPlan{}, ErrExpired
	}
	if object.UploadKey == "" {
		return DownloadPlan{}, fmt.Errorf("%w: object has no storage key", ErrConflict)
	}
	ttl, err := s.presignTTL(object.ExpiresAt, now)
	if err != nil {
		return DownloadPlan{}, err
	}
	url, err := s.presignGet(ctx, object.UploadKey, ttl)
	if err != nil {
		return DownloadPlan{}, err
	}
	return DownloadPlan{
		URL:       url,
		Headers:   map[string]string{},
		ExpiresAt: now.Add(ttl),
		Length:    object.Length,
		Digest:    append([]byte(nil), object.Digest...),
	}, nil
}

// Cancel fences one object in SQLite first, then settles the provider attempt.
// It returns nil only when the bytes are confirmed gone (and the charge was
// released exactly once) or a bounded cleanup retry is durably scheduled.
func (s *Service) Cancel(ctx context.Context, objectID string, now time.Time) error {
	if s == nil || s.store == nil {
		return fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := validateObjectID(objectID); err != nil {
		return err
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	if _, err := s.loadObject(ctx, objectID); err != nil {
		return err
	}
	// Fencing happens before any provider call: a concurrent Plan can no longer
	// sign the object and a racing Complete cannot be published.
	object, err := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: objectID}, now)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrNotFound
		}
		return fmt.Errorf("%w: cancellation was not recorded", ErrUnavailable)
	}
	if object.State == store.PayloadDeleted {
		return nil
	}
	if err := s.settleObject(ctx, object); err != nil {
		if retryErr := s.scheduleCleanupRetry(ctx, object); retryErr != nil {
			return retryErr
		}
		return nil
	}
	if _, err := s.store.MarkPayloadDeleted(ctx, objectID, s.now().UTC()); err != nil {
		if retryErr := s.scheduleCleanupRetry(ctx, object); retryErr != nil {
			return retryErr
		}
		return nil
	}
	return nil
}

// scheduleCleanupRetry keeps the row charged and durably schedules another
// cleanup attempt. It returns an error only when the retry could not be
// recorded, because then Cancel cannot honestly report a scheduled cleanup.
func (s *Service) scheduleCleanupRetry(ctx context.Context, object store.PayloadObject) error {
	// Cleanup attempts with an independent context: the caller's request may
	// already be cancelled, but the durable retry must still be recorded.
	markCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := s.store.MarkPayloadCleanupFailure(markCtx, object.ObjectID, s.now().UTC(), cleanupRetry(object.CleanupTries)); err != nil {
		return fmt.Errorf("%w: cleanup retry was not scheduled", ErrUnavailable)
	}
	return nil
}

// cleanupRetry is a bounded exponential backoff derived from the durable
// attempt count. It never exceeds one hour, so a broken provider keeps a
// charged object but is retried at a predictable rate.
func cleanupRetry(attempts int) time.Duration {
	retry := time.Minute
	for index := 0; index < attempts && retry < time.Hour; index++ {
		retry *= 2
	}
	if retry > time.Hour {
		retry = time.Hour
	}
	return retry
}

// settleObject drives one provider attempt to a confirmed terminal state:
// abort the multipart upload, wait for ListParts to become terminal, delete the
// completed key to settle a racing Complete, then verify absence. A nil return
// is the only state in which cleanup may mark the row deleted and release the
// charge.
func (s *Service) settleObject(ctx context.Context, object store.PayloadObject) error {
	if object.UploadKey == "" {
		return fmt.Errorf("%w: object has no storage key", ErrConflict)
	}
	if object.UploadID != "" {
		if err := s.abortUpload(ctx, object.UploadKey, object.UploadID); err != nil {
			return err
		}
		if err := s.awaitTerminalParts(ctx, object); err != nil {
			return err
		}
	}
	// Two delete/head rounds settle a Complete that raced the abort. The second
	// round only runs when the first deletion was not yet visible.
	for attempt := 0; attempt < 2; attempt++ {
		if err := s.deleteObject(ctx, object.UploadKey); err != nil {
			return err
		}
		_, found, err := s.headObject(ctx, object.UploadKey)
		if err != nil {
			return err
		}
		if !found {
			break
		}
		if attempt == 1 {
			return fmt.Errorf("%w: object still present after deletion", ErrUnavailable)
		}
	}
	if object.UploadID != "" {
		_, terminal, err := s.listUploadParts(ctx, object.UploadKey, object.UploadID)
		if err != nil {
			return err
		}
		if !terminal {
			return fmt.Errorf("%w: multipart upload is still listed", ErrUnavailable)
		}
	}
	return nil
}

// awaitTerminalParts repeats Abort/ListParts a bounded number of times. Some
// S3-compatible providers only hide the upload after a short delay; treating a
// still-listed part list as success would release the charge too early.
func (s *Service) awaitTerminalParts(ctx context.Context, object store.PayloadObject) error {
	for attempt := 0; attempt < 3; attempt++ {
		count, terminal, err := s.listUploadParts(ctx, object.UploadKey, object.UploadID)
		if err != nil {
			return err
		}
		if terminal || count == 0 {
			return nil
		}
		if err := s.abortUpload(ctx, object.UploadKey, object.UploadID); err != nil {
			return err
		}
		if attempt < 2 {
			if err := sleepContext(ctx, 25*time.Millisecond); err != nil {
				return fmt.Errorf("%w: cleanup interrupted", ErrUnavailable)
			}
		}
	}
	return fmt.Errorf("%w: multipart upload did not become terminal", ErrUnavailable)
}

func sleepContext(ctx context.Context, duration time.Duration) error {
	timer := time.NewTimer(duration)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

// Cleanup expires elapsed S3 objects, settles each claimed provider attempt and
// releases a charge exactly once. The shared objectcleanup pass owns quota and
// lease semantics; this method supplies the provider hook, the multipart sweep
// and the aggregate log.
func (s *Service) Cleanup(ctx context.Context) (CleanupResult, error) {
	result := CleanupResult{}
	if s == nil || s.store == nil {
		return result, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	now := s.now().UTC()
	scope := store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: s.destination}
	sweep, err := objectcleanup.Sweep(ctx, objectcleanup.Steps{
		Batch:     cleanupBatch,
		Lease:     cleanupLease,
		Retention: tombstoneRetention,
		Now:       s.now,
		PruneLeases: func(ctx context.Context, before time.Time, limit int) (int64, error) {
			return s.store.PruneStalePayloadReaderLeases(ctx, before, limit)
		},
		Expire: func(ctx context.Context, now time.Time, limit int) ([]store.PayloadObject, error) {
			return s.store.ExpirePayloads(ctx, scope, now, limit)
		},
		Claim: func(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.PayloadObject, error) {
			return s.store.ClaimPayloadCleanup(ctx, scope, now, limit, lease)
		},
		Delete: func(ctx context.Context, object store.PayloadObject) error {
			return s.settleObject(ctx, object)
		},
		MarkFailure: func(_ context.Context, object store.PayloadObject, _ time.Time) error {
			// The retry must be recorded even when the caller is cancelled.
			return s.scheduleCleanupRetry(context.Background(), object)
		},
		MarkDeleted: func(ctx context.Context, objectID string, now time.Time) (bool, error) {
			return s.store.MarkPayloadDeleted(ctx, objectID, now)
		},
		Tombstones: func(ctx context.Context, before time.Time, limit int) (int64, error) {
			return s.store.DeletePayloadTombstones(ctx, scope, before, limit)
		},
	})
	result.Expired = sweep.Expired
	result.Deleted = sweep.Deleted
	result.Failed = sweep.Failed
	result.ReclaimedBytes = sweep.ReclaimedBytes
	var errs []error
	if err != nil {
		errs = append(errs, fmt.Errorf("%w: cleanup pass", ErrUnavailable), err)
	}
	// Startup/periodic backstop: provider multipart uploads whose durable owner
	// is gone or expired are aborted instead of waiting for a provider
	// lifecycle rule. Throttled to multipartSweepInterval so idle cleanup ticks
	// do not burn ListMultipartUploads API calls every 30s.
	if s.shouldSweepIncompleteUploads(now) {
		swept, sweepErr := s.SweepIncompleteUploads(ctx, now)
		result.Swept = swept
		if sweepErr != nil {
			errs = append(errs, sweepErr)
		} else {
			s.markUploadSweep(now)
		}
	}
	if result.Expired > 0 || result.Deleted > 0 || result.Failed > 0 || result.Swept > 0 {
		// Aggregate counts only: no object id, key, URL or provider body.
		s.logger.Info("s3 payload cleanup pass",
			"expired", result.Expired,
			"deleted", result.Deleted,
			"failed", result.Failed,
			"swept_uploads", result.Swept,
			"reclaimed_bytes", result.ReclaimedBytes)
	}
	return result, errors.Join(errs...)
}

// Recover reconciles durable rows after a restart or a lost provider response:
// rows with a persisted provider upload id are checked against the provider,
// and stale reservations that never recorded an upload id are fenced without a
// provider query. It never releases quota: a matching completed object is
// published when the row still allows it, and everything else is fenced for
// confirmed cleanup.
func (s *Service) Recover(ctx context.Context) error {
	if s == nil || s.store == nil {
		return fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	now := s.now().UTC()
	var errs []error
	if _, err := s.store.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: s.destination}, now, cleanupBatch); err != nil {
		errs = append(errs, fmt.Errorf("%w: expiry pass failed", ErrUnavailable))
	}
	if _, err := s.SweepIncompleteUploads(ctx, now); err != nil {
		errs = append(errs, err)
	} else {
		s.markUploadSweep(now)
	}
	pending, err := s.store.S3PendingUploads(ctx, recoverBatch*recoverRounds)
	if err != nil {
		return fmt.Errorf("%w: reconciliation query failed", ErrUnavailable)
	}
	repairs := 0
	for _, object := range pending {
		head, found, err := s.headObject(ctx, object.UploadKey)
		if err != nil {
			errs = append(errs, err)
			continue
		}
		if found {
			if object.State == store.PayloadReserved && object.ExpiresAt.After(now) {
				// Publish only when the bytes the provider actually stores hash
				// to the reserved ciphertext digest. Upload-time custom metadata
				// is self-attested and is never content proof.
				verifyErr := s.verifyStoredObject(ctx, object, head)
				if verifyErr == nil {
					if _, err := s.confirmObject(ctx, object, now); err == nil {
						repairs++
						continue
					} else {
						errs = append(errs, err)
						continue
					}
				}
				if !errors.Is(verifyErr, ErrFailed) {
					// Stored bytes could not be read or the provider failed; keep
					// the reservation pending for a later reconciliation rather
					// than deleting on an unproven outcome.
					errs = append(errs, verifyErr)
					continue
				}
			}
			// Expired, wrong-length or wrong-content completed bytes must be
			// deleted, not published.
			s.scheduleCleanup(object.ObjectID)
			continue
		}
		if object.State != store.PayloadReserved {
			// Cleanup owns expired rows.
			continue
		}
		if s.uploadDeadline(object).After(now) {
			// The upload window is still open. For a prepared S3 upload the row's
			// updated_at is written once when the provider upload id is recorded
			// and direct part PUTs never advance it, so the fence must cover the
			// presigned part grant lifetime as well as the configured upload
			// timeout; otherwise a slow legitimate multi-part upload would be
			// fenced while its grants are still valid.
			continue
		}
		// A stale reservation without a visible object cannot become ready.
		// Expire it so cleanup aborts the attempt and releases only after proof.
		if _, err := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: object.ObjectID}, now); err != nil {
			errs = append(errs, fmt.Errorf("%w: stale reservation was not fenced", ErrUnavailable))
			continue
		}
		repairs++
	}
	// A reservation whose provider upload id was never persisted (a crash
	// between the durable admission and SetPayloadUploadID, or a failed cleanup
	// write after a provider create rejection) has no multipart upload for the
	// provider pass to settle. Once its upload window elapsed it is still stale:
	// fence it so cleanup can release the charge and the active upload slot
	// instead of holding both until the object's retention deadline.
	unprepared, err := s.store.S3UnpreparedReservations(ctx, now.Add(-s.config.UploadTimeout), recoverBatch*recoverRounds)
	if err != nil {
		errs = append(errs, fmt.Errorf("%w: unprepared reservation query failed", ErrUnavailable))
	} else {
		for _, object := range unprepared {
			if _, err := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: object.ObjectID}, now); err != nil {
				errs = append(errs, fmt.Errorf("%w: stale reservation was not fenced", ErrUnavailable))
				continue
			}
			repairs++
		}
	}
	if repairs > 0 {
		s.logger.Info("s3 payload recovered", "repairs", repairs)
	}
	return errors.Join(errs...)
}

// uploadDeadline is the earliest instant Recover may fence a reserved S3 row
// that has a recorded provider upload id. The reservation's updated_at marks
// when the upload was prepared; grants issued for its parts stay valid for
// min(PresignTTL, remaining object lifetime), while direct part PUTs to the
// provider do not touch SQLite. The effective deadline therefore covers both
// the configured upload timeout and the full configured grant window, clamped
// by the object's own expiry. Rows without an upload id never issued grants and
// keep the plain UploadTimeout fence in the unprepared query.
func (s *Service) uploadDeadline(object store.PayloadObject) time.Time {
	deadline := object.UpdatedAt.Add(s.config.UploadTimeout)
	grantDeadline := object.UpdatedAt.Add(s.config.PresignTTL)
	if grantDeadline.After(object.ExpiresAt) {
		grantDeadline = object.ExpiresAt
	}
	if grantDeadline.After(deadline) {
		deadline = grantDeadline
	}
	return deadline
}

func (s *Service) shouldSweepIncompleteUploads(now time.Time) bool {
	s.sweepMu.Lock()
	defer s.sweepMu.Unlock()
	return s.lastUploadSweep.IsZero() || !now.Before(s.lastUploadSweep.Add(multipartSweepInterval))
}

func (s *Service) markUploadSweep(now time.Time) {
	s.sweepMu.Lock()
	s.lastUploadSweep = now
	s.sweepMu.Unlock()
}
