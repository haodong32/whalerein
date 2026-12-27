package relay

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// fakeS3Service stands in for services/access/internal/s3payload so the adapter's field
// conversion and outcome mapping are tested without a provider.
type fakeS3Service struct {
	reserveObject store.PayloadObject
	reserveGrants []s3payload.PartGrant
	reserveErr    error
	reserveIn     s3payload.ReserveInput
	reserveParts  []s3payload.PartIntent
	reserveLimits store.PayloadLimits

	finishObject store.PayloadObject
	finishErr    error
	finishID     string
	finishParts  []s3payload.PartResult
	finishNow    time.Time

	plan    s3payload.DownloadPlan
	planErr error
	planID  string

	statLength int64
	statFound  bool
	statDigest []byte
	statErr    error
	statID     string
	statNow    time.Time

	cancelErr  error
	cancelID   string
	recoverErr error
	cleanup    s3payload.CleanupResult
	cleanupErr error
	stats      s3payload.Stats
	statsErr   error
	readyErr   error
}

func (f *fakeS3Service) Ready(context.Context) error { return f.readyErr }

func (f *fakeS3Service) Reserve(_ context.Context, in s3payload.ReserveInput, parts []s3payload.PartIntent, limits store.PayloadLimits) (store.PayloadObject, []s3payload.PartGrant, error) {
	f.reserveIn = in
	f.reserveParts = parts
	f.reserveLimits = limits
	return f.reserveObject, f.reserveGrants, f.reserveErr
}

func (f *fakeS3Service) Finish(_ context.Context, objectID string, parts []s3payload.PartResult, now time.Time) (store.PayloadObject, error) {
	f.finishID = objectID
	f.finishParts = parts
	f.finishNow = now
	return f.finishObject, f.finishErr
}

func (f *fakeS3Service) Plan(_ context.Context, objectID string, _ time.Time) (s3payload.DownloadPlan, error) {
	f.planID = objectID
	return f.plan, f.planErr
}

func (f *fakeS3Service) Stat(_ context.Context, objectID string, now time.Time) (s3payload.ObjectStat, error) {
	f.statID = objectID
	f.statNow = now
	return s3payload.ObjectStat{Length: f.statLength, Found: f.statFound, SHA256: f.statDigest}, f.statErr
}

func (f *fakeS3Service) Cancel(_ context.Context, objectID string, _ time.Time) error {
	f.cancelID = objectID
	return f.cancelErr
}

func (f *fakeS3Service) Recover(context.Context) error { return f.recoverErr }

func (f *fakeS3Service) Cleanup(context.Context) (s3payload.CleanupResult, error) {
	return f.cleanup, f.cleanupErr
}

func (f *fakeS3Service) Stats(context.Context) (s3payload.Stats, error) {
	return f.stats, f.statsErr
}

