package s3payload_test

import (
	"bytes"
	"context"
	"crypto/md5"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

type fixture struct {
	t       *testing.T
	fake    *fakeS3
	db      *storetest.DB
	store   *store.Store
	cfg     s3payload.Config
	service *s3payload.Service
	now     time.Time
}

func newFixture(t *testing.T) *fixture {
	t.Helper()
	st, db := storetest.NewSQLite(t)
	fake := newFakeS3(t)
	f := &fixture{
		t:     t,
		fake:  fake,
		db:    db,
		store: st,
		now:   time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC),
	}
	cfg := s3payload.Config{
		Bucket:          fake.bucket,
		Region:          fake.region,
		Endpoint:        fake.server.URL,
		Prefix:          "whalerein-relay",
		ForcePathStyle:  true,
		PresignTTL:      10 * time.Minute,
		AccessKeyID:     fake.accessKey,
		SecretAccessKey: fake.secretKey,
		UploadTimeout:   5 * time.Second,
		ReadTimeout:     5 * time.Second,
		Now:             func() time.Time { return f.now },
		HTTPClient:      fake.server.Client(),
	}
	service, err := s3payload.New(context.Background(), cfg, st, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatalf("new s3 payload service: %v", err)
	}
	f.cfg = cfg
	f.service = service
	return f
}

func (f *fixture) restartService() {
	f.t.Helper()
	service, err := s3payload.New(context.Background(), f.cfg, f.store, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		f.t.Fatalf("restart s3 payload service: %v", err)
	}
	f.service = service
}

func objectID(seed int) string { return fmt.Sprintf("%032x", seed) }

func payloadDigest(bodies ...[]byte) []byte {
	hasher := sha256.New()
	for _, body := range bodies {
		hasher.Write(body)
	}
	return hasher.Sum(nil)
}

func partsOf(bodies ...[]byte) []s3payload.PartIntent {
	parts := make([]s3payload.PartIntent, len(bodies))
	for index, body := range bodies {
		sum := md5.Sum(body)
		parts[index] = s3payload.PartIntent{Number: uint32(index + 1), Bytes: int64(len(body)), MD5: sum[:]}
	}
	return parts
}

// execSQL lets a test corrupt durable metadata that production code only ever
// writes through a validating statement.
func (f *fixture) execSQL(statement string, args ...any) {
	f.t.Helper()
	db, err := sql.Open("sqlite", f.db.SQLitePath)
	if err != nil {
		f.t.Fatalf("open raw sqlite: %v", err)
	}
	defer func() { _ = db.Close() }()
	if _, err := db.Exec(statement, args...); err != nil {
		f.t.Fatalf("raw sqlite exec: %v", err)
	}
}

func (f *fixture) limits() store.PayloadLimits {
	return store.PayloadLimits{
		MaxObjectBytes:   1 << 20,
		MaxHostBytes:     4 << 20,
		MaxNodeBytes:     8 << 20,
		MaxObjects:       16,
		MaxActiveUploads: 16,
	}
}

func (f *fixture) reserveInput(seed int, bodies ...[]byte) s3payload.ReserveInput {
	total := 0
	for _, body := range bodies {
		total += len(body)
	}
	return s3payload.ReserveInput{
		ObjectID:      objectID(seed),
		NodeID:        "node-1",
		OwnerID:       "node-1",
		HostID:        "host-1",
		DeviceID:      "device-1",
		RequestID:     fmt.Sprintf("request-%d", seed),
		Purpose:       "result",
		Length:        int64(total),
		ReservedBytes: int64(total),
		Digest:        payloadDigest(bodies...),
		ExpiresAt:     f.now.Add(time.Hour),
	}
}

func (f *fixture) reserve(seed int, bodies ...[]byte) (store.PayloadObject, []s3payload.PartGrant) {
	f.t.Helper()
	object, grants, err := f.service.Reserve(context.Background(), f.reserveInput(seed, bodies...), partsOf(bodies...), f.limits())
	if err != nil {
		f.t.Fatalf("reserve: %v", err)
	}
	return object, grants
}

func (f *fixture) upload(grant s3payload.PartGrant, body []byte) (*http.Response, error) {
	request, err := http.NewRequest(http.MethodPut, grant.URL, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	for name, value := range grant.Headers {
		request.Header.Set(name, value)
	}
	return f.fake.server.Client().Do(request)
}

func (f *fixture) uploadOK(grant s3payload.PartGrant, body []byte) string {
	f.t.Helper()
	response, err := f.upload(grant, body)
	if err != nil {
		f.t.Fatalf("upload part: %v", err)
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode != http.StatusOK {
		f.t.Fatalf("upload part status: %d", response.StatusCode)
	}
	etag := response.Header.Get("ETag")
	if etag == "" {
		f.t.Fatal("upload part returned no etag")
	}
	return etag
}

func (f *fixture) results(grants []s3payload.PartGrant, bodies ...[]byte) []s3payload.PartResult {
	f.t.Helper()
	results := make([]s3payload.PartResult, len(grants))
	for index, grant := range grants {
		results[index] = s3payload.PartResult{
			Number: grant.Number,
			ETag:   f.uploadOK(grant, bodies[index]),
			Bytes:  grant.Bytes,
		}
	}
	return results
}

func (f *fixture) finish(seed int, parts []s3payload.PartResult) (store.PayloadObject, error) {
	return f.service.Finish(context.Background(), objectID(seed), parts, f.now)
}

func (f *fixture) stored(seed int) store.PayloadObject {
	f.t.Helper()
	object, err := f.store.GetPayload(context.Background(), objectID(seed))
	if err != nil {
		f.t.Fatalf("get payload: %v", err)
	}
	return object
}

func (f *fixture) stats() s3payload.Stats {
	f.t.Helper()
	stats, err := f.service.Stats(context.Background())
	if err != nil {
		f.t.Fatalf("stats: %v", err)
	}
	return stats
}

func (f *fixture) assertNoSignatureFailures() {
	f.t.Helper()
	if count := f.fake.failureCount(); count != 0 {
		f.t.Fatalf("fake provider rejected %d signatures", count)
	}
}

func readBody(t *testing.T, response *http.Response) []byte {
	t.Helper()
	defer func() { _ = response.Body.Close() }()
	body, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatalf("read response body: %v", err)
	}
	return body
}

func download(t *testing.T, plan s3payload.DownloadPlan) []byte {
	t.Helper()
	request, err := http.NewRequest(http.MethodGet, plan.URL, nil)
	if err != nil {
		t.Fatalf("plan request: %v", err)
	}
	for name, value := range plan.Headers {
		request.Header.Set(name, value)
	}
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatalf("download: %v", err)
	}
	if response.StatusCode != http.StatusOK {
		t.Fatalf("download status: %d", response.StatusCode)
	}
	return readBody(t, response)
}

