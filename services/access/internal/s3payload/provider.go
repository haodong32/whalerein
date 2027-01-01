package s3payload

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"regexp"
	"strings"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	s3types "github.com/aws/aws-sdk-go-v2/service/s3/types"
	"github.com/aws/smithy-go"
	smithyhttp "github.com/aws/smithy-go/transport/http"
)

// providerOutcome classifies a provider error by what the durable state may do.
// Only a definitive rejection may abandon an upload; a timeout, a 5xx or any
// unreadable transport failure is ambiguous and stays pending.
type providerOutcome int

const (
	providerOK providerOutcome = iota
	providerAmbiguous
	providerNotFound
	providerDefinitive
)

var providerCodePattern = regexp.MustCompile(`^[A-Za-z0-9_.-]{1,64}$`)

// classifyProviderError never returns text. It only reads the structured parts
// the SDK exposes so a misbehaving provider cannot inject private material into
// a caller-visible error.
func classifyProviderError(err error) providerOutcome {
	if err == nil {
		return providerOK
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return providerAmbiguous
	}
	var apiErr smithy.APIError
	if errors.As(err, &apiErr) {
		switch apiErr.ErrorCode() {
		case "NoSuchUpload", "NoSuchKey", "NotFound", "404":
			return providerNotFound
		}
	}
	var responseErr *smithyhttp.ResponseError
	if errors.As(err, &responseErr) {
		status := responseErr.HTTPStatusCode()
		switch {
		case status == 404:
			return providerNotFound
		case status == 408, status == 429, status >= 500:
			return providerAmbiguous
		case status >= 400:
			return providerDefinitive
		}
	}
	// A transport error with no HTTP response is ambiguous by definition: the
	// provider may have applied the change before the connection failed.
	return providerAmbiguous
}

// providerCode returns a short, sanitized provider code for diagnostics. It is
// never used to make a lifecycle decision.
func providerCode(err error) string {
	var apiErr smithy.APIError
	if errors.As(err, &apiErr) {
		if code := apiErr.ErrorCode(); providerCodePattern.MatchString(code) {
			return code
		}
	}
	return "provider_error"
}

func unavailableError(operation string, err error) error {
	return fmt.Errorf("%w: %s failed (%s)", ErrUnavailable, operation, providerCode(err))
}

func ambiguousError(operation string) error {
	return fmt.Errorf("%w: %s outcome is unknown", ErrPending, operation)
}

func definitiveError(operation string, err error) error {
	return fmt.Errorf("%w: %s rejected (%s)", ErrFailed, operation, providerCode(err))
}

// createUpload creates exactly one multipart upload for the reserved key. The
// reserved ciphertext digest is still recorded as provider metadata for
// operator visibility and backward compatibility, but it is self-attested by
// Access at creation and is never used as content evidence: verification
// streams and hashes the actual stored bytes.
func (s *Service) createUpload(ctx context.Context, key string, digest []byte) (string, error) {
	callCtx, cancel := s.providerContext(ctx, s.config.UploadTimeout)
	defer cancel()
	out, err := s.client.CreateMultipartUpload(callCtx, &s3.CreateMultipartUploadInput{
		Bucket:   aws.String(s.config.Bucket),
		Key:      aws.String(key),
		Metadata: map[string]string{digestMetadataKey: hex.EncodeToString(digest)},
	})
	if err != nil {
		return "", unavailableError("create multipart upload", err)
	}
	if out == nil || out.UploadId == nil || *out.UploadId == "" {
		return "", fmt.Errorf("%w: create multipart upload returned no id", ErrUnavailable)
	}
	return *out.UploadId, nil
}

