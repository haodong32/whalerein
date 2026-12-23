package s3payload

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Finish validates the receiver's part receipt against the frozen manifest,
// completes the multipart upload at the provider and only publishes the row
// after HeadObject proves the exact ciphertext length.
//
// Outcomes:
//   - confirmed: row is ready and a publication receipt is returned;
//   - pending: the provider may have applied the completion but Access could
//     not prove it. The row stays reserved and charged; Recover or a retry
//     reconciles it without inventing a ready object;
//   - failed: the provider definitively rejected the attempt. The row is
//     fenced for cleanup and its charge is released only after confirmed
//     deletion.
func (s *Service) Finish(ctx context.Context, objectID string, parts []PartResult, now time.Time) (store.PayloadObject, error) {
	if s == nil || s.store == nil {
		return store.PayloadObject{}, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := validateObjectID(objectID); err != nil {
		return store.PayloadObject{}, err
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	object, err := s.loadObject(ctx, objectID)
	if err != nil {
		return store.PayloadObject{}, err
	}
	manifest, err := decodePartManifest(object.PartManifest)
	if err != nil {
		return store.PayloadObject{}, err
	}
	if err := matchPartResults(manifest, parts); err != nil {
		return store.PayloadObject{}, err
	}
	switch object.State {
	case store.PayloadReady:
		// A repeated Finish after a durable confirmation is idempotent and must
		// not touch the provider again.
		if !object.ExpiresAt.After(now) {
			return store.PayloadObject{}, ErrExpired
		}
		return object, nil
	case store.PayloadReserved:
	case store.PayloadExpired, store.PayloadDeleted:
		return store.PayloadObject{}, ErrExpired
	default:
		return store.PayloadObject{}, ErrNotReady
	}
	if object.UploadID == "" || object.UploadKey == "" {
		return store.PayloadObject{}, fmt.Errorf("%w: reservation has no upload identity", ErrConflict)
	}
	if !object.ExpiresAt.After(now) {
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, ErrExpired
	}

	completeErr := s.completeUpload(ctx, object.UploadKey, object.UploadID, parts)
	if completeErr != nil {
		switch classifyProviderError(completeErr) {
		case providerAmbiguous:
			// Keep reserved and charged and never publish from a guess. Abort
			// promptly with an independent context: if the completion actually
			// applied the abort answers NoSuchUpload, and if it did not, the
			// multipart parts no longer linger. A later retry or Recover still
			// reconciles the key.
			s.abortBestEffort(object.UploadKey, object.UploadID)
			return store.PayloadObject{}, ambiguousError("complete multipart upload")
		case providerNotFound:
			// A retry after a lost response commonly lands here: the first
			// completion consumed the upload id. Publish only if the exact
			// object is now visible; otherwise the attempt is definitively gone.
			return s.reconcileAfterMissingUpload(ctx, object, now)
		default:
			// A definitive rejection has no readable object; abort now instead
			// of waiting for the cleanup worker.
			s.abortBestEffort(object.UploadKey, object.UploadID)
			s.scheduleCleanup(object.ObjectID)
			return store.PayloadObject{}, definitiveError("complete multipart upload", completeErr)
		}
	}
	return s.confirmCompleted(ctx, object, now)
}

// reconcileAfterMissingUpload distinguishes a retry after an ambiguous earlier
// completion from an upload that genuinely vanished. Only an exact provider
// object can be published.
func (s *Service) reconcileAfterMissingUpload(ctx context.Context, object store.PayloadObject, now time.Time) (store.PayloadObject, error) {
	head, found, err := s.headObject(ctx, object.UploadKey)
	if err != nil {
		return store.PayloadObject{}, ambiguousError("verify completed object")
	}
	if !found {
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, fmt.Errorf("%w: multipart upload no longer exists", ErrFailed)
	}
	if err := verifyProviderContent(object, head); err != nil {
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, err
	}
	return s.confirmObject(ctx, object, now)
}

// confirmCompleted verifies a successful completion before publication. The
// provider receipt is not trusted for length: only HeadObject decides.
func (s *Service) confirmCompleted(ctx context.Context, object store.PayloadObject, now time.Time) (store.PayloadObject, error) {
	head, found, err := s.headObject(ctx, object.UploadKey)
	if err != nil || !found {
		// The completion succeeded, so absence here is a consistency question,
		// not a definitive failure. Preserve the reservation and reconcile.
		return store.PayloadObject{}, ambiguousError("verify completed object")
	}
	if err := verifyProviderContent(object, head); err != nil {
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, err
	}
	return s.confirmObject(ctx, object, now)
}

// verifyProviderContent requires the provider to prove both the reserved
// length and the reserved ciphertext digest. A provider without digest
// metadata cannot prove content and is rejected rather than published.
func verifyProviderContent(object store.PayloadObject, head providerHead) error {
	if head.Length != object.Length {
		return fmt.Errorf("%w: %w", ErrFailed, ErrLengthMismatch)
	}
	if len(head.Digest) == 0 {
		return fmt.Errorf("%w: provider has no content digest", ErrFailed)
	}
	if !bytes.Equal(head.Digest, object.Digest) {
		return fmt.Errorf("%w: provider content digest does not match the reservation", ErrFailed)
	}
	return nil
}

// confirmObject durably publishes one verified object. A concurrent Finish,
// Stager completion or Recover confirmation is idempotent once the stored row
// is ready and still matches; any other store error after the provider object
// is complete is pending, never failed: the bytes exist and reconciliation can
// confirm the row without another provider call.
func (s *Service) confirmObject(ctx context.Context, object store.PayloadObject, now time.Time) (store.PayloadObject, error) {
	ready, err := s.store.ConfirmPayloadReady(ctx, object.ObjectID, object.Length, object.Digest, now)
	if err == nil {
		return ready, nil
	}
	if !errors.Is(err, store.ErrNotFound) {
		return store.PayloadObject{}, fmt.Errorf("%w: ready confirmation unavailable", ErrPending)
	}
	// A concurrent Finish, Stager completion or Recover pass can publish the
	// exact verified object before this confirmation runs. That is an
	// idempotent success, not an expiry fence: only a ready row that is still
	// unexpired and matches this object proves publication succeeded. A row
	// that is absent, expired, deleted or still reserved keeps the old
	// fail-closed outcome so cleanup owns the provider bytes.
	current, loadErr := s.store.GetPayload(ctx, object.ObjectID)
	if loadErr != nil {
		if errors.Is(loadErr, store.ErrNotFound) {
			return store.PayloadObject{}, ErrExpired
		}
		return store.PayloadObject{}, fmt.Errorf("%w: ready confirmation unavailable", ErrPending)
	}
	if current.State == store.PayloadReady {
		if !current.ExpiresAt.After(now) {
			return store.PayloadObject{}, ErrExpired
		}
		if current.Length == object.Length && bytes.Equal(current.Digest, object.Digest) {
			return current, nil
		}
		return store.PayloadObject{}, fmt.Errorf("%w: ready object does not match the verified content", ErrConflict)
	}
	if current.State == store.PayloadReserved && current.ExpiresAt.After(now) {
		// The row is still admissible but the atomic confirmation did not
		// apply; leave it reserved and charged for retry or recovery.
		return store.PayloadObject{}, fmt.Errorf("%w: ready confirmation unavailable", ErrPending)
	}
	return store.PayloadObject{}, ErrExpired
}

func (s *Service) loadObject(ctx context.Context, objectID string) (store.PayloadObject, error) {
	object, err := s.store.GetPayload(ctx, objectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return store.PayloadObject{}, ErrNotFound
		}
		return store.PayloadObject{}, fmt.Errorf("%w: metadata unavailable", ErrUnavailable)
	}
	if err := s.ownsObject(object); err != nil {
		return store.PayloadObject{}, err
	}
	return object, nil
}