func TestReserveFinishPlanOnePart(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	object, grants := f.reserve(1, body)

	if object.Backend != store.ObjectBackendS3 {
		t.Fatalf("backend: %q", object.Backend)
	}
	if object.UploadID == "" || object.UploadKey != "whalerein-relay/"+objectID(1) || object.Destination == "" {
		t.Fatalf("reservation identity was not persisted: %+v", object)
	}
	if len(object.PartManifest) == 0 {
		t.Fatal("part manifest was not frozen")
	}
	if len(grants) != 1 || grants[0].Number != 1 || grants[0].Bytes != int64(len(body)) {
		t.Fatalf("grant shape: %+v", grants)
	}
	expectedMD5 := base64MD5(body)
	if grants[0].Headers["Content-MD5"] != expectedMD5 || grants[0].Headers["Content-Length"] != "5" {
		t.Fatalf("grant headers: %+v", grants[0].Headers)
	}
	parsed, err := url.Parse(grants[0].URL)
	if err != nil {
		t.Fatalf("grant url: %v", err)
	}
	signedHeaders := parsed.Query().Get("X-Amz-SignedHeaders")
	if !strings.Contains(signedHeaders, "content-length") || !strings.Contains(signedHeaders, "content-md5") {
		t.Fatalf("part signature does not cover length and md5: %q", signedHeaders)
	}
	if parsed.Path != "/test-bucket/whalerein-relay/"+objectID(1) {
		t.Fatalf("path style url: %q", parsed.Path)
	}

	etag := f.uploadOK(grants[0], body)
	ready, err := f.finish(1, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}})
	if err != nil {
		t.Fatalf("finish: %v", err)
	}
	if ready.State != store.PayloadReady || ready.ReadyAt == nil {
		t.Fatalf("ready state: %+v", ready)
	}

	plan, err := f.service.Plan(context.Background(), objectID(1), f.now)
	if err != nil {
		t.Fatalf("plan: %v", err)
	}
	if plan.Length != 5 || !bytes.Equal(plan.Digest, object.Digest) {
		t.Fatalf("plan metadata: %+v", plan)
	}
	if plan.ExpiresAt.After(f.now.Add(10 * time.Minute)) {
		t.Fatalf("plan outlived the configured ttl: %v", plan.ExpiresAt)
	}
	if got := download(t, plan); !bytes.Equal(got, body) {
		t.Fatalf("downloaded body: %q", got)
	}
	// The bucket is private: the bare path without the signed query is denied.
	response, err := http.Get(parsed.Scheme + "://" + parsed.Host + parsed.Path)
	if err != nil {
		t.Fatalf("unsigned get: %v", err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusForbidden {
		t.Fatalf("unsigned download status: %d", response.StatusCode)
	}

	stats := f.stats()
	if stats.ReadyObjects != 1 || stats.ChargedBytes != 5 || stats.ActiveUploads != 0 {
		t.Fatalf("stats: %+v", stats)
	}
	f.assertNoSignatureFailures()
}

func TestReserveFinishMultiPartAndTTLClamp(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world"), []byte("!!")}
	object, grants := f.reserve(2, bodies...)
	if len(grants) != 3 {
		t.Fatalf("grant count: %d", len(grants))
	}
	parsed, err := url.Parse(grants[0].URL)
	if err != nil {
		t.Fatalf("grant url: %v", err)
	}
	if parsed.Query().Get("partNumber") != "1" || parsed.Query().Get("uploadId") != object.UploadID {
		t.Fatalf("grant query: %q", parsed.RawQuery)
	}
	results := f.results(grants, bodies...)
	ready, err := f.finish(2, results)
	if err != nil {
		t.Fatalf("finish: %v", err)
	}
	if ready.Length != 12 {
		t.Fatalf("ready length: %d", ready.Length)
	}
	plan, err := f.service.Plan(context.Background(), objectID(2), f.now)
	if err != nil {
		t.Fatalf("plan: %v", err)
	}
	if got := download(t, plan); !bytes.Equal(got, bytes.Join(bodies, nil)) {
		t.Fatalf("downloaded body: %q", got)
	}
	f.assertNoSignatureFailures()
}

func TestPlanClampsTTLToObjectLifetimeAndExpires(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	in := f.reserveInput(3, body)
	in.ExpiresAt = f.now.Add(90 * time.Second)
	parts := partsOf(body)
	_, grants, err := f.service.Reserve(context.Background(), in, parts, f.limits())
	if err != nil {
		t.Fatalf("reserve: %v", err)
	}
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(3, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	plan, err := f.service.Plan(context.Background(), objectID(3), f.now)
	if err != nil {
		t.Fatalf("plan: %v", err)
	}
	if expiry := parsedExpiry(t, plan.URL); expiry > 90 || expiry < 85 {
		t.Fatalf("presign ttl was not clamped to the object lifetime: %d", expiry)
	}
	if plan.ExpiresAt.After(f.now.Add(90 * time.Second)) {
		t.Fatalf("plan expiry exceeded object lifetime: %v", plan.ExpiresAt)
	}
	f.now = f.now.Add(2 * time.Minute)
	if _, err := f.service.Plan(context.Background(), objectID(3), f.now); !errors.Is(err, s3payload.ErrExpired) {
		t.Fatalf("expected expired plan, got %v", err)
	}
}

func TestWrongPartMD5AndLength(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(4, body)

	// Same declared length, different body: the signed MD5 no longer matches.
	response, err := f.upload(grants[0], []byte("wrong"))
	if err != nil {
		t.Fatalf("bad digest upload: %v", err)
	}
	badBody := readBody(t, response)
	if response.StatusCode != http.StatusBadRequest || !strings.Contains(string(badBody), "BadDigest") {
		t.Fatalf("expected BadDigest, got %d %s", response.StatusCode, badBody)
	}

	// A different body length invalidates the signed Content-Length.
	response, err = f.upload(grants[0], []byte("helloo"))
	if err != nil {
		t.Fatalf("bad length upload: %v", err)
	}
	_ = response.Body.Close()
	if response.StatusCode == http.StatusOK {
		t.Fatal("upload with a different length was accepted")
	}

	// The failed attempts stored nothing; a correct upload still completes.
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(4, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
}

func TestReplayedPartAfterComplete(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(5, body)
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(5, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	response, err := f.upload(grants[0], body)
	if err != nil {
		t.Fatalf("replayed part: %v", err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusNotFound {
		t.Fatalf("expected NoSuchUpload after completion, got %d", response.StatusCode)
	}
	// A repeated Finish is idempotent and does not call the provider again.
	_, completesBefore, _, _ := f.fake.counters()
	ready, err := f.finish(5, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}})
	if err != nil {
		t.Fatalf("repeated finish: %v", err)
	}
	_, completesAfter, _, _ := f.fake.counters()
	if ready.State != store.PayloadReady || completesAfter != completesBefore {
		t.Fatal("repeated finish was not idempotent")
	}
}

func TestAbortKillsStalledPartAndReleasesOnce(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	_, grants := f.reserve(6, bodies...)
	f.uploadOK(grants[0], bodies[0])
	if err := f.service.Cancel(context.Background(), objectID(6), f.now); err != nil {
		t.Fatalf("cancel: %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatal("abort left a multipart upload behind")
	}
	response, err := f.upload(grants[1], bodies[1])
	if err != nil {
		t.Fatalf("stalled part upload: %v", err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusNotFound {
		t.Fatalf("part upload after abort status: %d", response.StatusCode)
	}
	stats := f.stats()
	if stats.ChargedBytes != 0 || stats.DeletedObjects != 1 || stats.PendingCleanup != 0 {
		t.Fatalf("charge was not released exactly once: %+v", stats)
	}
	// Repeating cancel must not double-release or call the provider again.
	_, _, abortsBefore, _ := f.fake.counters()
	if err := f.service.Cancel(context.Background(), objectID(6), f.now); err != nil {
		t.Fatalf("repeat cancel: %v", err)
	}
	_, _, abortsAfter, _ := f.fake.counters()
	if abortsAfter != abortsBefore {
		t.Fatal("repeat cancel reached the provider")
	}
	if stats := f.stats(); stats.ChargedBytes != 0 {
		t.Fatalf("repeat cancel changed accounting: %+v", stats)
	}
}

func TestLostCompleteResponseStaysPendingThenRecover(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	_, grants := f.reserve(7, bodies...)
	results := f.results(grants, bodies...)

	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(7, results); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending finish, got %v", err)
	}
	stored := f.stored(7)
	if stored.State != store.PayloadReserved {
		t.Fatalf("lost response published the object: %s", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes == 0 || stats.ReconciliationPending != 1 || stats.ReadyObjects != 0 {
		t.Fatalf("pending state lost its charge: %+v", stats)
	}
	if _, err := f.service.Plan(context.Background(), objectID(7), f.now); !errors.Is(err, s3payload.ErrNotReady) {
		t.Fatalf("pending object was plannable: %v", err)
	}

	f.fake.setFailure(&f.fake.completeHangup, false)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if stored := f.stored(7); stored.State != store.PayloadReady {
		t.Fatalf("recover did not publish the completed object: %s", stored.State)
	}
	plan, err := f.service.Plan(context.Background(), objectID(7), f.now)
	if err != nil {
		t.Fatalf("plan after recover: %v", err)
	}
	if got := download(t, plan); !bytes.Equal(got, bytes.Join(bodies, nil)) {
		t.Fatalf("recovered body: %q", got)
	}
	f.assertNoSignatureFailures()
}

func TestCleanupReleasesChargeOnceAndRetriesUncertainty(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(8, body)
	_, _ = f.reserve(9, body)
	f.now = f.now.Add(2 * time.Hour)

	f.fake.setFailure(&f.fake.failDelete, true)
	result, err := f.service.Cleanup(context.Background())
	if err == nil {
		t.Fatal("cleanup reported success while deletion failed")
	}
	if result.Failed != 2 || result.Deleted != 0 || result.ReclaimedBytes != 0 {
		t.Fatalf("failed cleanup result: %+v", result)
	}
	if stats := f.stats(); stats.ChargedBytes != 10 || stats.PendingCleanup != 2 {
		t.Fatalf("uncertain cleanup released quota: %+v", stats)
	}

	f.fake.setFailure(&f.fake.failDelete, false)
	f.now = f.now.Add(3 * time.Minute)
	result, err = f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup retry: %v", err)
	}
	if result.Deleted != 2 || result.ReclaimedBytes != 10 {
		t.Fatalf("cleanup result: %+v", result)
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.DeletedObjects != 2 {
		t.Fatalf("cleanup did not release exactly once: %+v", stats)
	}

	result, err = f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("repeat cleanup: %v", err)
	}
	if result.Deleted != 0 || result.ReclaimedBytes != 0 {
		t.Fatalf("repeat cleanup released again: %+v", result)
	}
}

func TestReserveFailureSchedulesBoundedCleanup(t *testing.T) {
	f := newFixture(t)
	f.fake.setFailure(&f.fake.failCreate, true)
	body := []byte("hello")
	_, _, err := f.service.Reserve(context.Background(), f.reserveInput(10, body), partsOf(body), f.limits())
	if !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("expected unavailable reserve, got %v", err)
	}
	stored := f.stored(10)
	if stored.State != store.PayloadExpired {
		t.Fatalf("failed preparation was not scheduled: %s", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes != 5 || stats.PendingCleanup != 1 {
		t.Fatalf("failed preparation lost its charge: %+v", stats)
	}
	f.fake.setFailure(&f.fake.failCreate, false)
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("orphan cleanup result: %+v", result)
	}
	if stats := f.stats(); stats.ChargedBytes != 0 {
		t.Fatalf("orphan charge remained: %+v", stats)
	}
}

func TestDefinitiveFinishFailureKeepsChargeUntilCleanup(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(11, body)
	f.uploadOK(grants[0], body)
	// A fabricated but well-formed ETag makes the provider reject completion.
	_, err := f.finish(11, []s3payload.PartResult{{Number: 1, ETag: `"deadbeef"`, Bytes: 5}})
	if !errors.Is(err, s3payload.ErrFailed) {
		t.Fatalf("expected failed finish, got %v", err)
	}
	stored := f.stored(11)
	if stored.State != store.PayloadExpired {
		t.Fatalf("failed finish state: %s", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes != 5 {
		t.Fatalf("failed finish released quota early: %+v", stats)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("cleanup result: %+v", result)
	}
}

func TestManifestValidation(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	in := f.reserveInput(12, body)
	cases := []struct {
		name       string
		input      s3payload.ReserveInput
		parts      []s3payload.PartIntent
		limit      store.PayloadLimits
		zeroLimits bool
	}{
		{
			name:  "gap",
			input: in,
			parts: []s3payload.PartIntent{{Number: 2, Bytes: 5, MD5: md5Of(body)}},
		},
		{
			name:  "sum mismatch",
			input: in,
			parts: []s3payload.PartIntent{{Number: 1, Bytes: 4, MD5: md5Of(body)}},
		},
		{
			name:  "short md5",
			input: in,
			parts: []s3payload.PartIntent{{Number: 1, Bytes: 5, MD5: []byte("short")}},
		},
		{
			name: "bad digest",
			input: func() s3payload.ReserveInput {
				value := in
				value.Digest = []byte("short")
				return value
			}(),
			parts: partsOf(body),
		},
		{
			name: "past expiry",
			input: func() s3payload.ReserveInput {
				value := in
				value.ExpiresAt = f.now.Add(-time.Minute)
				return value
			}(),
			parts: partsOf(body),
		},
		{
			name: "invalid object id",
			input: func() s3payload.ReserveInput {
				value := in
				value.ObjectID = "not-an-object-id"
				return value
			}(),
			parts: partsOf(body),
		},
		{
			name:       "zero limits",
			input:      in,
			parts:      partsOf(body),
			zeroLimits: true,
		},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			limits := testCase.limit
			if !testCase.zeroLimits {
				limits = f.limits()
			}
			if _, _, err := f.service.Reserve(context.Background(), testCase.input, testCase.parts, limits); !errors.Is(err, s3payload.ErrInvalid) {
				t.Fatalf("expected invalid, got %v", err)
			}
		})
	}
	stats := f.stats()
	if stats.ReservedObjects != 0 || stats.ChargedBytes != 0 {
		t.Fatalf("invalid reservations were charged: %+v", stats)
	}
}

func TestDuplicateReservationCreatesOneUpload(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.reserve(13, body)
	_, _, err := f.service.Reserve(context.Background(), f.reserveInput(13, body), partsOf(body), f.limits())
	if !errors.Is(err, s3payload.ErrDuplicate) {
		t.Fatalf("expected duplicate, got %v", err)
	}
	if creates, _, _, _ := f.fake.counters(); creates != 1 {
		t.Fatalf("duplicate reservation created another upload: %d", creates)
	}
}

func TestBackendMismatchIsRejected(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	// A historical access-http row must never be adopted by the S3 transport.
	admission, err := f.store.ReservePayload(context.Background(), store.PayloadReservation{
		ObjectID:      objectID(14),
		NodeID:        "node-1",
		OwnerID:       "node-1",
		HostID:        "host-1",
		RequestID:     "request-14",
		Purpose:       "result",
		Length:        5,
		ReservedBytes: 5,
		Digest:        payloadDigest(body),
		ExpiresAt:     f.now.Add(time.Hour),
	}, f.limits())
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve http row: %v %q", err, admission.Reason)
	}
	if _, err := f.finish(14, []s3payload.PartResult{{Number: 1, ETag: `"x"`, Bytes: 5}}); !errors.Is(err, s3payload.ErrBackendMismatch) {
		t.Fatalf("finish backend mismatch: %v", err)
	}
	if _, err := f.service.Plan(context.Background(), objectID(14), f.now); !errors.Is(err, s3payload.ErrBackendMismatch) {
		t.Fatalf("plan backend mismatch: %v", err)
	}
	if err := f.service.Cancel(context.Background(), objectID(14), f.now); !errors.Is(err, s3payload.ErrBackendMismatch) {
		t.Fatalf("cancel backend mismatch: %v", err)
	}
}

func TestCancelExpiresReadyObject(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(15, body)
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(15, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	if err := f.service.Cancel(context.Background(), objectID(15), f.now); err != nil {
		t.Fatalf("cancel ready: %v", err)
	}
	if _, err := f.service.Plan(context.Background(), objectID(15), f.now); !errors.Is(err, s3payload.ErrExpired) {
		t.Fatalf("cancelled plan: %v", err)
	}
	if body, ok := f.fake.object("whalerein-relay/" + objectID(15)); ok {
		t.Fatalf("provider object survived cancel: %q", body)
	}
	if stats := f.stats(); stats.ChargedBytes != 0 || stats.DeletedObjects != 1 {
		t.Fatalf("cancel accounting: %+v", stats)
	}
}

func TestConfigValidation(t *testing.T) {
	st, _ := storetest.NewSQLite(t)
	_, err := s3payload.New(context.Background(), s3payload.Config{}, st, nil)
	if !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("empty config: %v", err)
	}
	_, err = s3payload.New(context.Background(), s3payload.Config{
		Bucket: "b", Region: "r", AccessKeyID: "a", SecretAccessKey: "s",
		PresignTTL: 8 * 24 * time.Hour,
	}, st, nil)
	if !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("seven day ttl: %v", err)
	}
}

func md5Of(body []byte) []byte {
	sum := md5.Sum(body)
	return sum[:]
}

func base64MD5(body []byte) string {
	sum := md5.Sum(body)
	return base64.StdEncoding.EncodeToString(sum[:])
}

func TestModeReadyAndConfigDefaults(t *testing.T) {
	st, _ := storetest.NewSQLite(t)
	service, err := s3payload.New(context.Background(), s3payload.Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute,
	}, st, nil)
	if err != nil {
		t.Fatalf("new with defaults: %v", err)
	}
	if err := service.Ready(context.Background()); err != nil {
		t.Fatalf("ready: %v", err)
	}
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	if err := service.Ready(cancelled); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled ready: %v", err)
	}
	if _, err := s3payload.New(cancelled, s3payload.Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		PresignTTL: time.Minute,
	}, st, nil); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled new: %v", err)
	}
	if _, err := s3payload.New(context.Background(), s3payload.Config{}, nil, nil); err == nil {
		t.Fatal("nil store was accepted")
	}
	if _, err := s3payload.New(context.Background(), s3payload.Config{
		Bucket: "bucket", Region: "region", AccessKeyID: "key", SecretAccessKey: "secret",
		Prefix: "bad/../prefix", PresignTTL: time.Minute,
	}, st, nil); !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("unsafe prefix: %v", err)
	}
}

