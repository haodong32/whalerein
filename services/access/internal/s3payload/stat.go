package s3payload

import (
	"context"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Stat reports whether the provider object still exists and its exact length.
// It reads only provider metadata through HeadObject: no download plan, no
// presigned URL and no object body is created or returned.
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
	if err != nil || !found {
		return ObjectStat{}, err
	}
	return ObjectStat{Length: head.Length, Found: true, SHA256: head.Digest}, nil
}
