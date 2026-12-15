package relay

import (
	"context"
	"fmt"
	"io"
	"strings"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/payload"
)

// BackendMode is the deployment-fixed physical transport for ciphertext
// objects. A deployment selects exactly one mode at startup and every object
// row records it; the mode is never client-selectable and never falls back.
type BackendMode string

const (
	// BackendAccessHTTP streams ciphertext through this Access node's
	// authorized object route and stages it in the node-local quota directory.
	BackendAccessHTTP BackendMode = "access-http"
	// BackendS3 stores ciphertext in an S3-compatible provider through signed
	// direct part uploads and short-lived download plans.
	BackendS3 BackendMode = "s3"
)

// parseBackendMode validates the configured mode. An empty value keeps the
// historical access-http behavior for tests and older wiring; production
// configuration requires an explicit choice.
func parseBackendMode(value string) (BackendMode, error) {
	switch strings.TrimSpace(value) {
	case "", string(BackendAccessHTTP):
		return BackendAccessHTTP, nil
	case string(BackendS3):
		return BackendS3, nil
	default:
		return "", fmt.Errorf("relay: unknown object backend %q", value)
	}
}

// PartIntent is one declared direct-upload part. Bytes is the exact ciphertext
// length and MD5 is its 16-byte Content-MD5. The ordered intent list is the
// frozen manifest Access validates a finish against.
type PartIntent struct {
	Number uint32
	Bytes  int64
	MD5    []byte
}

// PartGrant is one signed direct-upload destination. URL and Headers are sent
// verbatim by the caller and carry only ciphertext.
type PartGrant struct {
	Number    uint32
	Bytes     int64
	MD5       []byte
	URL       string
	Headers   map[string]string
	ExpiresAt time.Time
}

// PartResult is one completed direct-upload part reported by the caller.
type PartResult struct {
	Number uint32
	ETag   string
	Bytes  int64
}

// DownloadPlan is the short-lived direct-read destination for one object in
// s3 mode. Access never proxies the bytes.
type DownloadPlan struct {
	URL       string
	Headers   map[string]string
	ExpiresAt time.Time
	Length    int64
	Digest    []byte
}

// Backend is the physical transfer seam. Relay remains the only authority: it
// validates epoch, authentication, scope, fences, the part manifest and expiry
// before calling exactly one implementation. Adapters report the confirmed,
// pending-verification or failed effect through their returned object and
// typed errors; they must never publish a reference themselves.
type Backend interface {
	Mode() BackendMode
	// Reserve persists the object row and prepares the physical transfer. It
	// returns the stored object and, in s3 mode, the ordered part grants.
	Reserve(ctx context.Context, in payload.ReserveInput, parts []PartIntent) (payload.Object, []PartGrant, error)
	// Write stages the exact ciphertext body. access-http only.
	Write(ctx context.Context, ref payload.Ref, body io.Reader) error
	// UploadPart sends one Access-owned part to its signed grant and returns
	// the provider receipt. s3 only; the caller must not forward WhaleRein
	// credentials to the provider.
	UploadPart(ctx context.Context, grant PartGrant, body io.Reader) (PartResult, error)
	// Finish commits publication of the confirmed effect. In s3 mode it
	// completes the provider multipart upload and verifies the final length.
	Finish(ctx context.Context, ref payload.Ref, parts []PartResult) (payload.Object, error)
	// Open authorizes a local ciphertext stream. access-http only.
	Open(ctx context.Context, ref payload.Ref) (io.ReadCloser, payload.Object, error)
	// Stat reports the exact provider-backed length and recorded ciphertext
	// digest of one stored object without reading it. Found=false is a
	// definitive absence; an empty digest means the provider cannot prove
	// content and verification must fail closed.
	Stat(ctx context.Context, ref payload.Ref) (payload.StatResult, error)
	// Plan issues a short-lived direct read plan. s3 only.
	Plan(ctx context.Context, ref payload.Ref) (DownloadPlan, error)
	// Cancel aborts the attempt. It returns nil only when the bytes are
	// confirmed gone or a cleanup retry is durably scheduled; quota is never
	// released on a failed cleanup.
	Cancel(ctx context.Context, ref payload.Ref) error
	// Recover reconciles attempts whose provider outcome is not confirmed.
	Recover(ctx context.Context) error
	// Cleanup runs one bounded cleanup pass. The adapter owns the counts; the
	// relay only needs the bounded, retryable outcome.
	Cleanup(ctx context.Context) error
}

// accessHTTPBackend adapts the existing node-local payload service without
// changing its behavior. The local payload volume exists only in this mode.
type accessHTTPBackend struct {
	payloads Payloads
}

// NewAccessHTTPBackend adapts the local payload service. Startup wiring and
// relay.New use the same constructor so one backend instance serves the relay
// and the WebSocket stager.
func NewAccessHTTPBackend(payloads Payloads) *accessHTTPBackend {
	return &accessHTTPBackend{payloads: payloads}
}

func (b *accessHTTPBackend) Mode() BackendMode { return BackendAccessHTTP }

func (b *accessHTTPBackend) Reserve(ctx context.Context, in payload.ReserveInput, parts []PartIntent) (payload.Object, []PartGrant, error) {
	// Relay rejects parts before dispatch in HTTP mode; this is defense in
	// depth so a direct caller cannot silently ignore a manifest.
	if len(parts) != 0 {
		return payload.Object{}, nil, ErrBackendMismatch
	}
	object, err := b.payloads.Reserve(ctx, in)
	return object, nil, err
}

func (b *accessHTTPBackend) Write(ctx context.Context, ref payload.Ref, body io.Reader) error {
	return b.payloads.Write(ctx, ref, body)
}

func (b *accessHTTPBackend) UploadPart(context.Context, PartGrant, io.Reader) (PartResult, error) {
	return PartResult{}, ErrBackendMismatch
}

func (b *accessHTTPBackend) Finish(ctx context.Context, ref payload.Ref, parts []PartResult) (payload.Object, error) {
	if len(parts) != 0 {
		return payload.Object{}, ErrContractMismatch
	}
	return b.payloads.Finish(ctx, ref)
}

func (b *accessHTTPBackend) Open(ctx context.Context, ref payload.Ref) (io.ReadCloser, payload.Object, error) {
	return b.payloads.Open(ctx, ref)
}

func (b *accessHTTPBackend) Stat(ctx context.Context, ref payload.Ref) (payload.StatResult, error) {
	return b.payloads.Stat(ctx, ref)
}

func (b *accessHTTPBackend) Plan(context.Context, payload.Ref) (DownloadPlan, error) {
	return DownloadPlan{}, ErrBackendMismatch
}

func (b *accessHTTPBackend) Cancel(ctx context.Context, ref payload.Ref) error {
	return b.payloads.Cancel(ctx, ref)
}

// Recover is a no-op: the local volume has no provider acknowledgement to
// reconcile. A staged file either finished locally or never published.
func (b *accessHTTPBackend) Recover(context.Context) error { return nil }

// Cleanup is a no-op: the payload storage worker owns cleanup for this mode.
func (b *accessHTTPBackend) Cleanup(context.Context) error { return nil }

// objectMode reports the transport that owns one stored object. Empty means a
// legacy access-http row (the column was added with a default).
func objectMode(objectModeValue string) BackendMode {
	if strings.TrimSpace(objectModeValue) == "" {
		return BackendAccessHTTP
	}
	return BackendMode(objectModeValue)
}