func TestMissingObjectsAndInvalidIDs(t *testing.T) {
	f := newFixture(t)
	missing := objectID(20)
	if _, err := f.service.Plan(context.Background(), missing, f.now); !errors.Is(err, s3payload.ErrNotFound) {
		t.Fatalf("plan missing: %v", err)
	}
	if _, err := f.finish(20, []s3payload.PartResult{{Number: 1, ETag: `"x"`, Bytes: 1}}); !errors.Is(err, s3payload.ErrNotFound) {
		t.Fatalf("finish missing: %v", err)
	}
	if err := f.service.Cancel(context.Background(), missing, f.now); !errors.Is(err, s3payload.ErrNotFound) {
		t.Fatalf("cancel missing: %v", err)
	}
	for _, operation := range []func() error{
		func() error { _, err := f.service.Plan(context.Background(), "bad-id", f.now); return err },
		func() error { return f.service.Cancel(context.Background(), "bad-id", f.now) },
	} {
		if err := operation(); !errors.Is(err, s3payload.ErrInvalid) {
			t.Fatalf("invalid input: %v", err)
		}
	}
	// An empty receipt for an existing reservation is invalid_argument.
	f.reserve(21, []byte("hello"))
	if _, err := f.finish(21, nil); !errors.Is(err, s3payload.ErrInvalid) {
		t.Fatalf("empty receipt: %v", err)
	}
}

