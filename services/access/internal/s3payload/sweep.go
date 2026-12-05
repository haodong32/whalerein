package s3payload

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

const (
	// multipartSweepPageSize bounds one ListMultipartUploads page.
	multipartSweepPageSize = 1000
	// multipartSweepPages bounds one sweep pass. A larger backlog is handled by
	// the next scheduled pass instead of an unbounded provider walk.
	multipartSweepPages = 10
)

// SweepIncompleteUploads aborts provider multipart uploads older than the
// configured upload timeout that no live reservation owns. This is the backstop
// for a crash between provider create and the durable upload-id write, or for a
// provider that accepted parts before a Host disappeared. Uploads that a live
// reserved row still owns are left to Finish/Cleanup, which have the exact
// manifest.
func (s *Service) SweepIncompleteUploads(ctx context.Context, now time.Time) (int, error) {
	if s == nil || s.store == nil {
		return 0, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if now.IsZero() {
		now = s.now().UTC()
	} else {
		now = now.UTC()
	}
	cutoff := now.Add(-s.config.UploadTimeout)
	live, err := s.liveUploadIDs(ctx)
	if err != nil {
		return 0, err
	}
	var errs []error
	swept := 0
	keyMarker, uploadMarker := "", ""
	for page := 0; page < multipartSweepPages; page++ {
		out, err := s.listMultipartUploads(ctx, keyMarker, uploadMarker)
		if err != nil {
			errs = append(errs, err)
			break
		}
		for _, upload := range out.Uploads {
			if upload.Key == nil || upload.UploadId == nil || upload.Initiated == nil {
				continue
			}
			if upload.Initiated.After(cutoff) || live[*upload.UploadId] {
				continue
			}
			if err := s.abortUpload(ctx, *upload.Key, *upload.UploadId); err != nil {
				errs = append(errs, err)
				continue
			}
			swept++
		}
		if out.IsTruncated == nil || !*out.IsTruncated {
			break
		}
		keyMarker = aws.ToString(out.NextKeyMarker)
		uploadMarker = aws.ToString(out.NextUploadIdMarker)
		if keyMarker == "" && uploadMarker == "" {
			break
		}
	}
	if swept > 0 {
		s.logger.Info("s3 incomplete multipart uploads aborted", "count", swept)
	}
	return swept, errors.Join(errs...)
}

// liveUploadIDs reads the reservations that may still be uploading. Only a
// reserved, unexpired row protects its provider upload; an expired row is
// owned by cleanup and is eligible for the age sweep.
func (s *Service) liveUploadIDs(ctx context.Context) (map[string]bool, error) {
	rows, err := s.store.S3PendingUploads(ctx, recoverBatch*recoverRounds)
	if err != nil {
		return nil, fmt.Errorf("%w: upload sweep query failed", ErrUnavailable)
	}
	now := s.now().UTC()
	live := make(map[string]bool, len(rows))
	for _, object := range rows {
		if object.UploadID == "" || object.State != store.PayloadReserved || !object.ExpiresAt.After(now) {
			continue
		}
		live[object.UploadID] = true
	}
	return live, nil
}

// listMultipartUploads performs one bounded provider page.
func (s *Service) listMultipartUploads(ctx context.Context, keyMarker, uploadMarker string) (*s3.ListMultipartUploadsOutput, error) {
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	input := &s3.ListMultipartUploadsInput{
		Bucket:         aws.String(s.config.Bucket),
		MaxUploads:     aws.Int32(multipartSweepPageSize),
		KeyMarker:      aws.String(keyMarker),
		UploadIdMarker: aws.String(uploadMarker),
	}
	if s.config.Prefix != "" {
		input.Prefix = aws.String(s.config.Prefix + "/")
	}
	out, err := s.client.ListMultipartUploads(callCtx, input)
	if err != nil {
		return nil, unavailableError("list multipart uploads", err)
	}
	if out == nil {
		return nil, fmt.Errorf("%w: list multipart uploads returned no result", ErrUnavailable)
	}
	return out, nil
}