func TestS3BackendConversionsAndDelegation(t *testing.T) {
	now := testNow.Add(time.Minute)
	expires := testNow.Add(90 * time.Second)
	fake := &fakeS3Service{
		reserveObject: store.PayloadObject{ObjectID: "0123456789abcdef0123456789abcdef", OwnerID: "owner-1", UploadID: "upload-1"},
		reserveGrants: []s3payload.PartGrant{{
			Number: 1, Bytes: 2, MD5: partMD5(1), URL: "https://provider/part", Headers: map[string]string{"Content-MD5": "x"}, ExpiresAt: expires,
		}},
		finishObject: store.PayloadObject{ObjectID: "0123456789abcdef0123456789abcdef", OwnerID: "owner-1"},
		plan: s3payload.DownloadPlan{
			URL: "https://provider/object", Headers: map[string]string{"x": "1"}, ExpiresAt: expires, Length: 4, Digest: digestOf([]byte("body")),
		},
		cleanup: s3payload.CleanupResult{Expired: 1, Deleted: 2, Failed: 3, ReclaimedBytes: 4},
	}
	backend := &S3Backend{
		service: fake, limits: store.PayloadLimits{MaxObjectBytes: 10, MaxHostBytes: 20, MaxNodeBytes: 30, MaxObjects: 4, MaxActiveUploads: 1},
		nodeID: "node-1", ownerID: "owner-1", now: func() time.Time { return now }, client: &http.Client{},
	}
	if backend.Mode() != BackendS3 {
		t.Fatal("mode")
	}
	if err := backend.Ready(context.Background()); err != nil {
		t.Fatal(err)
	}

	input := payload.ReserveInput{
		ObjectID: "0123456789abcdef0123456789abcdef", HostID: "host-1", DeviceID: "device-1",
		AppSession: "session-1", ChannelID: "channel-1", RequestID: "request-1", MessageID: "message-1",
		EventID: "event-1", Purpose: "PAYLOAD_PURPOSE_RESULT", PartID: "part-1",
		Length: 2, ReservedBytes: 2, Digest: partMD5(7), ParentDeadline: expires,
	}
	object, grants, err := backend.Reserve(context.Background(), input, []PartIntent{{Number: 1, Bytes: 2, MD5: partMD5(1)}})
	if err != nil {
		t.Fatal(err)
	}
	if object.UploadID != "upload-1" || len(grants) != 1 || grants[0].URL != "https://provider/part" ||
		grants[0].Headers["Content-MD5"] != "x" {
		t.Fatalf("reserve = %+v %+v", object, grants)
	}
	if fake.reserveIn.NodeID != "node-1" || fake.reserveIn.OwnerID != "owner-1" ||
		fake.reserveIn.ExpiresAt != expires || fake.reserveIn.RequestID != "request-1" ||
		len(fake.reserveParts) != 1 || fake.reserveLimits.MaxObjects != 4 {
		t.Fatalf("converted reserve input = %+v parts=%+v limits=%+v", fake.reserveIn, fake.reserveParts, fake.reserveLimits)
	}

	finished, err := backend.Finish(context.Background(), payload.Ref{ObjectID: "0123456789abcdef0123456789abcdef"},
		[]PartResult{{Number: 1, ETag: "etag", Bytes: 2}})
	if err != nil || finished.ObjectID == "" {
		t.Fatalf("finish = %+v %v", finished, err)
	}
	if fake.finishID != object.ObjectID || len(fake.finishParts) != 1 || fake.finishParts[0].ETag != "etag" ||
		!fake.finishNow.Equal(now) {
		t.Fatalf("converted finish = %q %+v %v", fake.finishID, fake.finishParts, fake.finishNow)
	}

	plan, err := backend.Plan(context.Background(), payload.Ref{ObjectID: object.ObjectID})
	if err != nil || plan.URL != "https://provider/object" || plan.Headers["x"] != "1" || plan.Length != 4 {
		t.Fatalf("plan = %+v %v", plan, err)
	}
	if fake.planID != object.ObjectID {
		t.Fatalf("plan id = %q", fake.planID)
	}

	if err := backend.Cancel(context.Background(), payload.Ref{ObjectID: object.ObjectID}); err != nil || fake.cancelID != object.ObjectID {
		t.Fatalf("cancel = %v id=%q", err, fake.cancelID)
	}
	if err := backend.Recover(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := backend.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup = %v", err)
	}

	// The wrong-mode operations fail explicitly and never emulate a transfer.
	if err := backend.Write(context.Background(), payload.Ref{}, strings.NewReader("x")); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("write = %v", err)
	}
	if _, _, err := backend.Open(context.Background(), payload.Ref{}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("open = %v", err)
	}
}

func TestS3BackendErrorsAreTranslated(t *testing.T) {
	backend := &S3Backend{
		service: &fakeS3Service{planErr: s3payload.ErrPending},
		now:     func() time.Time { return testNow },
		client:  &http.Client{},
	}
	if _, err := backend.Plan(context.Background(), payload.Ref{ObjectID: "x"}); !errors.Is(err, ErrPendingVerification) {
		t.Fatalf("plan pending = %v", err)
	}
}

func TestNewS3BackendAndReady(t *testing.T) {
	cfg := s3payload.Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute,
	}
	backend, err := NewS3Backend(context.Background(), cfg, &store.Store{},
		store.PayloadLimits{MaxObjectBytes: 1, MaxHostBytes: 2, MaxNodeBytes: 3, MaxObjects: 4, MaxActiveUploads: 1},
		"node-1", "owner-1", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if backend.Mode() != BackendS3 {
		t.Fatal("mode")
	}
	if err := backend.Ready(context.Background()); err != nil {
		t.Fatal(err)
	}
}