func TestFinishContractMismatch(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	_, _ = f.reserve(22, bodies...)
	cases := []struct {
		name  string
		parts []s3payload.PartResult
		want  error
	}{
		{
			name:  "part count",
			parts: []s3payload.PartResult{{Number: 1, ETag: `"a"`, Bytes: 5}},
			want:  s3payload.ErrContractMismatch,
		},
		{
			name: "part bytes",
			parts: []s3payload.PartResult{
				{Number: 1, ETag: `"a"`, Bytes: 4},
				{Number: 2, ETag: `"b"`, Bytes: 5},
			},
			want: s3payload.ErrContractMismatch,
		},
		{
			name: "empty etag",
			parts: []s3payload.PartResult{
				{Number: 1, ETag: "", Bytes: 5},
				{Number: 2, ETag: `"b"`, Bytes: 5},
			},
			want: s3payload.ErrInvalid,
		},
		{
			name: "out of order",
			parts: []s3payload.PartResult{
				{Number: 2, ETag: `"b"`, Bytes: 5},
				{Number: 1, ETag: `"a"`, Bytes: 5},
			},
			want: s3payload.ErrInvalid,
		},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			if _, err := f.finish(22, testCase.parts); !errors.Is(err, testCase.want) {
				t.Fatalf("expected %v, got %v", testCase.want, err)
			}
		})
	}
}

