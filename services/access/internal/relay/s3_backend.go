package relay

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// s3Service is the provider-facing subset of services/access/internal/s3payload the
// adapter consumes. The concrete service satisfies it; tests inject a fake so
// the adapter's conversion and error mapping are exercised without a provider.
type s3Service interface {
	Ready(ctx context.Context) error
	Reserve(ctx context.Context, in s3payload.ReserveInput, parts []s3payload.PartIntent, limits store.PayloadLimits) (store.PayloadObject, []s3payload.PartGrant, error)
	Finish(ctx context.Context, objectID string, parts []s3payload.PartResult, now time.Time) (store.PayloadObject, error)
	Plan(ctx context.Context, objectID string, now time.Time) (s3payload.DownloadPlan, error)
	Stat(ctx context.Context, objectID string, now time.Time) (s3payload.ObjectStat, error)
	Cancel(ctx context.Context, objectID string, now time.Time) error
	Recover(ctx context.Context) error
	Cleanup(ctx context.Context) (s3payload.CleanupResult, error)
	Stats(ctx context.Context) (s3payload.Stats, error)
}

// S3Backend adapts services/access/internal/s3payload to the relay Backend seam. Access
// validates and authorizes every request first; this adapter only performs the
// physical multipart and direct-read work and translates its typed outcomes.
type S3Backend struct {
	service        s3Service
	limits         store.PayloadLimits
	retention      time.Duration
	nodeID         string
	ownerID        string
	now            func() time.Time
	client         *http.Client
	metrics        *diagnostics.Metrics
	providerOrigin string
}

// NewS3Backend opens the deployment-fixed S3 transport. NodeID and OwnerID are
// the Access node identity persisted with every object, and limits are the same
// admission bounds the access-http payload service uses. The return value
// satisfies Backend, so relay.New can take it as Dependencies.Backend while the
// startup path can call Ready before serving traffic.
func NewS3Backend(ctx context.Context, cfg s3payload.Config, st *store.Store, limits store.PayloadLimits,
	nodeID, ownerID string, metrics *diagnostics.Metrics, logger *slog.Logger) (*S3Backend, error) {
	service, err := s3payload.New(ctx, cfg, st, logger)
	if err != nil {
		return nil, err
	}
	now := time.Now
	if cfg.Now != nil {
		now = cfg.Now
	}
	timeout := cfg.UploadTimeout
	if timeout <= 0 {
		timeout = 2 * time.Minute
	}
	origin, err := s3payload.ProviderOrigin(cfg)
	if err != nil {
		return nil, err
	}
	return &S3Backend{
		service:        service,
		limits:         limits,
		nodeID:         nodeID,
		ownerID:        ownerID,
		now:            now,
		client:         newProviderHTTPClient(timeout),
		metrics:        metrics,
		providerOrigin: origin,
	}, nil
}

// newProviderHTTPClient pins every redirect to the original provider origin and
// refuses an https-to-http downgrade. A signed provider URL never needs to
// leave its origin; following a foreign redirect would send signed headers and
// ciphertext to another host.
func newProviderHTTPClient(timeout time.Duration) *http.Client {
	return &http.Client{
		Timeout: timeout,
		CheckRedirect: func(request *http.Request, via []*http.Request) error {
			if len(via) == 0 {
				return nil
			}
			if len(via) >= 5 {
				return fmt.Errorf("provider redirect limit exceeded")
			}
			origin := via[0].URL
			if request.URL.Scheme != origin.Scheme || request.URL.Host != origin.Host {
				return fmt.Errorf("cross-origin provider redirect")
			}
			if origin.Scheme == "https" && request.URL.Scheme != "https" {
				return fmt.Errorf("provider redirect downgraded https")
			}
			return nil
		},
	}
}