func TestS3BackendUploadPart(t *testing.T) {
	var gotMD5 string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotMD5 = r.Header.Get("Content-MD5")
		w.Header().Set("ETag", `"etag-1"`)
		w.WriteHeader(http.StatusOK)
	}))
	defer server.Close()

	backend := &S3Backend{client: server.Client()}
	result, err := backend.UploadPart(context.Background(), PartGrant{
		Number: 1, Bytes: 4, URL: server.URL, Headers: map[string]string{"Content-MD5": "checksum"},
	}, strings.NewReader("body"))
	if err != nil {
		t.Fatal(err)
	}
	if result.Number != 1 || result.Bytes != 4 || result.ETag != `"etag-1"` || gotMD5 != "checksum" {
		t.Fatalf("result = %+v md5=%q", result, gotMD5)
	}

	if _, err := backend.UploadPart(context.Background(), PartGrant{Number: 1, Bytes: 4}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("empty url = %v", err)
	}
	if _, err := backend.UploadPart(context.Background(), PartGrant{Number: 1, Bytes: 4, URL: "://bad"}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("bad url = %v", err)
	}

	unconfigured := &S3Backend{}
	if _, err := unconfigured.UploadPart(context.Background(), PartGrant{
		Number: 1, Bytes: 4, URL: server.URL,
	}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("unconfigured provider client = %v", err)
	}

	noETag := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer noETag.Close()
	if _, err := backend.UploadPart(context.Background(), PartGrant{Number: 1, Bytes: 4, URL: noETag.URL}, strings.NewReader("body")); !errors.Is(err, ErrContractMismatch) {
		t.Fatalf("no etag = %v", err)
	}

	rejected := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusForbidden)
	}))
	defer rejected.Close()
	if _, err := backend.UploadPart(context.Background(), PartGrant{Number: 1, Bytes: 4, URL: rejected.URL}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("rejected = %v", err)
	}
}

func TestTranslateS3Errors(t *testing.T) {
	cases := []struct {
		name string
		in   error
		want error
	}{
		{"pending", s3payload.ErrPending, ErrPendingVerification},
		{"unavailable", s3payload.ErrUnavailable, ErrProviderUnavailable},
		{"backend", s3payload.ErrBackendMismatch, ErrBackendMismatch},
		{"contract", s3payload.ErrContractMismatch, ErrContractMismatch},
		{"invalid", s3payload.ErrInvalid, ErrInvalid},
		{"too large", s3payload.ErrTooLarge, ErrTooLarge},
		{"quota", s3payload.ErrQuota, ErrQuota},
		{"capacity", s3payload.ErrCapacity, ErrQuota},
		{"not found", s3payload.ErrNotFound, ErrNotFound},
		{"expired", s3payload.ErrExpired, ErrExpired},
		{"failed", s3payload.ErrFailed, ErrConflict},
		{"conflict", s3payload.ErrConflict, ErrConflict},
		{"not ready", s3payload.ErrNotReady, ErrConflict},
		{"duplicate", s3payload.ErrDuplicate, ErrConflict},
		{"length", s3payload.ErrLengthMismatch, ErrConflict},
		{"store not found", store.ErrNotFound, ErrNotFound},
		{"store conflict", store.ErrConflict, ErrConflict},
		{"store duplicate", store.ErrPayloadDuplicate, ErrConflict},
		{"store scope", store.ErrPayloadScopeMismatch, ErrForbidden},
		{"deadline", context.DeadlineExceeded, ErrProviderUnavailable},
		{"canceled", context.Canceled, ErrProviderUnavailable},
		{"relay provider", ErrProviderUnavailable, ErrProviderUnavailable},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			if got := translateS3Error(test.in); !errors.Is(got, test.want) {
				t.Fatalf("got %v, want %v", got, test.want)
			}
		})
	}
	raw := errors.New("raw provider detail")
	if got := translateS3Error(raw); !errors.Is(got, raw) {
		t.Fatal("raw error must pass through")
	}
	if translateS3Error(nil) != nil {
		t.Fatal("nil must stay nil")
	}
}

func TestS3PartConversionHelpers(t *testing.T) {
	if s3PartIntents(nil) != nil || s3PartResults(nil) != nil || relayPartGrants(nil) != nil || cloneHeaders(nil) != nil {
		t.Fatal("empty conversions must stay nil")
	}
	intents := s3PartIntents([]PartIntent{{Number: 1, Bytes: 2, MD5: partMD5(1)}})
	if len(intents) != 1 || intents[0].Bytes != 2 {
		t.Fatalf("intents = %+v", intents)
	}
	results := s3PartResults([]PartResult{{Number: 1, ETag: "etag", Bytes: 2}})
	if len(results) != 1 || results[0].ETag != "etag" {
		t.Fatalf("results = %+v", results)
	}
	grants := relayPartGrants([]s3payload.PartGrant{{Number: 1, Bytes: 2, MD5: partMD5(1), URL: "u", Headers: map[string]string{"a": "b"}}})
	if len(grants) != 1 || grants[0].URL != "u" || grants[0].Headers["a"] != "b" {
		t.Fatalf("grants = %+v", grants)
	}
	headers := cloneHeaders(map[string]string{"a": "b"})
	headers["a"] = "c"
	if headers["a"] != "c" {
		t.Fatal("clone must be independent")
	}
}