func TestFinishPendingWhenHeadIsUnavailableThenRecover(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(23, body)
	etag := f.uploadOK(grants[0], body)
	f.fake.setFailure(&f.fake.failHead, true)
	if _, err := f.finish(23, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending after head failure, got %v", err)
	}
	if stored := f.stored(23); stored.State != store.PayloadReserved {
		t.Fatalf("head failure published the object: %s", stored.State)
	}
	f.fake.setFailure(&f.fake.failHead, false)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	if stored := f.stored(23); stored.State != store.PayloadReady {
		t.Fatalf("recover state: %s", stored.State)
	}
}

func TestFinishRetryAfterLostResponseConfirmsReady(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(24, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(24, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending, got %v", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	ready, err := f.finish(24, parts)
	if err != nil {
		t.Fatalf("retry finish: %v", err)
	}
	if ready.State != store.PayloadReady {
		t.Fatalf("retry state: %s", ready.State)
	}
}

func TestCancelSchedulesRetryWhenAbortIsUncertain(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(25, body)
	f.fake.setFailure(&f.fake.failAbort, true)
	if err := f.service.Cancel(context.Background(), objectID(25), f.now); err != nil {
		t.Fatalf("cancel with uncertain abort: %v", err)
	}
	if stored := f.stored(25); stored.State != store.PayloadExpired || stored.CleanupTries != 1 {
		t.Fatalf("retry was not durably scheduled: %+v", stored)
	}
	if stats := f.stats(); stats.ChargedBytes != 5 {
		t.Fatalf("uncertain abort released quota: %+v", stats)
	}
	f.fake.setFailure(&f.fake.failAbort, false)
	f.now = f.now.Add(3 * time.Minute)
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup retry: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("cleanup retry result: %+v", result)
	}
}

func TestCleanupSchedulesRetryWhenListIsUncertain(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(26, body)
	f.fake.setFailure(&f.fake.failList, true)
	if err := f.service.Cancel(context.Background(), objectID(26), f.now); err != nil {
		t.Fatalf("cancel: %v", err)
	}
	if stored := f.stored(26); stored.State != store.PayloadExpired || stored.CleanupTries != 1 {
		t.Fatalf("list uncertainty was not scheduled: %+v", stored)
	}
	f.fake.setFailure(&f.fake.failList, false)
	f.now = f.now.Add(3 * time.Minute)
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("cleanup result: %+v", result)
	}
}

