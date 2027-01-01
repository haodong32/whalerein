package s3payload

import (
	"context"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Stat reports whether the provider object still exists, its exact stored
// length and the SHA-256 of the bytes actually stored by the provider. When a
// prior Finish, Recover or Stat in this process already stream-hashed the
// exact (key, ETag, length) tuple, HeadObject suffices without re-downloading
// the ciphertext. On a cold cache, ETag change, length change or missing ETag,
// Stat streams the object internally to hash it: no download plan, no
// presigned URL and no object body is returned to the caller. Provider
// metadata written by Access is self-attested and is not accepted as content
// proof.
func (s *Service) Stat(ctx context.Context, objectID string, now time.Time) (ObjectStat, error) {
	if s == nil || s.store == nil {
		return ObjectStat{}, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := validateObjectID(objectID); err != nil {
		return ObjectStat{}, err
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	object, err := s.loadObject(ctx, objectID)
	if err != nil {
		return ObjectStat{}, err
	}
	// Only a published, unexpired row carries a readable reference. A reserved
	// or expired row is a miss even if a racing provider object still exists.
	if object.State != store.PayloadReady || !object.ExpiresAt.After(now) {
		return ObjectStat{}, nil
	}
	if object.UploadKey == "" {
		return ObjectStat{}, fmt.Errorf("%w: object has no provider key", ErrConflict)
	}
	head, found, err := s.headObject(ctx, object.UploadKey)
	if err != nil {
		return ObjectStat{}, err
	}
	if !found {
		s.forgetVerifiedContent(object.UploadKey)
		return ObjectStat{}, nil
	}
	if digest, ok := s.lookupVerifiedContent(object.UploadKey, head.ETag, head.Length); ok {
		return ObjectStat{Length: head.Length, Found: true, SHA256: digest}, nil
	}
	length, digest, etag, err := s.storedObjectDigest(ctx, object.UploadKey, object.Length)
	if err != nil {
		if classifyProviderError(err) == providerNotFound {
			s.forgetVerifiedContent(object.UploadKey)
			return ObjectStat{}, nil
		}
		return ObjectStat{}, unavailableError("read stored object", err)
	}
	if length == head.Length {
		s.rememberVerifiedContent(object.UploadKey, etag, length, digest)
	}
	return ObjectStat{Length: length, Found: true, SHA256: digest}, nil
}