// presignPart signs the exact length and MD5 the receiver declared. The fake
// provider verifies both, and a real provider rejects altered headers.
// issuedAt is the clock sample the TTL was computed from; the reported expiry
// is anchored to it rather than to the post-signing clock so the grant never
// advertises more lifetime than the object reservation holds.
func (s *Service) presignPart(ctx context.Context, key, uploadID string, part PartIntent, ttl time.Duration, issuedAt time.Time) (PartGrant, error) {
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	md5 := base64.StdEncoding.EncodeToString(part.MD5)
	out, err := s.presigner.PresignUploadPart(callCtx, &s3.UploadPartInput{
		Bucket:        aws.String(s.config.Bucket),
		Key:           aws.String(key),
		UploadId:      aws.String(uploadID),
		PartNumber:    aws.Int32(int32(part.Number)),
		ContentLength: aws.Int64(part.Bytes),
		ContentMD5:    aws.String(md5),
	}, func(options *s3.PresignOptions) { options.Expires = ttl })
	if err != nil {
		return PartGrant{}, unavailableError("presign upload part", err)
	}
	if out == nil || out.URL == "" {
		return PartGrant{}, fmt.Errorf("%w: presign upload part returned no url", ErrUnavailable)
	}
	if err := s.validateProviderURL(out.URL); err != nil {
		return PartGrant{}, err
	}
	return PartGrant{
		Number: part.Number,
		Bytes:  part.Bytes,
		MD5:    append([]byte(nil), part.MD5...),
		URL:    out.URL,
		Headers: map[string]string{
			"Content-Length": formatInt64(part.Bytes),
			"Content-MD5":    md5,
		},
		ExpiresAt: issuedAt.Add(ttl),
	}, nil
}

// completeUpload submits the manifest order. The provider may reject the part
// list; the caller decides whether that is definitive or ambiguous.
func (s *Service) completeUpload(ctx context.Context, objectKey, uploadID string, parts []PartResult) error {
	completed := make([]s3types.CompletedPart, len(parts))
	for index, part := range parts {
		completed[index] = s3types.CompletedPart{
			ETag:       aws.String(part.ETag),
			PartNumber: aws.Int32(int32(part.Number)),
		}
	}
	callCtx, cancel := s.providerContext(ctx, s.config.UploadTimeout)
	defer cancel()
	_, err := s.client.CompleteMultipartUpload(callCtx, &s3.CompleteMultipartUploadInput{
		Bucket:          aws.String(s.config.Bucket),
		Key:             aws.String(objectKey),
		UploadId:        aws.String(uploadID),
		MultipartUpload: &s3types.CompletedMultipartUpload{Parts: completed},
	})
	if err != nil {
		return err
	}
	return nil
}

// providerHead is what HeadObject reports about one object. Length is the
// provider-reported size; ETag identifies the immutable stored object version
// for in-process verified-content caching; Digest is the self-attested custom
// metadata Access wrote at upload creation and is informational only, never
// content proof.
type providerHead struct {
	Length int64
	ETag   string
	// Digest is the upload-time custom metadata. Treat as untrusted/self-reported.
	Digest []byte
}

// headObject reports the provider object length and upload-time custom metadata.
// found=false is a definitive absence (404); an error is an unreadable or
// ambiguous outcome. It is an existence/length probe only: content proof comes
// from storedObjectDigest.
func (s *Service) headObject(ctx context.Context, key string) (providerHead, bool, error) {
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	out, err := s.client.HeadObject(callCtx, &s3.HeadObjectInput{
		Bucket: aws.String(s.config.Bucket),
		Key:    aws.String(key),
	})
	if err != nil {
		switch classifyProviderError(err) {
		case providerNotFound:
			return providerHead{}, false, nil
		default:
			return providerHead{}, false, unavailableError("head object", err)
		}
	}
	if out == nil || out.ContentLength == nil {
		return providerHead{}, false, fmt.Errorf("%w: head object returned no length", ErrUnavailable)
	}
	return providerHead{
		Length: *out.ContentLength,
		ETag:   strings.TrimSpace(aws.ToString(out.ETag)),
		Digest: metadataDigest(out.Metadata),
	}, true, nil
}

// storedObjectDigest streams the actual stored bytes of one provider object and
// returns their exact byte length (bounded to one byte past expectedLength),
// SHA-256 digest, and the response ETag of the exact version hashed. It uses
// the larger of ReadTimeout and UploadTimeout so large ciphertext bodies do
// not time out under the short metadata-read budget.
func (s *Service) storedObjectDigest(ctx context.Context, key string, expectedLength int64) (int64, []byte, string, error) {
	timeout := s.config.ReadTimeout
	if s.config.UploadTimeout > timeout {
		timeout = s.config.UploadTimeout
	}
	callCtx, cancel := s.providerContext(ctx, timeout)
	defer cancel()
	out, err := s.client.GetObject(callCtx, &s3.GetObjectInput{
		Bucket: aws.String(s.config.Bucket),
		Key:    aws.String(key),
	})
	if err != nil {
		return 0, nil, "", err
	}
	if out.Body == nil {
		return 0, nil, "", fmt.Errorf("%w: get object returned no body", ErrUnavailable)
	}
	defer func() { _ = out.Body.Close() }()
	limit := expectedLength + 1
	if limit <= 0 {
		limit = 1
	}
	hasher := sha256.New()
	length, err := io.Copy(hasher, io.LimitReader(out.Body, limit))
	if err != nil {
		return 0, nil, "", err
	}
	return length, hasher.Sum(nil), strings.TrimSpace(aws.ToString(out.ETag)), nil
}