func TestRecoverStaleReservationAbortsAndReleases(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(27, body)
	// S3 part grants live for presign_ttl (10m in this fixture), longer than
	// upload_timeout (5s). Recover must keep the row reserved while the grant
	// window is open and fence it only once that window has elapsed.
	f.now = f.now.Add(10*time.Minute + time.Second)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	stored := f.stored(27)
	if stored.State != store.PayloadExpired {
		t.Fatalf("stale reservation was not fenced: %s", stored.State)
	}
	if stats := f.stats(); stats.ChargedBytes != 5 {
		t.Fatalf("recover released quota early: %+v", stats)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 || f.fake.uploadCount() != 0 {
		t.Fatalf("stale reservation cleanup: %+v uploads=%d", result, f.fake.uploadCount())
	}
}

func TestRecoverExpiredCompletedObjectIsDeleted(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(28, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(28, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending, got %v", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	f.now = f.now.Add(2 * time.Hour)
	if err := f.service.Recover(context.Background()); err != nil {
		t.Fatalf("recover: %v", err)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("expired completed cleanup: %+v", result)
	}
	if _, ok := f.fake.object("whalerein-relay/" + objectID(28)); ok {
		t.Fatal("expired completed object survived cleanup")
	}
}

func TestRecoverReportsProviderFailure(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(29, body)
	f.fake.setFailure(&f.fake.failHead, true)
	if err := f.service.Recover(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("expected unavailable recover, got %v", err)
	}
	if stored := f.stored(29); stored.State != store.PayloadReserved {
		t.Fatalf("failed recover changed state: %s", stored.State)
	}
}

func TestStatsAfterStoreClosureFailsClosed(t *testing.T) {
	f := newFixture(t)
	f.store.Close()
	if _, err := f.service.Stats(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("closed store stats: %v", err)
	}
}

func TestReserveWithSubSecondLifetimeAbortsUpload(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	in := f.reserveInput(30, body)
	in.ExpiresAt = f.now.Add(500 * time.Millisecond)
	_, _, err := f.service.Reserve(context.Background(), in, partsOf(body), f.limits())
	if !errors.Is(err, s3payload.ErrExpired) {
		t.Fatalf("expected expired grant window, got %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatal("failed reservation left a multipart upload")
	}
	if stored := f.stored(30); stored.State != store.PayloadExpired {
		t.Fatalf("failed reservation state: %s", stored.State)
	}
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 5 {
		t.Fatalf("cleanup: %+v", result)
	}
}

func TestDefinitiveProviderRejectionUsesTypedFailure(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(31, body)
	etag := f.uploadOK(grants[0], body)
	f.fake.setFailure(&f.fake.completeDefinitive, true)
	if _, err := f.finish(31, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrFailed) {
		t.Fatalf("expected failed, got %v", err)
	}
	if stats := f.stats(); stats.ChargedBytes != 5 {
		t.Fatalf("definitive failure released quota: %+v", stats)
	}
}

func TestCleanupWhenAbortNeverBecomesTerminal(t *testing.T) {
	f := newFixture(t)
	bodies := [][]byte{[]byte("hello"), []byte("world")}
	_, grants := f.reserve(32, bodies...)
	f.uploadOK(grants[0], bodies[0])
	f.fake.setFailure(&f.fake.abortStalls, true)
	if err := f.service.Cancel(context.Background(), objectID(32), f.now); err != nil {
		t.Fatalf("cancel with stalled abort: %v", err)
	}
	stored := f.stored(32)
	if stored.State != store.PayloadExpired || stored.CleanupTries != 1 {
		t.Fatalf("stalled abort was not scheduled: %+v", stored)
	}
	f.fake.setFailure(&f.fake.abortStalls, false)
	f.now = f.now.Add(3 * time.Minute)
	result, err := f.service.Cleanup(context.Background())
	if err != nil {
		t.Fatalf("cleanup retry: %v", err)
	}
	if result.Deleted != 1 || result.ReclaimedBytes != 10 || f.fake.uploadCount() != 0 {
		t.Fatalf("cleanup result: %+v uploads=%d", result, f.fake.uploadCount())
	}
}

func TestDestinationAndUploadMetadataConflicts(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(33, body)
	etag := f.uploadOK(grants[0], body)

	f.execSQL(`UPDATE temporary_ciphertext_objects SET destination='other|target' WHERE object_id=?`, objectID(33))
	if _, err := f.service.Plan(context.Background(), objectID(33), f.now); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("destination mismatch: %v", err)
	}
	f.execSQL(`UPDATE temporary_ciphertext_objects SET destination=? WHERE object_id=?`, "test-bucket|"+f.fake.server.URL+"|whalerein-relay", objectID(33))

	f.execSQL(`UPDATE temporary_ciphertext_objects SET part_manifest=? WHERE object_id=?`, []byte("not-json"), objectID(33))
	if _, err := f.finish(33, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("corrupt manifest: %v", err)
	}
	f.execSQL(`UPDATE temporary_ciphertext_objects SET part_manifest=? WHERE object_id=?`, []byte(`{"version":99,"parts":[]}`), objectID(33))
	if _, err := f.finish(33, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("unsupported manifest: %v", err)
	}
}

func TestFinishRequiresUploadIdentity(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(34, body)
	etag := f.uploadOK(grants[0], body)
	f.execSQL(`UPDATE temporary_ciphertext_objects SET upload_id='' WHERE object_id=?`, objectID(34))
	if _, err := f.finish(34, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("missing upload id: %v", err)
	}
}

func TestFinishExpiredReservationIsFenced(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(35, body)
	etag := f.uploadOK(grants[0], body)
	f.now = f.now.Add(2 * time.Hour)
	if _, err := f.finish(35, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrExpired) {
		t.Fatalf("expired finish: %v", err)
	}
	if stored := f.stored(35); stored.State != store.PayloadExpired {
		t.Fatalf("expired finish state: %s", stored.State)
	}
}

func TestPlanReadyObjectWithMissingKeyConflicts(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(36, body)
	etag := f.uploadOK(grants[0], body)
	if _, err := f.finish(36, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	f.execSQL(`UPDATE temporary_ciphertext_objects SET upload_key='' WHERE object_id=?`, objectID(36))
	if _, err := f.service.Plan(context.Background(), objectID(36), f.now); !errors.Is(err, s3payload.ErrConflict) {
		t.Fatalf("missing key plan: %v", err)
	}
}

func TestReserveValidationCoverage(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	base := f.reserveInput(37, body)
	parts := partsOf(body)
	cases := []struct {
		name  string
		input s3payload.ReserveInput
		parts []s3payload.PartIntent
	}{
		{"missing node", func() s3payload.ReserveInput { v := base; v.NodeID = ""; return v }(), parts},
		{"missing host", func() s3payload.ReserveInput { v := base; v.HostID = ""; return v }(), parts},
		{"zero length", func() s3payload.ReserveInput { v := base; v.Length = 0; return v }(), parts},
		{"too large", func() s3payload.ReserveInput { v := base; v.Length = 2 << 20; return v }(), parts},
		{"negative reserved", func() s3payload.ReserveInput { v := base; v.ReservedBytes = -1; return v }(), parts},
		{"missing expiry", func() s3payload.ReserveInput { v := base; v.ExpiresAt = time.Time{}; return v }(), parts},
		{"no parts", base, nil},
		{"zero part bytes", base, []s3payload.PartIntent{{Number: 1, Bytes: 0, MD5: md5Of(body)}}},
		{"too many parts", base, manyParts(body)},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			_, _, err := f.service.Reserve(context.Background(), testCase.input, testCase.parts, f.limits())
			if !errors.Is(err, s3payload.ErrInvalid) && !errors.Is(err, s3payload.ErrTooLarge) {
				t.Fatalf("expected invalid or too large, got %v", err)
			}
		})
	}
}

func manyParts(body []byte) []s3payload.PartIntent {
	parts := make([]s3payload.PartIntent, 10001)
	for index := range parts {
		parts[index] = s3payload.PartIntent{Number: uint32(index + 1), Bytes: 1, MD5: md5Of(body)}
	}
	return parts
}

func TestNilServiceFailsClosed(t *testing.T) {
	var service *s3payload.Service
	if err := service.Ready(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("nil ready: %v", err)
	}
	if _, err := service.Stats(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("nil stats: %v", err)
	}
	if _, err := service.Plan(context.Background(), objectID(1), time.Time{}); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("nil plan: %v", err)
	}
	if _, err := service.Cleanup(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("nil cleanup: %v", err)
	}
}

func TestConfirmStoreFailureStaysPending(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(38, body)
	etag := f.uploadOK(grants[0], body)
	f.fake.setCompleteHook(func() { f.store.Close() })
	if _, err := f.finish(38, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending on confirmation failure, got %v", err)
	}
}

func TestCancelReportsUnscheduledRetryOnStoreFailure(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(39, body)
	f.fake.setDeleteHook(func() { f.store.Close() })
	if err := f.service.Cancel(context.Background(), objectID(39), f.now); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("expected unavailable cancel, got %v", err)
	}
}

