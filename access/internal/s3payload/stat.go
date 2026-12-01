package s3payload

import (
	"context"
	"fmt"
	"time"

	"github.com/whalerein/whalerein/access/internal/store"
)

// Stat reports whether the provider object still exists and its exact length.
// It reads only provider metadata through HeadObject: no download plan, no
// presigned URL and no object body is created or returned.
func (s *Service) Stat(ctx context.Context, objectID string, now time.Time) (int64, bool, error) {
	if s == nil || s.store == nil {
		return 0, false, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := validateObjectID(objectID); err != nil {
		return 0, false, err
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	object, err := s.loadObject(ctx, objectID)
	if err != nil {
		return 0, false, err
	}
	// Only a published, unexpired row carries a readable reference. A reserved
	// or expired row is a miss even if a racing provider object still exists.
	if object.State != store.PayloadReady || !object.ExpiresAt.After(now) {
		return 0, false, nil
	}
	if object.UploadKey == "" {
		return 0, false, fmt.Errorf("%w: object has no provider key", ErrConflict)
	}
	return s.headObject(ctx, object.UploadKey)
}