// validatePartURL applies the same origin and transport pin to a directly
// issued part grant before any bytes or signed headers leave Access.
func (b *S3Backend) validatePartURL(raw string) error {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme == "" || parsed.Host == "" {
		return fmt.Errorf("%w: part grant url is invalid", ErrProviderUnavailable)
	}
	if b.providerOrigin != "" {
		if parsed.Scheme+"://"+parsed.Host != b.providerOrigin {
			return fmt.Errorf("%w: part grant left the configured provider origin", ErrProviderUnavailable)
		}
	}
	if parsed.Scheme != "https" && !(parsed.Scheme == "http" && loopbackProviderHost(parsed.Hostname())) {
		return fmt.Errorf("%w: part grant must use https", ErrProviderUnavailable)
	}
	return nil
}

// loopbackProviderHost mirrors the s3payload rule: a plaintext origin is only
// acceptable for a local test endpoint.
func loopbackProviderHost(host string) bool {
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// Enabled reports that the provider adapter is wired, so readiness can include
// it through the same storage check the local payload service uses.
func (b *S3Backend) Enabled() bool { return b != nil && b.service != nil }

// S3Destination normalizes an S3 configuration into the same binding string
// s3payload persists on every object row. Keeping the formula here lets the
// startup binding check run before any provider operation.
func S3Destination(cfg s3payload.Config) string {
	return strings.Join([]string{
		strings.TrimSpace(cfg.Bucket),
		strings.TrimRight(strings.TrimSpace(cfg.Endpoint), "/"),
		strings.Trim(strings.TrimSpace(cfg.Prefix), "/"),
	}, "|")
}

// Ready reports whether the local S3 configuration is usable. Provider
// reachability is proved by the first real operation, not by a bucket-wide
// permission at startup.
func (b *S3Backend) Ready(ctx context.Context) error { return b.service.Ready(ctx) }

func (b *S3Backend) Mode() BackendMode { return BackendS3 }

// SetMaxRetention bounds every reservation's expiry to at most now + retention,
// matching the access-http payload retention cap.
func (b *S3Backend) SetMaxRetention(retention time.Duration) {
	if b != nil && retention > 0 {
		b.retention = retention
	}
}

func (b *S3Backend) Reserve(ctx context.Context, in payload.ReserveInput, parts []PartIntent) (payload.Object, []PartGrant, error) {
	expiresAt := in.ParentDeadline
	if b.retention > 0 {
		maxExpiry := b.now().UTC().Add(b.retention)
		if expiresAt.IsZero() || expiresAt.After(maxExpiry) {
			expiresAt = maxExpiry
		}
	}
	input := s3payload.ReserveInput{
		ObjectID:                   in.ObjectID,
		NodeID:                     b.nodeID,
		OwnerID:                    b.ownerID,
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
		ReservedBytes:              in.ReservedBytes,
		Digest:                     append([]byte(nil), in.Digest...),
		ExpiresAt:                  expiresAt,
		GrantGeneration:            in.GrantGeneration,
		RevocationGeneration:       in.RevocationGeneration,
		DeviceRevocationGeneration: in.DeviceRevocationGeneration,
		EnrollmentGeneration:       in.EnrollmentGeneration,
		ConnectionRef:              in.ConnectionRef,
		AttachmentScope:            in.AttachmentScope,
		AttachmentFenceGeneration:  in.AttachmentFenceGeneration,
	}
	object, grants, err := b.service.Reserve(ctx, input, s3PartIntents(parts), b.limits)
	if err != nil {
		return payload.Object{}, nil, translateS3Error(err)
	}
	return object, relayPartGrants(grants), nil
}

func (b *S3Backend) Write(context.Context, payload.Ref, io.Reader) error {
	return ErrBackendMismatch
}

// UploadPart performs the direct signed PUT for one Access-owned part. Only the
// grant's headers accompany the request; no WhaleRein credential is sent.
func (b *S3Backend) UploadPart(ctx context.Context, grant PartGrant, body io.Reader) (PartResult, error) {
	if strings.TrimSpace(grant.URL) == "" {
		return PartResult{}, fmt.Errorf("%w: part grant has no url", ErrProviderUnavailable)
	}
	if err := b.validatePartURL(grant.URL); err != nil {
		return PartResult{}, err
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPut, grant.URL, body)
	if err != nil {
		return PartResult{}, fmt.Errorf("%w: part request could not be built", ErrProviderUnavailable)
	}
	for name, value := range grant.Headers {
		request.Header.Set(name, value)
	}
	if b.client == nil {
		return PartResult{}, fmt.Errorf("%w: provider HTTP client is not configured", ErrProviderUnavailable)
	}
	response, err := b.client.Do(request)
	if err != nil {
		return PartResult{}, fmt.Errorf("%w: part upload did not complete", ErrProviderUnavailable)
	}
	defer func() {
		_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 4<<10))
		_ = response.Body.Close()
	}()
	if response.StatusCode < 200 || response.StatusCode > 299 {
		return PartResult{}, fmt.Errorf("%w: provider rejected the part (%d)", ErrProviderUnavailable, response.StatusCode)
	}
	etag := strings.TrimSpace(response.Header.Get("ETag"))
	if etag == "" {
		return PartResult{}, fmt.Errorf("%w: provider part receipt has no etag", ErrContractMismatch)
	}
	return PartResult{Number: grant.Number, ETag: etag, Bytes: grant.Bytes}, nil
}

