package s3payload

// Internal tests cover pure policy branches that the provider-backed tests
// cannot reach without adding production-only hooks.

import (
	"context"
	"errors"
	"io"
	"net/http"
	"testing"
	"time"

	"github.com/aws/smithy-go"
	smithyhttp "github.com/aws/smithy-go/transport/http"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeAPIError struct{ code string }

func (e fakeAPIError) Error() string                 { return "provider failure" }
func (e fakeAPIError) ErrorCode() string             { return e.code }
func (e fakeAPIError) ErrorMessage() string          { return "provider failure" }
func (e fakeAPIError) ErrorFault() smithy.ErrorFault { return smithy.FaultServer }

func TestCleanupRetryBackoffIsBounded(t *testing.T) {
	if got := cleanupRetry(0); got != time.Minute {
		t.Fatalf("first retry: %v", got)
	}
	if got := cleanupRetry(100); got != time.Hour {
		t.Fatalf("bounded retry: %v", got)
	}
	if got := cleanupRetry(2); got != 4*time.Minute {
		t.Fatalf("exponential retry: %v", got)
	}
}

func TestProviderContextDefaultsAndCancellation(t *testing.T) {
	service := &Service{config: Config{UploadTimeout: time.Minute}}
	ctx, cancel := service.providerContext(context.Background(), 0)
	defer cancel()
	if deadline, ok := ctx.Deadline(); !ok || time.Until(deadline) > time.Minute {
		t.Fatal("default provider timeout was not applied")
	}
	cancelContext, cancelNow := context.WithCancel(context.Background())
	cancelNow()
	if err := sleepContext(cancelContext, time.Hour); !errors.Is(err, context.Canceled) {
		t.Fatalf("sleep context: %v", err)
	}
}

func TestClassifyProviderErrorBranches(t *testing.T) {
	cases := []struct {
		name string
		err  error
		want providerOutcome
	}{
		{"nil", nil, providerOK},
		{"canceled", context.Canceled, providerAmbiguous},
		{"timeout", context.DeadlineExceeded, providerAmbiguous},
		{"api missing", fakeAPIError{code: "NoSuchUpload"}, providerNotFound},
		{"api invalid", fakeAPIError{code: "InvalidPart"}, providerAmbiguous},
		{"http 404", &smithyhttp.ResponseError{Response: &smithyhttp.Response{Response: &http.Response{StatusCode: 404}}}, providerNotFound},
		{"http 408", &smithyhttp.ResponseError{Response: &smithyhttp.Response{Response: &http.Response{StatusCode: 408}}}, providerAmbiguous},
		{"http 429", &smithyhttp.ResponseError{Response: &smithyhttp.Response{Response: &http.Response{StatusCode: 429}}}, providerAmbiguous},
		{"http 500", &smithyhttp.ResponseError{Response: &smithyhttp.Response{Response: &http.Response{StatusCode: 500}}}, providerAmbiguous},
		{"http 400", &smithyhttp.ResponseError{Response: &smithyhttp.Response{Response: &http.Response{StatusCode: 400}}}, providerDefinitive},
		{"transport", io.ErrUnexpectedEOF, providerAmbiguous},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			if got := classifyProviderError(testCase.err); got != testCase.want {
				t.Fatalf("expected %v, got %v", testCase.want, got)
			}
		})
	}
	if code := providerCode(fakeAPIError{code: "InvalidPart"}); code != "InvalidPart" {
		t.Fatalf("safe code: %q", code)
	}
	if code := providerCode(fakeAPIError{code: "bad code with spaces"}); code != "provider_error" {
		t.Fatalf("unsafe code was not redacted: %q", code)
	}
	if code := providerCode(errors.New("no api error")); code != "provider_error" {
		t.Fatalf("generic code: %q", code)
	}
}