func TestClosedStoreOperationsFailClosed(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.store.Close()
	if _, err := f.finish(40, []s3payload.PartResult{{Number: 1, ETag: `"x"`, Bytes: 1}}); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("finish: %v", err)
	}
	if _, err := f.service.Plan(context.Background(), objectID(40), f.now); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("plan: %v", err)
	}
	if err := f.service.Cancel(context.Background(), objectID(40), f.now); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("cancel: %v", err)
	}
	if _, err := f.service.Cleanup(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("cleanup: %v", err)
	}
	if err := f.service.Recover(context.Background()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("recover: %v", err)
	}
	if _, _, err := f.service.Reserve(context.Background(), f.reserveInput(40, body), partsOf(body), f.limits()); !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("reserve: %v", err)
	}
}

func TestReserveUploadIdentityStoreFailureAbortsUpload(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.fake.setCreateHook(func() { f.store.Close() })
	_, _, err := f.service.Reserve(context.Background(), f.reserveInput(41, body), partsOf(body), f.limits())
	if !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("expected unavailable reserve, got %v", err)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatal("unrecorded upload was not aborted")
	}
}

func TestFinishHeadAbsenceAndLengthMismatch(t *testing.T) {
	t.Run("absence", func(t *testing.T) {
		f := newFixture(t)
		body := []byte("hello")
		_, grants := f.reserve(42, body)
		etag := f.uploadOK(grants[0], body)
		f.fake.setHideObject(true)
		if _, err := f.finish(42, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}); !errors.Is(err, s3payload.ErrPending) {
			t.Fatalf("expected pending on hidden object, got %v", err)
		}
	})
	t.Run("length mismatch", func(t *testing.T) {
		f := newFixture(t)
		body := []byte("hello")
		_, grants := f.reserve(43, body)
		etag := f.uploadOK(grants[0], body)
		f.fake.setForgedLength(4)
		_, err := f.finish(43, []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}})
		if !errors.Is(err, s3payload.ErrFailed) || !errors.Is(err, s3payload.ErrLengthMismatch) {
			t.Fatalf("expected failed length mismatch, got %v", err)
		}
		if stored := f.stored(43); stored.State != store.PayloadExpired {
			t.Fatalf("length mismatch was not fenced: %s", stored.State)
		}
	})
}