func (b *S3Backend) Finish(ctx context.Context, ref payload.Ref, parts []PartResult) (payload.Object, error) {
	object, err := b.service.Finish(ctx, ref.ObjectID, s3PartResults(parts), b.now())
	if err != nil {
		return payload.Object{}, translateS3Error(err)
	}
	return object, nil
}

func (b *S3Backend) Open(context.Context, payload.Ref) (io.ReadCloser, payload.Object, error) {
	return nil, payload.Object{}, ErrBackendMismatch
}

func (b *S3Backend) Stat(ctx context.Context, ref payload.Ref) (payload.StatResult, error) {
	stat, err := b.service.Stat(ctx, ref.ObjectID, b.now())
	if err != nil {
		return payload.StatResult{}, translateS3Error(err)
	}
	return payload.StatResult{Length: stat.Length, Found: stat.Found, SHA256: stat.SHA256}, nil
}

func (b *S3Backend) Plan(ctx context.Context, ref payload.Ref) (DownloadPlan, error) {
	plan, err := b.service.Plan(ctx, ref.ObjectID, b.now())
	if err != nil {
		return DownloadPlan{}, translateS3Error(err)
	}
	return DownloadPlan{
		URL:       plan.URL,
		Headers:   cloneHeaders(plan.Headers),
		ExpiresAt: plan.ExpiresAt,
		Length:    plan.Length,
		Digest:    append([]byte(nil), plan.Digest...),
	}, nil
}

func (b *S3Backend) Cancel(ctx context.Context, ref payload.Ref) error {
	return translateS3Error(b.service.Cancel(ctx, ref.ObjectID, b.now()))
}

func (b *S3Backend) Recover(ctx context.Context) error {
	err := translateS3Error(b.service.Recover(ctx))
	if err != nil && ctx.Err() == nil {
		b.metrics.PayloadReconcile("failures", 1)
	}
	b.publishStorage(ctx)
	return err
}

func (b *S3Backend) Cleanup(ctx context.Context) error {
	result, err := b.service.Cleanup(ctx)
	// Cleanup outcomes are metrics, not discarded evidence: a provider delete
	// that failed stays charged and must be visible to an operator.
	if b.metrics != nil {
		b.metrics.PayloadCleanup(result.Deleted, result.ReclaimedBytes, result.Failed)
	}
	b.publishStorage(ctx)
	return translateS3Error(err)
}

// publishStorage updates the S3-mode capacity gauges. A stats read failure
// leaves the previous snapshot in place rather than publishing a false zero.
func (b *S3Backend) publishStorage(ctx context.Context) {
	if b.metrics == nil || b.service == nil {
		return
	}
	stats, err := b.service.Stats(ctx)
	if err != nil {
		return
	}
	b.metrics.S3PayloadStorage(stats.ReadyBytes, stats.ReservedBytes, stats.ExpiredBytes,
		stats.ChargedBytes, stats.ReadyObjects, stats.ReservedObjects, stats.ActiveUploads,
		stats.PendingCleanup, stats.OldestExpiredBacklog.Seconds())
}