func TestPartReceiptEdgeCases(t *testing.T) {
	manifest := versionedPartManifest{
		Version: partManifestVersion,
		Total:   4,
		Parts: []manifestPart{
			{Number: 1, Bytes: 4, MD5: []byte("0123456789abcdef")},
		},
	}
	if err := matchPartResults(manifest, nil); !errors.Is(err, ErrInvalid) {
		t.Fatalf("empty receipt: %v", err)
	}
	if err := matchPartResults(manifest, []PartResult{{Number: 1, ETag: `"e"`, Bytes: 4}, {Number: 2, ETag: `"e"`, Bytes: 0}}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("zero bytes: %v", err)
	}
	if err := matchPartResults(manifest, []PartResult{{Number: 1, ETag: `"e"`, Bytes: 4}, {Number: 2, ETag: `"e"`, Bytes: maxInt64}}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("overflow: %v", err)
	}
	if err := matchPartResults(manifest, []PartResult{{Number: 1, ETag: "\x01", Bytes: 4}}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("control etag: %v", err)
	}
	if err := matchPartResults(manifest, []PartResult{{Number: 1, ETag: `"e"`, Bytes: 5}}); !errors.Is(err, ErrContractMismatch) {
		t.Fatalf("length mismatch: %v", err)
	}
	long := make([]byte, 600)
	for index := range long {
		long[index] = 'a'
	}
	if validETag(string(long)) {
		t.Fatal("oversized etag was accepted")
	}
	tooMany := make([]PartResult, maxParts+1)
	for index := range tooMany {
		tooMany[index] = PartResult{Number: uint32(index + 1), ETag: `"e"`, Bytes: 1}
	}
	if err := matchPartResults(versionedPartManifest{Total: int64(len(tooMany))}, tooMany); !errors.Is(err, ErrInvalid) {
		t.Fatalf("too many receipts: %v", err)
	}
}

func TestManifestDecodeRejectsCorruptRows(t *testing.T) {
	cases := [][]byte{
		nil,
		[]byte("not-json"),
		[]byte(`{"version":99,"parts":[]}`),
		[]byte(`{"version":1,"parts":[]}`),
		[]byte(`{"version":1,"total_bytes":5,"parts":[{"number":2,"bytes":5,"md5":"MDEyMzQ1Njc4OWFiY2RlZg=="}]}`),
	}
	for index, raw := range cases {
		if _, err := decodePartManifest(raw); !errors.Is(err, ErrConflict) {
			t.Fatalf("case %d: %v", index, err)
		}
	}
	manifest, err := encodePartManifest([]PartIntent{{Number: 1, Bytes: 5, MD5: []byte("0123456789abcdef")}}, 5)
	if err != nil {
		t.Fatalf("encode: %v", err)
	}
	if _, err := decodePartManifest(manifest); err != nil {
		t.Fatalf("round trip: %v", err)
	}
	if err := validateParts([]PartIntent{{Number: 1, Bytes: maxInt64, MD5: make([]byte, 16)}, {Number: 2, Bytes: 1, MD5: make([]byte, 16)}}, 3); !errors.Is(err, ErrInvalid) {
		t.Fatalf("overflowing declaration: %v", err)
	}
}

func TestPresignTTLBounds(t *testing.T) {
	service := &Service{config: Config{PresignTTL: 10 * time.Minute}}
	now := time.Now().UTC()
	if _, err := service.presignTTL(now, now); !errors.Is(err, ErrExpired) {
		t.Fatalf("elapsed object: %v", err)
	}
	if _, err := service.presignTTL(now.Add(500*time.Millisecond), now); !errors.Is(err, ErrExpired) {
		t.Fatalf("sub-second lifetime: %v", err)
	}
	ttl, err := service.presignTTL(now.Add(time.Hour), now)
	if err != nil || ttl != 10*time.Minute {
		t.Fatalf("configured ttl: %v %v", ttl, err)
	}
	service.config.PresignTTL = 8 * 24 * time.Hour
	ttl, err = service.presignTTL(now.Add(9*24*time.Hour), now)
	if err != nil || ttl != maxPresignTTL {
		t.Fatalf("clamped ttl: %v %v", ttl, err)
	}
}