func TestFinishRetryAfterLostResponseWithWrongLength(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(44, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(44, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending, got %v", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	f.fake.setForgedLength(4)
	_, err := f.finish(44, parts)
	if !errors.Is(err, s3payload.ErrFailed) || !errors.Is(err, s3payload.ErrLengthMismatch) {
		t.Fatalf("expected failed length mismatch, got %v", err)
	}
}

func TestCancelWithMissingKeySchedulesRetry(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(45, body)
	f.execSQL(`UPDATE temporary_ciphertext_objects SET upload_key='' WHERE object_id=?`, objectID(45))
	if err := f.service.Cancel(context.Background(), objectID(45), f.now); err != nil {
		t.Fatalf("cancel: %v", err)
	}
	if stored := f.stored(45); stored.State != store.PayloadExpired || stored.CleanupTries != 1 {
		t.Fatalf("missing key retry: %+v", stored)
	}
}

func TestCleanupDeletionRecordFailureStaysCharged(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, _ = f.reserve(46, body)
	f.now = f.now.Add(2 * time.Hour)
	f.fake.setDeleteHook(func() { f.store.Close() })
	result, err := f.service.Cleanup(context.Background())
	if err == nil {
		t.Fatal("cleanup reported success after the store failed")
	}
	if result.Deleted != 0 || result.ReclaimedBytes != 0 || result.Failed != 1 {
		t.Fatalf("cleanup result: %+v", result)
	}
}

func TestRecoverConfirmationStoreFailureIsReported(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	_, grants := f.reserve(47, body)
	etag := f.uploadOK(grants[0], body)
	parts := []s3payload.PartResult{{Number: 1, ETag: etag, Bytes: 5}}
	f.fake.setFailure(&f.fake.completeHangup, true)
	if _, err := f.finish(47, parts); !errors.Is(err, s3payload.ErrPending) {
		t.Fatalf("expected pending, got %v", err)
	}
	f.fake.setFailure(&f.fake.completeHangup, false)
	f.fake.setHeadHook(func() { f.store.Close() })
	if err := f.service.Recover(context.Background()); err == nil {
		t.Fatal("recover hid a confirmation failure")
	}
}

func TestReserveAbortFailureStillFailsClosed(t *testing.T) {
	f := newFixture(t)
	body := []byte("hello")
	f.fake.setFailure(&f.fake.failAbort, true)
	f.fake.setCreateHook(func() { f.store.Close() })
	_, _, err := f.service.Reserve(context.Background(), f.reserveInput(48, body), partsOf(body), f.limits())
	if !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("expected unavailable reserve, got %v", err)
	}
}
