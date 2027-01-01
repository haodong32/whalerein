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
	if err := s.verifyStoredObject(ctx, object, head); err != nil {
		if errors.Is(err, ErrFailed) {
			s.scheduleCleanup(object.ObjectID)
			return store.PayloadObject{}, err
		}
		return store.PayloadObject{}, ambiguousError("verify completed object")
	}
	return s.confirmObject(ctx, object, now)
}

// confirmCompleted verifies a successful completion before publication. The
// provider receipt is not trusted for length or content: HeadObject supplies
// the provider's length answer and the actual stored bytes are streamed and
// hashed before publication.
func (s *Service) confirmCompleted(ctx context.Context, object store.PayloadObject, now time.Time) (store.PayloadObject, error) {
	head, found, err := s.headObject(ctx, object.UploadKey)
	if err != nil || !found {
		// The completion succeeded, so absence here is a consistency question,
		// not a definitive failure. Preserve the reservation and reconcile.
		return store.PayloadObject{}, ambiguousError("verify completed object")
	}
	if err := s.verifyStoredObject(ctx, object, head); err != nil {
		if errors.Is(err, ErrFailed) {
			s.scheduleCleanup(object.ObjectID)
			return store.PayloadObject{}, err
		}
		return store.PayloadObject{}, ambiguousError("verify completed object")
	}
	return s.confirmObject(ctx, object, now)
}

// verifyStoredObject proves that the bytes the provider actually stores are the
// reserved ciphertext: it streams the object body and requires its exact
// length and SHA-256 to match the reservation. Access-written custom metadata
// and provider ETags are not content evidence. A proven mismatch returns
// ErrFailed (definitive, fence cleanup); a read/transport failure returns
// ErrUnavailable so callers keep the reservation pending for reconciliation.
func (s *Service) verifyStoredObject(ctx context.Context, object store.PayloadObject, head providerHead) error {
	if head.Length != object.Length {
		return fmt.Errorf("%w: %w", ErrFailed, ErrLengthMismatch)
	}
	length, digest, etag, err := s.storedObjectDigest(ctx, object.UploadKey, object.Length)
	if err != nil {
		if classifyProviderError(err) == providerNotFound {
			return fmt.Errorf("%w: provider object disappeared during content verification", ErrUnavailable)
		}
		return unavailableError("read stored object", err)
	}
	if err := matchStoredContent(object, head, length, digest); err != nil {
		return err
	}
	s.rememberVerifiedContent(object.UploadKey, etag, length, digest)
	return nil
}

// matchStoredContent is the pure decision behind verifyStoredObject.
func matchStoredContent(object store.PayloadObject, head providerHead, storedLength int64, storedDigest []byte) error {
	if head.Length != object.Length || storedLength != object.Length {
		return fmt.Errorf("%w: %w", ErrFailed, ErrLengthMismatch)
	}
	if len(storedDigest) == 0 {
		return fmt.Errorf("%w: provider stored content has no digest", ErrFailed)
	}
	if !bytes.Equal(storedDigest, object.Digest) {
		return fmt.Errorf("%w: stored ciphertext digest does not match the reservation", ErrFailed)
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