func TestOwnsObjectRejectsForeignBinding(t *testing.T) {
	service := &Service{destination: "bucket|endpoint|prefix"}
	if err := service.ownsObject(store.PayloadObject{Backend: store.ObjectBackendHTTP}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("http backend: %v", err)
	}
	if err := service.ownsObject(store.PayloadObject{Backend: store.ObjectBackendS3, Destination: "other"}); !errors.Is(err, ErrConflict) {
		t.Fatalf("foreign destination: %v", err)
	}
	if err := service.ownsObject(store.PayloadObject{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|prefix"}); err != nil {
		t.Fatalf("matching destination: %v", err)
	}
}

func TestNormalizeConfigDefaultsAndRejects(t *testing.T) {
	cfg, err := normalizeConfig(Config{
		Bucket: " bucket ", Region: " region ", Endpoint: "https://host/",
		Prefix: "/prefix/", PresignTTL: time.Minute,
		AccessKeyID: " key ", SecretAccessKey: " secret ",
	})
	if err != nil {
		t.Fatalf("normalize: %v", err)
	}
	if cfg.Bucket != "bucket" || cfg.Endpoint != "https://host" || cfg.Prefix != "prefix" ||
		cfg.UploadTimeout != 2*time.Minute || cfg.ReadTimeout != 30*time.Second || cfg.Now == nil {
		t.Fatalf("defaults: %+v", cfg)
	}
	if _, err := normalizeConfig(Config{Bucket: "b", Region: "r", AccessKeyID: "a", SecretAccessKey: "s", PresignTTL: time.Minute, Prefix: "a//b"}); !errors.Is(err, ErrInvalid) {
		t.Fatalf("empty prefix segment: %v", err)
	}
	if validPrefix("a\\b") || validPrefix("./a") || validPrefix("") == false {
		t.Fatal("prefix validation is inconsistent")
	}
	if service := (&Service{config: Config{Prefix: "prefix"}}); service.objectKey("abc") != "prefix/abc" {
		t.Fatalf("object key: %q", service.objectKey("abc"))
	}
	if service := (&Service{}); service.objectKey("abc") != "abc" {
		t.Fatalf("empty prefix key: %q", service.objectKey("abc"))
	}
}

// TestProviderURLsArePinnedToTheConfiguredOrigin proves signed provider URLs
// cannot leave the configured origin and cannot downgrade to plaintext outside
// a local test endpoint.
func TestProviderURLsArePinnedToTheConfiguredOrigin(t *testing.T) {
	base := Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute, Endpoint: "https://cos.example.com", ForcePathStyle: true,
	}
	cfg, err := normalizeConfig(base)
	if err != nil {
		t.Fatal(err)
	}
	service := &Service{config: cfg}
	for _, tc := range []struct {
		name string
		url  string
		ok   bool
	}{
		{"same origin https", "https://cos.example.com/bucket/key?signature=x", true},
		{"same host different port", "https://cos.example.com:8443/bucket/key", false},
		{"cross origin https", "https://evil.example/bucket/key", false},
		{"plaintext same origin", "http://cos.example.com/bucket/key", false},
		{"suffix-confusion origin", "https://cos.example.com.evil.example/key", false},
		{"relative url", "/bucket/key", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := service.validateProviderURL(tc.url)
			if tc.ok && err != nil {
				t.Fatalf("url rejected: %v", err)
			}
			if !tc.ok && err == nil {
				t.Fatal("url accepted")
			}
		})
	}

	// Virtual-hosted addressing prefixes the bucket to the configured endpoint;
	// the service endpoint itself is then not the pinned origin.
	virtualHosted, err := normalizeConfig(Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute, Endpoint: "https://cos.example.com",
	})
	if err != nil {
		t.Fatal(err)
	}
	if virtualHosted.providerOrigin != "https://bucket.cos.example.com" {
		t.Fatalf("virtual-hosted origin = %q", virtualHosted.providerOrigin)
	}
	virtualService := &Service{config: virtualHosted}
	if err := virtualService.validateProviderURL("https://bucket.cos.example.com/key?signature=x"); err != nil {
		t.Fatalf("virtual-hosted url rejected: %v", err)
	}
	if err := virtualService.validateProviderURL("https://cos.example.com/bucket/key"); err == nil {
		t.Fatal("path-style url accepted for a virtual-hosted deployment")
	}

	// A local test endpoint is the only allowed plaintext origin.
	loopback, err := normalizeConfig(Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute, Endpoint: "http://127.0.0.1:9000", ForcePathStyle: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := (&Service{config: loopback}).validateProviderURL("http://127.0.0.1:9000/bucket/key"); err != nil {
		t.Fatalf("loopback url rejected: %v", err)
	}
	if _, err := normalizeConfig(Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute, Endpoint: "http://cos.example.com",
	}); err == nil {
		t.Fatal("plaintext non-loopback endpoint was accepted")
	}
	if _, err := normalizeConfig(Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute, Endpoint: "ftp://cos.example.com",
	}); err == nil {
		t.Fatal("non-http endpoint was accepted")
	}
}

func TestProviderContentRequiresMatchingCiphertextDigest(t *testing.T) {
	digest := make([]byte, 32)
	badDigest := make([]byte, 32)
	badDigest[0] = 1
	object := store.PayloadObject{Length: 4, Digest: digest}
	// Content proof is the digest of the actual stored bytes, never the
	// self-attested upload metadata in providerHead.Digest.
	for _, invalid := range []struct {
		name         string
		head         providerHead
		storedLength int64
		storedDigest []byte
	}{
		{name: "no stored digest", head: providerHead{Length: 4}, storedLength: 4},
		{name: "wrong stored bytes", head: providerHead{Length: 4}, storedLength: 4, storedDigest: badDigest},
		{name: "matching metadata but wrong stored bytes", head: providerHead{Length: 4, Digest: digest}, storedLength: 4, storedDigest: badDigest},
		{name: "stored length differs", head: providerHead{Length: 4, Digest: digest}, storedLength: 5, storedDigest: digest},
		{name: "provider head length differs", head: providerHead{Length: 5, Digest: digest}, storedLength: 4, storedDigest: digest},
	} {
		if err := matchStoredContent(object, invalid.head, invalid.storedLength, invalid.storedDigest); !errors.Is(err, ErrFailed) {
			t.Fatalf("%s: unproved content = %v", invalid.name, err)
		}
	}
	if err := matchStoredContent(object, providerHead{Length: 4}, 4, digest); err != nil {
		t.Fatalf("matching ciphertext = %v", err)
	}
}