// metadataDigest decodes the ciphertext digest from provider metadata. It
// accepts every provider spelling of the same key and requires a full SHA-256;
// anything malformed is treated as absent so verification fails closed.
func metadataDigest(metadata map[string]string) []byte {
	for name, value := range metadata {
		lower := strings.ToLower(strings.TrimSpace(name))
		if lower != digestMetadataKey && lower != "x-cos-meta-"+digestMetadataKey &&
			lower != "x-amz-meta-"+digestMetadataKey {
			continue
		}
		digest, err := hex.DecodeString(strings.TrimSpace(value))
		if err == nil && len(digest) == 32 {
			return digest
		}
	}
	return nil
}

func (s *Service) presignGet(ctx context.Context, key string, ttl time.Duration) (string, error) {
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	out, err := s.presigner.PresignGetObject(callCtx, &s3.GetObjectInput{
		Bucket: aws.String(s.config.Bucket),
		Key:    aws.String(key),
	}, func(options *s3.PresignOptions) { options.Expires = ttl })
	if err != nil {
		return "", unavailableError("presign get object", err)
	}
	if out == nil || out.URL == "" {
		return "", fmt.Errorf("%w: presign get object returned no url", ErrUnavailable)
	}
	if err := s.validateProviderURL(out.URL); err != nil {
		return "", err
	}
	return out.URL, nil
}

// abortUpload aborts one multipart attempt. NoSuchUpload is terminal success:
// the attempt is already gone, which is exactly the cleanup goal.
func (s *Service) abortUpload(ctx context.Context, key, uploadID string) error {
	if uploadID == "" {
		return nil
	}
	callCtx, cancel := s.providerContext(ctx, s.config.UploadTimeout)
	defer cancel()
	_, err := s.client.AbortMultipartUpload(callCtx, &s3.AbortMultipartUploadInput{
		Bucket:   aws.String(s.config.Bucket),
		Key:      aws.String(key),
		UploadId: aws.String(uploadID),
	})
	if err == nil {
		return nil
	}
	if classifyProviderError(err) == providerNotFound {
		return nil
	}
	return unavailableError("abort multipart upload", err)
}

// listUploadParts lists the remaining parts. terminal=true means the upload no
// longer exists (NoSuchUpload); the returned count is the remaining part count.
func (s *Service) listUploadParts(ctx context.Context, key, uploadID string) (count int, terminal bool, err error) {
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	out, err := s.client.ListParts(callCtx, &s3.ListPartsInput{
		Bucket:   aws.String(s.config.Bucket),
		Key:      aws.String(key),
		UploadId: aws.String(uploadID),
	})
	if err != nil {
		if classifyProviderError(err) == providerNotFound {
			return 0, true, nil
		}
		return 0, false, unavailableError("list upload parts", err)
	}
	if out == nil {
		return 0, false, fmt.Errorf("%w: list upload parts returned no result", ErrUnavailable)
	}
	return len(out.Parts), false, nil
}

// deleteObject removes the completed key. DeleteObject is idempotent, so a
// missing key is success and a racing Complete is settled by a later head.
func (s *Service) deleteObject(ctx context.Context, key string) error {
	s.forgetVerifiedContent(key)
	callCtx, cancel := s.providerContext(ctx, s.config.ReadTimeout)
	defer cancel()
	_, err := s.client.DeleteObject(callCtx, &s3.DeleteObjectInput{
		Bucket: aws.String(s.config.Bucket),
		Key:    aws.String(key),
	})
	if err != nil {
		if classifyProviderError(err) == providerNotFound {
			return nil
		}
		return unavailableError("delete object", err)
	}
	return nil
}