func TestS3BackendStatUsesProviderMetadata(t *testing.T) {
	now := testNow.Add(time.Minute)
	fake := &fakeS3Service{statLength: 7, statFound: true}
	backend := &S3Backend{service: fake, now: func() time.Time { return now }}
	stat, err := backend.Stat(context.Background(), payload.Ref{ObjectID: "0123456789abcdef0123456789abcdef"})
	if err != nil || !stat.Found || stat.Length != 7 {
		t.Fatalf("stat = %+v %v", stat, err)
	}
	if fake.statID != "0123456789abcdef0123456789abcdef" || !fake.statNow.Equal(now) {
		t.Fatalf("stat delegation = %q %v", fake.statID, fake.statNow)
	}

	fake.statErr = s3payload.ErrNotFound
	if _, err := backend.Stat(context.Background(), payload.Ref{ObjectID: "0123456789abcdef0123456789abcdef"}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("not found stat = %v", err)
	}
	fake.statErr = s3payload.ErrUnavailable
	if _, err := backend.Stat(context.Background(), payload.Ref{ObjectID: "0123456789abcdef0123456789abcdef"}); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("unavailable stat = %v", err)
	}
}

func TestAccessHTTPBackendUnsupportedOperations(t *testing.T) {
	backend := NewAccessHTTPBackend(&fakePayloads{})
	if backend.Mode() != BackendAccessHTTP {
		t.Fatal("mode")
	}
	if _, _, err := backend.Reserve(context.Background(), payload.ReserveInput{}, []PartIntent{{Number: 1}}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("reserve parts = %v", err)
	}
	if _, err := backend.Finish(context.Background(), payload.Ref{}, []PartResult{{Number: 1}}); !errors.Is(err, ErrContractMismatch) {
		t.Fatalf("finish parts = %v", err)
	}
	if _, err := backend.Plan(context.Background(), payload.Ref{}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("plan = %v", err)
	}
	if _, err := backend.UploadPart(context.Background(), PartGrant{}, io.Reader(nil)); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("part = %v", err)
	}
	if err := backend.Recover(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := backend.Cleanup(context.Background()); err != nil {
		t.Fatalf("cleanup = %v", err)
	}
}

func TestS3BackendRecoverRecordsProviderFailure(t *testing.T) {
	metrics := diagnostics.NewMetrics()
	fake := &fakeS3Service{recoverErr: s3payload.ErrUnavailable}
	backend := &S3Backend{service: fake, metrics: metrics}
	if err := backend.Recover(context.Background()); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("recover = %v", err)
	}
	if got := testutil.ToFloat64(metrics.PayloadReconcileActions.WithLabelValues("failures")); got != 1 {
		t.Fatalf("reconciliation failures = %v, want 1", got)
	}
}