func s3PartIntents(parts []PartIntent) []s3payload.PartIntent {
	if len(parts) == 0 {
		return nil
	}
	out := make([]s3payload.PartIntent, 0, len(parts))
	for _, part := range parts {
		out = append(out, s3payload.PartIntent{
			Number: part.Number,
			Bytes:  part.Bytes,
			MD5:    append([]byte(nil), part.MD5...),
		})
	}
	return out
}

func s3PartResults(parts []PartResult) []s3payload.PartResult {
	if len(parts) == 0 {
		return nil
	}
	out := make([]s3payload.PartResult, 0, len(parts))
	for _, part := range parts {
		out = append(out, s3payload.PartResult{Number: part.Number, ETag: part.ETag, Bytes: part.Bytes})
	}
	return out
}

func relayPartGrants(grants []s3payload.PartGrant) []PartGrant {
	if len(grants) == 0 {
		return nil
	}
	out := make([]PartGrant, 0, len(grants))
	for _, grant := range grants {
		out = append(out, PartGrant{
			Number:    grant.Number,
			Bytes:     grant.Bytes,
			MD5:       append([]byte(nil), grant.MD5...),
			URL:       grant.URL,
			Headers:   cloneHeaders(grant.Headers),
			ExpiresAt: grant.ExpiresAt,
		})
	}
	return out
}

func cloneHeaders(headers map[string]string) map[string]string {
	if len(headers) == 0 {
		return nil
	}
	out := make(map[string]string, len(headers))
	for name, value := range headers {
		out[name] = value
	}
	return out
}

// translateS3Error maps the s3payload typed outcomes onto the relay wire
// contract. A pending completion is deliberately distinct from a provider
// outage: the caller must not publish a reference, but a retry of the same
// finish may still succeed.
func translateS3Error(err error) error {
	if err == nil {
		return nil
	}
	switch {
	case errors.Is(err, s3payload.ErrPending):
		return fmt.Errorf("%w: provider completion was not confirmed", ErrPendingVerification)
	case errors.Is(err, s3payload.ErrUnavailable):
		return fmt.Errorf("%w: provider request failed", ErrProviderUnavailable)
	case errors.Is(err, s3payload.ErrBackendMismatch):
		return fmt.Errorf("%w: object backend", ErrBackendMismatch)
	case errors.Is(err, s3payload.ErrContractMismatch):
		return fmt.Errorf("%w: part manifest", ErrContractMismatch)
	case errors.Is(err, s3payload.ErrInvalid):
		return fmt.Errorf("%w: payload request is invalid", ErrInvalid)
	case errors.Is(err, s3payload.ErrTooLarge):
		return ErrTooLarge
	case errors.Is(err, s3payload.ErrQuota), errors.Is(err, s3payload.ErrCapacity):
		return ErrQuota
	case errors.Is(err, s3payload.ErrNotFound):
		return ErrNotFound
	case errors.Is(err, s3payload.ErrExpired):
		return ErrExpired
	case errors.Is(err, s3payload.ErrFailed):
		return fmt.Errorf("%w: object transfer failed", ErrConflict)
	case errors.Is(err, s3payload.ErrConflict), errors.Is(err, s3payload.ErrNotReady),
		errors.Is(err, s3payload.ErrDuplicate), errors.Is(err, s3payload.ErrLengthMismatch):
		return ErrConflict
	case errors.Is(err, store.ErrNotFound):
		return ErrNotFound
	case errors.Is(err, store.ErrConflict), errors.Is(err, store.ErrPayloadDuplicate):
		return ErrConflict
	case errors.Is(err, store.ErrPayloadScopeMismatch):
		return ErrForbidden
	case errors.Is(err, context.DeadlineExceeded), errors.Is(err, context.Canceled):
		return fmt.Errorf("%w: provider request did not complete", ErrProviderUnavailable)
	}
	// Preserve already-typed relay errors and fall back to the local payload
	// translation for shared store and context errors.
	translated := translate(err)
	if translated != err {
		return translated
	}
	return err
}
