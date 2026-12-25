package s3payload

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Reserve persists the S3 reservation and freezes the part manifest before any
// provider call, then creates exactly one multipart upload and presigns every
// part. A provider failure after the row exists leaves the row charged and
// durably scheduled for cleanup; it never returns a grant or a publication.
func (s *Service) Reserve(ctx context.Context, in ReserveInput, parts []PartIntent, limits store.PayloadLimits) (store.PayloadObject, []PartGrant, error) {
	if s == nil || s.store == nil {
		return store.PayloadObject{}, nil, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := s.validateReserve(in, parts, limits); err != nil {
		return store.PayloadObject{}, nil, err
	}
	manifest, err := encodePartManifest(parts, in.Length)
	if err != nil {
		return store.PayloadObject{}, nil, err
	}
	reserved := in.ReservedBytes
	if reserved == 0 {
		reserved = in.Length
	}
	uploadKey := s.objectKey(in.ObjectID)
	admission, err := s.store.ReservePayload(ctx, store.PayloadReservation{
		ObjectID:                   in.ObjectID,
		NodeID:                     in.NodeID,
		OwnerID:                    in.OwnerID,
		HostID:                     in.HostID,
		DeviceID:                   in.DeviceID,
		AppSession:                 in.AppSession,
		ChannelID:                  in.ChannelID,
		RequestID:                  in.RequestID,
		MessageID:                  in.MessageID,
		EventID:                    in.EventID,
		Purpose:                    in.Purpose,
		PartID:                     in.PartID,
		Length:                     in.Length,
		ReservedBytes:              reserved,
		Digest:                     in.Digest,
		ExpiresAt:                  in.ExpiresAt.UTC(),
		GrantGeneration:            in.GrantGeneration,
		RevocationGeneration:       in.RevocationGeneration,
		DeviceRevocationGeneration: in.DeviceRevocationGeneration,
		EnrollmentGeneration:       in.EnrollmentGeneration,
		ConnectionRef:              in.ConnectionRef,
		AttachmentScope:            in.AttachmentScope,
		AttachmentFenceGeneration:  in.AttachmentFenceGeneration,
		Backend:                    store.ObjectBackendS3,
		UploadKey:                  uploadKey,
		Destination:                s.destination,
		PartManifest:               manifest,
	}, limits)
	if err != nil {
		// SQLite reports a primary-key collision as ErrConflict, while the
		// historical PostgreSQL path reports ErrPayloadDuplicate. Both mean the
		// same admission refusal here; nothing reached the provider either way.
		if errors.Is(err, store.ErrPayloadDuplicate) || errors.Is(err, store.ErrConflict) {
			return store.PayloadObject{}, nil, fmt.Errorf("%w", ErrDuplicate)
		}
		return store.PayloadObject{}, nil, fmt.Errorf("%w: reservation failed: %w", ErrUnavailable, err)
	}
	if admission.Reason != "" {
		switch admission.Reason {
		case store.PayloadRefusedSize:
			return store.PayloadObject{}, nil, fmt.Errorf("%w: %d bytes", ErrTooLarge, in.Length)
		case store.PayloadRefusedQuota:
			return store.PayloadObject{}, nil, fmt.Errorf("%w: host limit reached", ErrQuota)
		default:
			return store.PayloadObject{}, nil, fmt.Errorf("%w: node limit reached", ErrCapacity)
		}
	}
	object := admission.Object

	uploadID, err := s.createUpload(ctx, uploadKey, in.Digest)
	if err != nil {
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, nil, err
	}
	updated, err := s.store.SetPayloadUploadID(ctx, object.ObjectID, uploadID, s.now().UTC())
	if err != nil {
		// The row is durable but the provider identity is not. Abort directly so
		// no multipart attempt survives; cleanup can still settle the key.
		s.abortBestEffort(uploadKey, uploadID)
		s.scheduleCleanup(object.ObjectID)
		return store.PayloadObject{}, nil, fmt.Errorf("%w: upload identity was not recorded", ErrUnavailable)
	}
	object = updated

	grants := make([]PartGrant, len(parts))
	for index, part := range parts {
		// Provider work (upload creation and earlier presigns) consumes the
		// reservation lifetime. Recompute the bound immediately before this
		// grant so neither the signed URL nor the reported expiry can outlive
		// the object when the object deadline is the shorter limit.
		issuedAt := s.now().UTC()
		ttl, ttlErr := s.presignTTL(object.ExpiresAt, issuedAt)
		if ttlErr != nil {
			s.abortBestEffort(uploadKey, uploadID)
			s.scheduleCleanup(object.ObjectID)
			return store.PayloadObject{}, nil, ttlErr
		}
		grant, presignErr := s.presignPart(ctx, uploadKey, uploadID, part, ttl, issuedAt)
		if presignErr != nil {
			s.abortBestEffort(uploadKey, uploadID)
			s.scheduleCleanup(object.ObjectID)
			return store.PayloadObject{}, nil, presignErr
		}
		grants[index] = grant
	}
	return object, grants, nil
}

// scheduleCleanup fences a failed preparation and makes the row eligible for
// the next cleanup pass. The row stays charged: only a confirmed provider
// deletion may release it.
func (s *Service) scheduleCleanup(objectID string) {
	if objectID == "" {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if _, err := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: objectID}, s.now().UTC()); err != nil {
		s.logger.Warn("s3 payload cleanup scheduling failed", "error", "store unavailable")
	}
}

// abortBestEffort aborts a known provider upload with an independent context.
// It is used on preparation failures where the caller's context may already be
// canceled; any remaining uncertainty is handled by cleanup.
func (s *Service) abortBestEffort(key, uploadID string) {
	if uploadID == "" {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), s.config.UploadTimeout)
	defer cancel()
	if err := s.abortUpload(ctx, key, uploadID); err != nil {
		s.logger.Warn("s3 payload abort failed", "error", "provider unavailable")
	}
}