// TestS3BackendCleanupPublishesResultAndGauges proves S3 cleanup outcomes are
// counted instead of discarded, and that S3-mode capacity gauges are exported.
func TestS3BackendCleanupPublishesResultAndGauges(t *testing.T) {
	metrics := diagnostics.NewMetrics()
	fake := &fakeS3Service{
		cleanup: s3payload.CleanupResult{Expired: 1, Deleted: 2, Failed: 3, ReclaimedBytes: 8},
		stats: s3payload.Stats{
			ReadyBytes: 11, ReservedBytes: 12, ExpiredBytes: 13, ChargedBytes: 36,
			ReadyObjects: 2, ReservedObjects: 3, ActiveUploads: 1,
			PendingCleanup: 4, OldestExpiredBacklog: 90 * time.Second,
		},
	}
	backend := &S3Backend{service: fake, now: func() time.Time { return testNow }, metrics: metrics}
	if err := backend.Cleanup(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := testutil.ToFloat64(metrics.PayloadCleanupDeleted); got != 2 {
		t.Fatalf("cleanup deleted = %v, want 2", got)
	}
	if got := testutil.ToFloat64(metrics.PayloadCleanupRetries); got != 3 {
		t.Fatalf("cleanup retries = %v, want 3", got)
	}
	if got := testutil.ToFloat64(metrics.PayloadCleanupReclaimed); got != 8 {
		t.Fatalf("cleanup reclaimed = %v, want 8", got)
	}
	if got := testutil.ToFloat64(metrics.S3PayloadReadyBytes); got != 11 {
		t.Fatalf("s3 ready bytes = %v, want 11", got)
	}
	if got := testutil.ToFloat64(metrics.S3PayloadReservedBytes); got != 12 {
		t.Fatalf("s3 reserved bytes = %v, want 12", got)
	}
	if got := testutil.ToFloat64(metrics.S3PayloadPendingCleanup); got != 4 {
		t.Fatalf("s3 pending cleanup = %v, want 4", got)
	}
	if got := testutil.ToFloat64(metrics.S3PayloadObjects.WithLabelValues("reserved")); got != 3 {
		t.Fatalf("s3 reserved objects = %v, want 3", got)
	}
	if got := testutil.ToFloat64(metrics.S3PayloadExpiredBacklog); got != 90 {
		t.Fatalf("s3 backlog = %v, want 90", got)
	}
}

// TestS3BackendUploadPartPinsOriginAndRedirects proves a direct part PUT can
// only reach the configured provider origin and cannot follow a redirect to a
// foreign host.
func TestS3BackendUploadPartPinsOriginAndRedirects(t *testing.T) {
	backend := &S3Backend{
		client:         newProviderHTTPClient(2 * time.Second),
		providerOrigin: "https://provider.example",
	}
	if _, err := backend.UploadPart(context.Background(), PartGrant{
		Number: 1, Bytes: 4, URL: "https://evil.example/part",
	}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("cross-origin grant = %v, want ErrProviderUnavailable", err)
	}
	if _, err := backend.UploadPart(context.Background(), PartGrant{
		Number: 1, Bytes: 4, URL: "http://provider.example/part",
	}, strings.NewReader("body")); !errors.Is(err, ErrProviderUnavailable) {
		t.Fatalf("plaintext grant = %v, want ErrProviderUnavailable", err)
	}

	target := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		t.Error("part PUT reached the redirect target")
	}))
	defer target.Close()
	redirect := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, target.URL+"/part", http.StatusTemporaryRedirect)
	}))
	defer redirect.Close()
	origin := &S3Backend{client: newProviderHTTPClient(2 * time.Second), providerOrigin: redirect.URL}
	if _, err := origin.UploadPart(context.Background(), PartGrant{
		Number: 1, Bytes: 4, URL: redirect.URL + "/part",
	}, strings.NewReader("body")); err == nil {
		t.Fatal("cross-origin redirect was followed")
	}
}

func TestS3BackendReserveClampsParentDeadlineToMaxRetention(t *testing.T) {
	now := testNow.UTC()
	retention := 10 * time.Minute
	fake := &fakeS3Service{
		reserveObject: store.PayloadObject{ObjectID: "0123456789abcdef0123456789abcdef", OwnerID: "owner-1"},
	}
	backend := &S3Backend{
		service: fake,
		nodeID:  "node-1",
		ownerID: "owner-1",
		now:     func() time.Time { return now },
		client:  &http.Client{},
	}
	backend.SetMaxRetention(retention)

	// ParentDeadline beyond now + retention is clamped to now + retention.
	_, _, err := backend.Reserve(context.Background(), payload.ReserveInput{
		ObjectID:       "0123456789abcdef0123456789abcdef",
		ParentDeadline: now.Add(time.Hour),
	}, nil)
	if err != nil {
		t.Fatalf("reserve long deadline: %v", err)
	}
	if !fake.reserveIn.ExpiresAt.Equal(now.Add(retention)) {
		t.Fatalf("clamped expiry = %v, want %v", fake.reserveIn.ExpiresAt, now.Add(retention))
	}

	// ParentDeadline shorter than now + retention remains unchanged.
	shortDeadline := now.Add(3 * time.Minute)
	_, _, err = backend.Reserve(context.Background(), payload.ReserveInput{
		ObjectID:       "0123456789abcdef0123456789abcdef",
		ParentDeadline: shortDeadline,
	}, nil)
	if err != nil {
		t.Fatalf("reserve short deadline: %v", err)
	}
	if !fake.reserveIn.ExpiresAt.Equal(shortDeadline) {
		t.Fatalf("short expiry = %v, want %v", fake.reserveIn.ExpiresAt, shortDeadline)
	}

	// A zero ParentDeadline is bounded to now + retention instead of being
	// left unbounded.
	_, _, err = backend.Reserve(context.Background(), payload.ReserveInput{
		ObjectID: "0123456789abcdef0123456789abcdef",
	}, nil)
	if err != nil {
		t.Fatalf("reserve zero deadline: %v", err)
	}
	if !fake.reserveIn.ExpiresAt.Equal(now.Add(retention)) {
		t.Fatalf("zero-deadline expiry = %v, want %v", fake.reserveIn.ExpiresAt, now.Add(retention))
	}
}