func TestProviderOriginNormalizesValidAndRejectsInvalidConfig(t *testing.T) {
	origin, err := ProviderOrigin(Config{
		Bucket:          "relay-bucket",
		Region:          "ap-beijing",
		Endpoint:        "https://cos.ap-beijing.myqcloud.com",
		AccessKeyID:     "ak",
		SecretAccessKey: "sk",
		PresignTTL:      10 * time.Minute,
	})
	if err != nil {
		t.Fatalf("valid ProviderOrigin error = %v", err)
	}
	if origin != "https://relay-bucket.cos.ap-beijing.myqcloud.com" {
		t.Fatalf("ProviderOrigin = %q, want https://relay-bucket.cos.ap-beijing.myqcloud.com", origin)
	}
	if _, err := ProviderOrigin(Config{}); err == nil {
		t.Fatal("ProviderOrigin accepted empty config")
	}
}

func TestVerifiedContentCacheGuardsAndEviction(t *testing.T) {
	var nilService *Service
	nilService.rememberVerifiedContent("k", `"e"`, 4, make([]byte, 32))
	nilService.forgetVerifiedContent("k")
	if _, ok := nilService.lookupVerifiedContent("k", `"e"`, 4); ok {
		t.Fatal("nil service returned cache hit")
	}

	service := &Service{}
	digest := make([]byte, 32)
	digest[0] = 0x42
	// Invalid inputs are ignored without panicking.
	service.rememberVerifiedContent("", `"e"`, 4, digest)
	service.rememberVerifiedContent("k", "", 4, digest)
	service.rememberVerifiedContent("k", `"e"`, -1, digest)
	service.rememberVerifiedContent("k", `"e"`, 4, []byte("short"))
	if _, ok := service.lookupVerifiedContent("k", `"e"`, 4); ok {
		t.Fatal("invalid inputs populated cache")
	}
	if _, ok := service.lookupVerifiedContent("", `"e"`, 4); ok {
		t.Fatal("empty key returned hit")
	}

	// Fill to capacity + 1 to exercise bounded LRU eviction: touch key-0 so
	// key-1 becomes least-recently-used and is evicted first.
	keyAt := func(i int) string {
		return "key-" + string(rune(i/256+1)) + "-" + string(rune(i%256+1))
	}
	for i := 0; i < maxVerifiedContentCache; i++ {
		service.rememberVerifiedContent(keyAt(i), `"e"`, 4, digest)
	}
	if _, ok := service.lookupVerifiedContent(keyAt(0), `"e"`, 4); !ok {
		t.Fatal("expected key-0 hit before eviction")
	}
	service.rememberVerifiedContent(keyAt(maxVerifiedContentCache), `"e"`, 4, digest)
	if len(service.verified) != maxVerifiedContentCache {
		t.Fatalf("verified cache size = %d, want %d", len(service.verified), maxVerifiedContentCache)
	}
	if _, ok := service.lookupVerifiedContent(keyAt(0), `"e"`, 4); !ok {
		t.Fatal("recently touched key-0 was evicted")
	}
	if _, ok := service.lookupVerifiedContent(keyAt(1), `"e"`, 4); ok {
		t.Fatal("least-recently-used key-1 was not evicted")
	}
	service.rememberVerifiedContent("target", `"e1"`, 4, digest)
	service.rememberVerifiedContent("target", `"e1"`, 4, digest)
	if _, ok := service.lookupVerifiedContent("target", `"e2"`, 4); ok {
		t.Fatal("mismatched etag returned hit")
	}
	if _, ok := service.lookupVerifiedContent("target", `"e1"`, 5); ok {
		t.Fatal("mismatched length returned hit")
	}
	got, ok := service.lookupVerifiedContent("target", `"e1"`, 4)
	if !ok || len(got) != 32 || got[0] != 0x42 {
		t.Fatalf("expected cache hit, got ok=%v len=%d", ok, len(got))
	}
	service.forgetVerifiedContent("target")
	if _, ok := service.lookupVerifiedContent("target", `"e1"`, 4); ok {
		t.Fatal("forgotten key still hit cache")
	}
}
