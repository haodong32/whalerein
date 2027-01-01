// Package s3payload owns the deployment-fixed S3 multipart object transport.
//
// Access remains authoritative: SQLite records the admission, frozen part
// manifest, quota charge and lifecycle state; this package creates exactly one
// provider multipart upload per object, hands out short-lived presigned part
// URLs, completes the upload itself, verifies the resulting object and only
// then publishes the row. It never reads or logs ciphertext, object ids,
// signed URLs or credentials.
//
// There is no fallback to local storage. Provider and configuration failures
// are returned as typed errors and a reservation that could not be prepared is
// kept charged until a confirmed provider deletion releases it.
package s3payload

import (
	"container/list"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"net"
	"net/http"
	"net/url"
	"path"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/credentials"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	"github.com/aws/smithy-go/middleware"
	smithyhttp "github.com/aws/smithy-go/transport/http"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Typed transport errors. Callers use errors.Is to map them onto the relay
// wire contract; the text never contains a provider payload, object id or URL.
var (
	ErrInvalid          = errors.New("invalid s3 payload request")
	ErrUnavailable      = errors.New("s3 object storage unavailable")
	ErrConflict         = errors.New("s3 payload state conflict")
	ErrBackendMismatch  = errors.New("payload object belongs to another transport backend")
	ErrNotFound         = errors.New("payload object not found")
	ErrExpired          = errors.New("payload object expired")
	ErrNotReady         = errors.New("payload object is not ready")
	ErrDuplicate        = errors.New("payload object already exists")
	ErrTooLarge         = errors.New("payload exceeds the object limit")
	ErrQuota            = errors.New("payload host quota exhausted")
	ErrCapacity         = errors.New("payload node capacity exhausted")
	ErrContractMismatch = errors.New("part manifest does not match the reservation")
	ErrLengthMismatch   = errors.New("stored object length does not match the reservation")
	ErrPending          = errors.New("object completion outcome is pending verification")
	ErrFailed           = errors.New("object transfer failed")
)

const (
	// maxParts is the provider multipart limit.
	maxParts = 10000
	// maxPresignTTL is the SigV4 maximum lifetime of one presigned URL.
	maxPresignTTL = 7 * 24 * time.Hour
	// cleanupBatch bounds one cleanup statement; Cleanup runs one pass per
	// call and relies on the scheduler to repeat.
	cleanupBatch = 100
	// cleanupLease bounds a crashed cleanup worker.
	cleanupLease = 2 * time.Minute
	// tombstoneRetention keeps deleted metadata briefly for idempotent
	// inspection before the bounded tombstone sweep removes it.
	tombstoneRetention = 24 * time.Hour
	// recoverBatch bounds one restart reconciliation query.
	recoverBatch = 100
	// recoverRounds bounds how many reconciliation batches Recover processes.
	recoverRounds = 5
	// multipartSweepInterval throttles bucket-level ListMultipartUploads calls
	// during periodic Cleanup passes while expired-object DeleteObject keeps
	// running on every cleanup tick.
	multipartSweepInterval = 10 * time.Minute
	// maxVerifiedContentCache bounds the in-memory cache of provider objects
	// whose actual stored bytes have already been SHA-256 verified against a
	// specific (key, etag, length) tuple in this process.
	maxVerifiedContentCache = 4096
)

var objectIDPattern = regexp.MustCompile(`^[0-9a-f]{32}$`)

// Config is the deployment-fixed S3 target. Callers own the part split; the
// adapter validates the declared manifest against the provider and the
// reserved whole-object length.
type Config struct {
	Bucket          string
	Region          string
	Endpoint        string
	Prefix          string
	ForcePathStyle  bool
	PresignTTL      time.Duration
	AccessKeyID     string
	SecretAccessKey string
	SessionToken    string
	UploadTimeout   time.Duration
	ReadTimeout     time.Duration
	Now             func() time.Time
	// HTTPClient is optional and exists so tests can point the SDK at an
	// in-process fake. A nil client keeps the SDK default transport.
	HTTPClient *http.Client
	// providerOrigin is the pinned scheme://host of every signed URL and
	// provider request. It is derived from Endpoint or the provider default and
	// never comes from a caller.
	providerOrigin string
}

// PartIntent is one declared multipart part. MD5 is the 16-byte MD5 of the
// exact part ciphertext.
type PartIntent struct {
	Number uint32
	Bytes  int64
	MD5    []byte
}

// PartGrant is one short-lived upload part authorization. Headers must be sent
// verbatim; they are part of the SigV4 signature.
type PartGrant struct {
	Number    uint32
	Bytes     int64
	MD5       []byte
	URL       string
	Headers   map[string]string
	ExpiresAt time.Time
}

// PartResult is one provider part receipt returned by the receiver.
type PartResult struct {
	Number uint32
	ETag   string
	Bytes  int64
}

// DownloadPlan is one direct-read authorization. Length and Digest mirror the
// verified object row so the caller can recheck the bytes it receives.
type DownloadPlan struct {
	URL       string
	Headers   map[string]string
	ExpiresAt time.Time
	Length    int64
	Digest    []byte
}

// ObjectStat is the provider-backed stored length and actual stored ciphertext
// SHA-256 of one object. SHA256 is empty when the provider exposes no digest metadata, so
// the caller can distinguish "absent" from "unverifiable".
type ObjectStat struct {
	Length int64
	Found  bool
	SHA256 []byte
}

// digestMetadataKey is the provider metadata key that records the reserved
// ciphertext SHA-256 at multipart creation. AWS-style providers expose it as
// x-amz-meta-whalerein-sha256 and COS as x-cos-meta-whalerein-sha256; the SDK
// strips the provider prefix and hands the suffix back in Metadata. The value
// is self-attested by Access and is informational only: content verification
// always hashes the actual stored bytes (storedObjectDigest).
const digestMetadataKey = "whalerein-sha256"

// ReserveInput is one S3 admission request. The identity fields are persisted
// unchanged; expiry is the hard object lifetime.
type ReserveInput struct {
	ObjectID                   string
	NodeID                     string
	OwnerID                    string
	HostID                     string
	DeviceID                   string
	AppSession                 string
	ChannelID                  string
	RequestID                  string
	MessageID                  string
	EventID                    string
	Purpose                    string
	PartID                     string
	Length                     int64
	ReservedBytes              int64
	Digest                     []byte
	ExpiresAt                  time.Time
	GrantGeneration            *int64
	RevocationGeneration       *int64
	DeviceRevocationGeneration *int64
	EnrollmentGeneration       *int64
	ConnectionRef              string
	// AttachmentScope and AttachmentFenceGeneration bind an attachment object
	// to one Host conversation scope and the fence counter read at reserve.
	AttachmentScope           string
	AttachmentFenceGeneration int64
}

// CleanupResult reports one bounded cleanup pass. ReclaimedBytes counts charges
// released in this pass; an uncertain provider outcome never increments it.
type CleanupResult struct {
	Expired int
	Deleted int
	Failed  int
	// Swept counts incomplete multipart uploads aborted by the age sweep.
	Swept          int
	ReclaimedBytes int64
}

// Stats is an operator snapshot of the S3 transport. It contains no object
// identities, URLs or credentials.
type Stats struct {
	Backend               string
	Destination           string
	Bucket                string
	Prefix                string
	PresignTTL            time.Duration
	ReservedObjects       int
	ReadyObjects          int
	ExpiredObjects        int
	DeletedObjects        int
	ChargedBytes          int64
	ReservedBytes         int64
	ReadyBytes            int64
	ExpiredBytes          int64
	ReaderLeases          int
	ActiveUploads         int
	PendingCleanup        int
	ReconciliationPending int
	OldestExpiredBacklog  time.Duration
}

type verifiedContentEntry struct {
	key    string
	etag   string
	length int64
	digest []byte
}

// Service composes the store and one provider client. It is safe for concurrent
// use: every lifecycle decision is fenced by a store state transition before
// the corresponding provider call.
type Service struct {
	store           *store.Store
	client          *s3.Client
	presigner       *s3.PresignClient
	logger          *slog.Logger
	config          Config
	now             func() time.Time
	destination     string
	sweepMu         sync.Mutex
	lastUploadSweep time.Time
	verifiedMu      sync.Mutex
	verified        map[string]*list.Element
	verifiedOrder   *list.List
}

// New validates the configuration and builds the SigV4 client. It deliberately
// does not call the provider: bucket-level list permission is not required to
// operate the transport, so readiness cannot depend on it. Ready reports a
// local configuration problem, and the first real reservation or read proves
// provider reachability.
func New(ctx context.Context, cfg Config, st *store.Store, logger *slog.Logger) (*Service, error) {
	if st == nil {
		return nil, errors.New("s3 payload: store is required")
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	normalized, err := normalizeConfig(cfg)
	if err != nil {
		return nil, err
	}
	if logger == nil {
		// The default logger discards messages so an unconfigured service can
		// never leak metadata through an accidental default handler.
		logger = slog.New(slog.NewTextHandler(io.Discard, nil))
	}
	options := s3.Options{
		Region:       normalized.Region,
		Credentials:  credentials.NewStaticCredentialsProvider(normalized.AccessKeyID, normalized.SecretAccessKey, normalized.SessionToken),
		UsePathStyle: normalized.ForcePathStyle,
		APIOptions:   []func(*middleware.Stack) error{promoteCOSMetadata},
	}
	if normalized.Endpoint != "" {
		options.BaseEndpoint = aws.String(normalized.Endpoint)
	}
	if normalized.HTTPClient != nil {
		options.HTTPClient = normalized.HTTPClient
	}
	client := s3.New(options)
	return &Service{
		store:         st,
		client:        client,
		presigner:     s3.NewPresignClient(client),
		logger:        logger,
		config:        normalized,
		now:           normalized.Now,
		destination:   destinationOf(normalized),
		verified:      make(map[string]*list.Element),
		verifiedOrder: list.New(),
	}, nil
}

func (s *Service) rememberVerifiedContent(key, etag string, length int64, digest []byte) {
	if s == nil || key == "" || etag == "" || length < 0 || len(digest) != sha256.Size {
		return
	}
	s.verifiedMu.Lock()
	defer s.verifiedMu.Unlock()
	if s.verified == nil {
		s.verified = make(map[string]*list.Element)
		s.verifiedOrder = list.New()
	}
	entry := verifiedContentEntry{
		key:    key,
		etag:   etag,
		length: length,
		digest: append([]byte(nil), digest...),
	}
	if elem, exists := s.verified[key]; exists {
		elem.Value = entry
		s.verifiedOrder.MoveToFront(elem)
		return
	}
	if len(s.verified) >= maxVerifiedContentCache {
		if oldest := s.verifiedOrder.Back(); oldest != nil {
			victim := oldest.Value.(verifiedContentEntry)
			delete(s.verified, victim.key)
			s.verifiedOrder.Remove(oldest)
		}
	}
	s.verified[key] = s.verifiedOrder.PushFront(entry)
}

func (s *Service) lookupVerifiedContent(key, etag string, length int64) ([]byte, bool) {
	if s == nil || key == "" || etag == "" || length < 0 {
		return nil, false
	}
	s.verifiedMu.Lock()
	defer s.verifiedMu.Unlock()
	elem, ok := s.verified[key]
	if !ok {
		return nil, false
	}
	entry := elem.Value.(verifiedContentEntry)
	if entry.etag != etag || entry.length != length {
		return nil, false
	}
	s.verifiedOrder.MoveToFront(elem)
	return append([]byte(nil), entry.digest...), true
}

func (s *Service) forgetVerifiedContent(key string) {
	if s == nil || key == "" {
		return
	}
	s.verifiedMu.Lock()
	if elem, ok := s.verified[key]; ok {
		delete(s.verified, key)
		s.verifiedOrder.Remove(elem)
	}
	s.verifiedMu.Unlock()
}

// normalizeConfig applies defaults and rejects settings that would produce an
// ambiguous signing or key space. Prefix support is limited to safe path
// segments so UploadKey stays deterministic and cannot escape the prefix.
func normalizeConfig(cfg Config) (Config, error) {
	cfg.Bucket = strings.TrimSpace(cfg.Bucket)
	cfg.Region = strings.TrimSpace(cfg.Region)
	cfg.Endpoint = strings.TrimRight(strings.TrimSpace(cfg.Endpoint), "/")
	cfg.AccessKeyID = strings.TrimSpace(cfg.AccessKeyID)
	cfg.SecretAccessKey = strings.TrimSpace(cfg.SecretAccessKey)
	cfg.SessionToken = strings.TrimSpace(cfg.SessionToken)
	cfg.Prefix = strings.Trim(strings.TrimSpace(cfg.Prefix), "/")
	var problems []string
	add := func(condition bool, message string) {
		if condition {
			problems = append(problems, message)
		}
	}
	add(cfg.Bucket == "", "bucket is required")
	add(cfg.Region == "", "region is required")
	add(cfg.AccessKeyID == "" || cfg.SecretAccessKey == "", "static credentials are required")
	add(cfg.PresignTTL <= 0, "presign ttl must be positive")
	add(cfg.PresignTTL > maxPresignTTL, "presign ttl must not exceed seven days")
	add(!validPrefix(cfg.Prefix), "prefix must contain only safe path segments")
	if len(problems) > 0 {
		return Config{}, fmt.Errorf("%w: %s", ErrInvalid, strings.Join(problems, "; "))
	}
	if cfg.UploadTimeout <= 0 {
		cfg.UploadTimeout = 2 * time.Minute
	}
	if cfg.ReadTimeout <= 0 {
		cfg.ReadTimeout = 30 * time.Second
	}
	if cfg.Endpoint != "" {
		parsed, err := url.Parse(cfg.Endpoint)
		if err != nil || parsed.Host == "" {
			return Config{}, fmt.Errorf("%w: endpoint is not a valid url", ErrInvalid)
		}
		switch {
		case parsed.Scheme == "https":
		case parsed.Scheme == "http" && loopbackProviderHost(parsed.Hostname()):
			// Loopback test endpoints are explicitly allowed; a plaintext
			// provider URL anywhere else is a downgrade and rejected.
		default:
			return Config{}, fmt.Errorf("%w: endpoint must use https", ErrInvalid)
		}
		host := parsed.Host
		// Virtual-hosted addressing puts the bucket in front of the configured
		// service endpoint, so the pinned origin must include it. Path-style
		// keeps the service endpoint exactly.
		if !cfg.ForcePathStyle && !strings.HasPrefix(strings.ToLower(host), strings.ToLower(cfg.Bucket)+".") {
			host = cfg.Bucket + "." + host
		}
		cfg.providerOrigin = parsed.Scheme + "://" + host
	} else {
		host := "s3." + cfg.Region + ".amazonaws.com"
		if !cfg.ForcePathStyle {
			host = cfg.Bucket + "." + host
		}
		cfg.providerOrigin = "https://" + host
	}
	if cfg.Now == nil {
		cfg.Now = time.Now
	}
	return cfg, nil
}

// loopbackProviderHost allows a plaintext provider origin only for a local test
// endpoint. It never relaxes a production URL.
func loopbackProviderHost(host string) bool {
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// providerOriginOf returns the scheme://host of one URL.
func providerOriginOf(parsed *url.URL) string {
	return parsed.Scheme + "://" + parsed.Host
}

// validateProviderURL pins every issued provider URL to the configured origin
// and refuses a plaintext non-loopback URL. It runs on both upload-part and
// download URLs before they are returned to a caller.
func (s *Service) validateProviderURL(raw string) error {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme == "" || parsed.Host == "" {
		return fmt.Errorf("%w: provider url is invalid", ErrUnavailable)
	}
	if s.config.providerOrigin != "" && providerOriginOf(parsed) != s.config.providerOrigin {
		return fmt.Errorf("%w: provider url left the configured origin", ErrUnavailable)
	}
	if parsed.Scheme != "https" && !(parsed.Scheme == "http" && loopbackProviderHost(parsed.Hostname())) {
		return fmt.Errorf("%w: provider url must use https", ErrUnavailable)
	}
	return nil
}

func validPrefix(prefix string) bool {
	if prefix == "" {
		return true
	}
	for _, segment := range strings.Split(prefix, "/") {
		if segment == "" || segment == "." || segment == ".." {
			return false
		}
		for _, char := range segment {
			if char < 0x20 || char == 0x7f || char == '\\' {
				return false
			}
		}
	}
	return true
}

// Ready reports whether the local configuration is usable. Provider
// reachability is proved by the operation that needs it; no bucket-wide
// permission is assumed at startup.
func (s *Service) Ready(ctx context.Context) error {
	if s == nil || s.client == nil {
		return fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	return nil
}

// objectKey derives the deterministic object key from the frozen prefix.
func (s *Service) objectKey(objectID string) string {
	return path.Join(s.config.Prefix, objectID)
}

// destinationOf fingerprints the physical target. A destination change with
// retained rows is rejected by the store binding, never silently reinterpreted.
func destinationOf(cfg Config) string {
	return strings.Join([]string{cfg.Bucket, cfg.Endpoint, cfg.Prefix}, "|")
}

// ownsObject rejects a row written by another backend or another destination.
// The destination is part of the durable binding; never operate a foreign key.
func (s *Service) ownsObject(object store.PayloadObject) error {
	if object.Backend != store.ObjectBackendS3 {
		return fmt.Errorf("%w: object backend", ErrBackendMismatch)
	}
	if object.Destination != "" && object.Destination != s.destination {
		return fmt.Errorf("%w: destination binding", ErrConflict)
	}
	return nil
}

func validateObjectID(objectID string) error {
	if !objectIDPattern.MatchString(objectID) {
		return fmt.Errorf("%w: object id must be 32 lowercase hex digits", ErrInvalid)
	}
	return nil
}

// validateReserve checks the declaration before it can create a provider
// resource. Part numbering starts at one, is contiguous and the declared bytes
// must sum exactly to the ciphertext length.
func (s *Service) validateReserve(in ReserveInput, parts []PartIntent, limits store.PayloadLimits) error {
	if err := validateObjectID(in.ObjectID); err != nil {
		return err
	}
	switch {
	case strings.TrimSpace(in.NodeID) == "" || strings.TrimSpace(in.OwnerID) == "":
		return fmt.Errorf("%w: node and owner id are required", ErrInvalid)
	case strings.TrimSpace(in.HostID) == "" || strings.TrimSpace(in.Purpose) == "":
		return fmt.Errorf("%w: host and purpose are required", ErrInvalid)
	case in.Length <= 0:
		return fmt.Errorf("%w: length must be positive", ErrInvalid)
	case len(in.Digest) != sha256.Size:
		return fmt.Errorf("%w: digest must be SHA-256", ErrInvalid)
	case in.ExpiresAt.IsZero():
		return fmt.Errorf("%w: expiry is required", ErrInvalid)
	case in.ReservedBytes < 0 || (in.ReservedBytes > 0 && in.ReservedBytes < in.Length):
		return fmt.Errorf("%w: reserved bytes must cover the length", ErrInvalid)
	case limits.MaxObjectBytes <= 0 || limits.MaxHostBytes <= 0 || limits.MaxNodeBytes <= 0 ||
		limits.MaxObjects <= 0 || limits.MaxActiveUploads <= 0:
		return fmt.Errorf("%w: limits must be positive", ErrInvalid)
	}
	if !in.ExpiresAt.After(s.now().UTC()) {
		return fmt.Errorf("%w: expiry must be in the future", ErrInvalid)
	}
	return validateParts(parts, in.Length)
}

// validateParts checks the frozen declaration shape. It intentionally accepts
// any positive part size: the client owns the split, Access owns the sum.
func validateParts(parts []PartIntent, total int64) error {
	if len(parts) == 0 {
		return fmt.Errorf("%w: at least one part is required", ErrInvalid)
	}
	if len(parts) > maxParts {
		return fmt.Errorf("%w: too many parts", ErrInvalid)
	}
	var sum int64
	for index, part := range parts {
		if part.Number != uint32(index+1) {
			return fmt.Errorf("%w: part numbers must be contiguous from one", ErrInvalid)
		}
		if part.Bytes <= 0 {
			return fmt.Errorf("%w: part bytes must be positive", ErrInvalid)
		}
		if sum > math.MaxInt64-part.Bytes {
			return fmt.Errorf("%w: part bytes overflow", ErrInvalid)
		}
		sum += part.Bytes
		if len(part.MD5) != 16 {
			return fmt.Errorf("%w: part md5 must be 16 bytes", ErrInvalid)
		}
	}
	if sum != total {
		return fmt.Errorf("%w: part bytes do not sum to the length", ErrInvalid)
	}
	return nil
}

// Stats returns one operator snapshot. A nil service or store fails closed
// rather than reporting a misleading zero snapshot.
func (s *Service) Stats(ctx context.Context) (Stats, error) {
	if s == nil || s.store == nil {
		return Stats{}, fmt.Errorf("%w: service is not initialized", ErrUnavailable)
	}
	persisted, err := s.store.S3PayloadStats(ctx, s.now().UTC())
	if err != nil {
		return Stats{}, fmt.Errorf("%w: stats unavailable", ErrUnavailable)
	}
	return Stats{
		Backend:               store.ObjectBackendS3,
		Destination:           s.destination,
		Bucket:                s.config.Bucket,
		Prefix:                s.config.Prefix,
		PresignTTL:            s.config.PresignTTL,
		ReservedObjects:       persisted.ReservedObjects,
		ReadyObjects:          persisted.ReadyObjects,
		ExpiredObjects:        persisted.ExpiredObjects,
		DeletedObjects:        persisted.DeletedObjects,
		ChargedBytes:          persisted.ChargedBytes,
		ReservedBytes:         persisted.ReservedBytes,
		ReadyBytes:            persisted.ReadyBytes,
		ExpiredBytes:          persisted.ExpiredBytes,
		ReaderLeases:          persisted.ReaderLeases,
		ActiveUploads:         persisted.ActiveUploads,
		PendingCleanup:        persisted.PendingCleanup,
		ReconciliationPending: persisted.ReconciliationPending,
		OldestExpiredBacklog:  time.Duration(persisted.OldestExpiredBacklog) * time.Second,
	}, nil
}

// presignTTL returns a positive URL lifetime bounded by both the configured
// TTL and the remaining object lifetime, and by the SigV4 maximum.
func (s *Service) presignTTL(expiresAt, now time.Time) (time.Duration, error) {
	remaining := expiresAt.Sub(now)
	if remaining <= 0 {
		return 0, ErrExpired
	}
	ttl := s.config.PresignTTL
	if remaining < ttl {
		ttl = remaining
	}
	// A sub-second URL is unusable; the object is close enough to expiry that
	// refusing the grant is the correct outcome.
	if ttl < time.Second {
		return 0, ErrExpired
	}
	if ttl > maxPresignTTL {
		ttl = maxPresignTTL
	}
	return ttl, nil
}

func (s *Service) providerContext(ctx context.Context, timeout time.Duration) (context.Context, context.CancelFunc) {
	if timeout <= 0 {
		timeout = s.config.UploadTimeout
	}
	return context.WithTimeout(ctx, timeout)
}

func formatInt64(value int64) string { return strconv.FormatInt(value, 10) }

// ProviderOrigin returns the pinned scheme://host a deployment signs and
// requests. It is exported so the relay adapter can enforce the same origin on
// direct part uploads; the value never comes from a request.
func ProviderOrigin(cfg Config) (string, error) {
	normalized, err := normalizeConfig(cfg)
	if err != nil {
		return "", err
	}
	return normalized.providerOrigin, nil
}

// cosDigestHeader is the COS spelling of the custom digest metadata. A
// compatible provider may echo x-amz-meta-* as x-cos-meta-*; the AWS SDK only
// deserializes the former, so the middleware below promotes the raw header into
// the typed Metadata map before the adapter reads it.
const cosDigestHeader = "x-cos-meta-" + digestMetadataKey

// promoteCOSMetadata copies a COS custom metadata digest into the HeadObject
// Metadata map. It never invents a digest: a missing or malformed header leaves
// the object unverifiable.
func promoteCOSMetadata(stack *middleware.Stack) error {
	return stack.Deserialize.Add(middleware.DeserializeMiddlewareFunc("PromoteCOSMetadata",
		func(ctx context.Context, in middleware.DeserializeInput, next middleware.DeserializeHandler) (middleware.DeserializeOutput, middleware.Metadata, error) {
			out, metadata, err := next.HandleDeserialize(ctx, in)
			if err != nil {
				return out, metadata, err
			}
			response, ok := out.RawResponse.(*smithyhttp.Response)
			if !ok || response == nil {
				return out, metadata, nil
			}
			value := strings.TrimSpace(response.Header.Get(cosDigestHeader))
			head, ok := out.Result.(*s3.HeadObjectOutput)
			if value == "" || !ok || head == nil {
				return out, metadata, nil
			}
			if head.Metadata == nil {
				head.Metadata = map[string]string{}
			}
			if _, exists := head.Metadata[digestMetadataKey]; !exists {
				head.Metadata[digestMetadataKey] = value
			}
			return out, metadata, nil
		}), middleware.Before)
}
