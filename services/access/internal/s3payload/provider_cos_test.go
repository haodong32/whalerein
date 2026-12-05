package s3payload

import (
	"bytes"
	"context"
	"crypto/md5"
	"crypto/sha256"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// cosProviderConfig resolves the real COS acceptance settings from the same
// environment names the e2e harness exports. The WHALEREIN_S3_* names are the
// canonical deployment variables; the COS_* and WHALEREIN_COS_* spellings stay
// accepted for older local runs. A missing region derives the standard COS
// endpoint, so the harness only has to export credentials and the bucket.
func cosProviderConfig(getenv func(string) string) (Config, error) {
	pick := func(names ...string) string {
		for _, name := range names {
			if value := strings.TrimSpace(getenv(name)); value != "" {
				return value
			}
		}
		return ""
	}
	cfg := Config{
		Bucket:          pick("WHALEREIN_S3_BUCKET", "COS_BUCKET", "WHALEREIN_COS_BUCKET"),
		Region:          pick("WHALEREIN_S3_REGION", "COS_REGION", "WHALEREIN_COS_REGION"),
		Endpoint:        pick("WHALEREIN_S3_ENDPOINT", "COS_ENDPOINT", "WHALEREIN_COS_ENDPOINT"),
		AccessKeyID:     pick("WHALEREIN_S3_ACCESS_KEY_ID", "COS_SECRET_ID"),
		SecretAccessKey: pick("WHALEREIN_S3_SECRET_ACCESS_KEY", "COS_SECRET_KEY"),
		SessionToken:    pick("WHALEREIN_S3_SESSION_TOKEN", "COS_SESSION_TOKEN"),
		Prefix:          fmt.Sprintf("whalerein-acceptance/%d", time.Now().UnixNano()),
		PresignTTL:      15 * time.Minute,
		UploadTimeout:   time.Minute,
		ReadTimeout:     time.Minute,
	}
	if cfg.Endpoint == "" && cfg.Region != "" {
		cfg.Endpoint = "https://cos." + cfg.Region + ".myqcloud.com"
	}
	var missing []string
	if cfg.Bucket == "" {
		missing = append(missing, "WHALEREIN_S3_BUCKET")
	}
	if cfg.Region == "" {
		missing = append(missing, "WHALEREIN_S3_REGION")
	}
	if cfg.AccessKeyID == "" {
		missing = append(missing, "COS_SECRET_ID")
	}
	if cfg.SecretAccessKey == "" {
		missing = append(missing, "COS_SECRET_KEY")
	}
	if len(missing) > 0 {
		return Config{}, fmt.Errorf("real COS acceptance is missing %s", strings.Join(missing, ", "))
	}
	return cfg, nil
}

// TestCOSProviderContract exercises the real Access S3 adapter against a real
// private COS bucket. It is skipped unless the deployment supplies a bucket and
// credentials, so normal unit runs never touch a provider. Setting
// WHALEREIN_REQUIRE_COS_TESTS=1 turns a missing configuration into a failure so
// a CI job cannot silently pass without running the provider contract.
//
// Required environment (harness names):
//
//	WHALEREIN_COS_TEST=1 (or WHALEREIN_REQUIRE_COS_TESTS=1)
//	WHALEREIN_S3_BUCKET, WHALEREIN_S3_REGION
//	COS_SECRET_ID, COS_SECRET_KEY
//	optional: WHALEREIN_S3_ENDPOINT, WHALEREIN_S3_SESSION_TOKEN
//
// The test uses one randomized prefix and removes every object and multipart
// upload it creates. It never logs a URL, key, credential or object id.
func TestCOSProviderContract(t *testing.T) {
	required := os.Getenv("WHALEREIN_REQUIRE_COS_TESTS") == "1"
	if os.Getenv("WHALEREIN_COS_TEST") != "1" && !required {
		t.Skip("set WHALEREIN_COS_TEST=1 and provider credentials to run real COS acceptance")
	}
	cfg, err := cosProviderConfig(os.Getenv)
	if err != nil {
		if required {
			t.Fatalf("%v (WHALEREIN_REQUIRE_COS_TESTS=1)", err)
		}
		t.Skip(err)
	}

	ctx := context.Background()
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(data.Close)
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	service, err := New(ctx, cfg, data, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	limits := store.PayloadLimits{
		MaxObjectBytes: 16 << 20, MaxHostBytes: 64 << 20, MaxNodeBytes: 128 << 20,
		MaxObjects: 8, MaxActiveUploads: 4,
	}

	t.Run("multi-part complete plan get delete", func(t *testing.T) {
		body := cosBytes(5<<20 + 12345)
		parts := cosParts(body, 5<<20)
		object, grants, err := service.Reserve(ctx, cosReserve("0123456789abcdef0123456789abcdef", body), parts, limits)
		if err != nil {
			t.Fatalf("reserve: %v", err)
		}
		if _, err := service.Plan(ctx, object.ObjectID, time.Now()); err == nil {
			t.Fatal("reserved object is plannable before Complete")
		}
		results := cosUpload(t, body, parts, grants)
		ready, err := service.Finish(ctx, object.ObjectID, results, time.Now())
		if err != nil {
			t.Fatalf("finish: %v", err)
		}
		if ready.Length != int64(len(body)) || !bytes.Equal(ready.Digest, cosSHA(body)) {
			t.Fatal("completed object metadata mismatch")
		}
		plan, err := service.Plan(ctx, object.ObjectID, time.Now())
		if err != nil {
			t.Fatalf("plan: %v", err)
		}
		response, err := http.Get(plan.URL)
		if err != nil {
			t.Fatalf("signed get: %v", err)
		}
		defer response.Body.Close()
		if response.StatusCode != http.StatusOK {
			t.Fatalf("signed get status %d", response.StatusCode)
		}
		got, err := io.ReadAll(io.LimitReader(response.Body, int64(len(body))+1))
		if err != nil {
			t.Fatal(err)
		}
		if len(got) != len(body) || !bytes.Equal(cosSHA(got), cosSHA(body)) {
			t.Fatal("downloaded ciphertext does not match")
		}
		// A part URL is terminal after Complete.
		if status := cosPut(t, grants[0].URL, grants[0].Headers, body[:len(body)/2]); status == http.StatusOK {
			t.Fatal("part URL accepted bytes after Complete")
		}
		if err := service.Cancel(ctx, object.ObjectID, time.Now()); err != nil {
			t.Fatalf("cancel ready object: %v", err)
		}
		stored, err := data.GetPayload(ctx, object.ObjectID)
		if err != nil || stored.State != store.PayloadDeleted {
			t.Fatalf("ready object not deleted: %#v, %v", stored, err)
		}
	})

	t.Run("one-part object", func(t *testing.T) {
		body := cosBytes(4096)
		parts := cosParts(body, 8<<20)
		object, grants, err := service.Reserve(ctx, cosReserve("11111111111111111111111111111111", body), parts, limits)
		if err != nil {
			t.Fatal(err)
		}
		results := cosUpload(t, body, parts, grants)
		if _, err := service.Finish(ctx, object.ObjectID, results, time.Now()); err != nil {
			t.Fatal(err)
		}
		if err := service.Cancel(ctx, object.ObjectID, time.Now()); err != nil {
			t.Fatal(err)
		}
	})

	t.Run("signed part constraints and abort", func(t *testing.T) {
		body := cosBytes(8192)
		parts := cosParts(body, 8<<20)
		object, grants, err := service.Reserve(ctx, cosReserve("22222222222222222222222222222222", body), parts, limits)
		if err != nil {
			t.Fatal(err)
		}
		// Same signed length and MD5 header, different bytes: the provider
		// must reject the part and no readable object may exist.
		altered := append([]byte(nil), body...)
		altered[0] ^= 0xff
		if status := cosPut(t, grants[0].URL, grants[0].Headers, altered); status == http.StatusOK {
			t.Fatal("provider accepted a part whose MD5 did not match its signed header")
		}
		if _, err := service.Finish(ctx, object.ObjectID, []PartResult{{Number: 1, ETag: "etag", Bytes: int64(len(body))}}, time.Now()); err == nil {
			t.Fatal("finish published after a rejected part")
		}
		if err := service.Cancel(ctx, object.ObjectID, time.Now()); err != nil {
			t.Fatalf("abort: %v", err)
		}
		stored, err := data.GetPayload(ctx, object.ObjectID)
		if err != nil || stored.State != store.PayloadDeleted {
			t.Fatalf("aborted object not deleted: %#v, %v", stored, err)
		}
	})
}

func cosReserve(objectID string, body []byte) ReserveInput {
	return ReserveInput{
		ObjectID: objectID, NodeID: "cos-node", OwnerID: "cos-node",
		HostID: "cos-host", DeviceID: "cos-device", Purpose: "PAYLOAD_PURPOSE_RESULT",
		Length: int64(len(body)), Digest: cosSHA(body),
		ExpiresAt: time.Now().Add(10 * time.Minute),
	}
}

func cosParts(body []byte, size int) []PartIntent {
	var parts []PartIntent
	for offset, number := 0, uint32(1); offset < len(body); number++ {
		end := offset + size
		if end > len(body) {
			end = len(body)
		}
		sum := md5.Sum(body[offset:end])
		parts = append(parts, PartIntent{Number: number, Bytes: int64(end - offset), MD5: sum[:]})
		offset = end
	}
	return parts
}

func cosUpload(t *testing.T, body []byte, parts []PartIntent, grants []PartGrant) []PartResult {
	t.Helper()
	if len(parts) != len(grants) {
		t.Fatalf("grant count %d, want %d", len(grants), len(parts))
	}
	results := make([]PartResult, 0, len(parts))
	offset := 0
	for index, part := range parts {
		grant := grants[index]
		if grant.Number != part.Number || !bytes.Equal(grant.MD5, part.MD5) {
			t.Fatal("grant does not match the declared manifest")
		}
		chunk := body[offset : offset+int(part.Bytes)]
		offset += int(part.Bytes)
		response, err := cosDoPut(grant.URL, grant.Headers, chunk)
		if err != nil {
			t.Fatal(err)
		}
		defer response.Body.Close()
		if response.StatusCode != http.StatusOK {
			detail, _ := io.ReadAll(io.LimitReader(response.Body, 512))
			t.Fatalf("upload part %d status %d: %s", part.Number, response.StatusCode, cosCode(detail))
		}
		etag := response.Header.Get("ETag")
		if etag == "" {
			t.Fatalf("upload part %d returned no ETag", part.Number)
		}
		results = append(results, PartResult{Number: part.Number, ETag: etag, Bytes: part.Bytes})
	}
	return results
}

func cosPut(t *testing.T, url string, headers map[string]string, body []byte) int {
	t.Helper()
	response, err := cosDoPut(url, headers, body)
	if err != nil {
		return 0
	}
	defer response.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(response.Body, 512))
	return response.StatusCode
}

func cosDoPut(url string, headers map[string]string, body []byte) (*http.Response, error) {
	request, err := http.NewRequest(http.MethodPut, url, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	for name, value := range headers {
		request.Header.Set(name, value)
	}
	return http.DefaultClient.Do(request)
}

func cosBytes(n int) []byte {
	out := make([]byte, n)
	for i := range out {
		out[i] = byte((i*31 + 7) % 251)
	}
	return out
}

func cosSHA(body []byte) []byte { sum := sha256.Sum256(body); return sum[:] }

// cosCode extracts only the provider error code from a small bounded body.
func cosCode(body []byte) string {
	text := string(body)
	for _, code := range []string{"BadDigest", "SignatureDoesNotMatch", "NoSuchUpload", "EntityTooLarge"} {
		if bytes.Contains([]byte(text), []byte(code)) {
			return code
		}
	}
	if len(text) > 0 {
		return "provider-error"
	}
	return ""
}

// TestCOSProviderConfigAcceptsHarnessVariableNames proves the provider test
// reads the same variables the e2e harness exports and reports a missing
// configuration instead of a silent skip.
func TestCOSProviderConfigAcceptsHarnessVariableNames(t *testing.T) {
	environ := map[string]string{
		"WHALEREIN_S3_BUCKET":            "harness-bucket",
		"WHALEREIN_S3_REGION":            "ap-beijing",
		"WHALEREIN_S3_ACCESS_KEY_ID":     "harness-id",
		"WHALEREIN_S3_SECRET_ACCESS_KEY": "harness-key",
		"WHALEREIN_S3_SESSION_TOKEN":     "harness-token",
	}
	cfg, err := cosProviderConfig(func(name string) string { return environ[name] })
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Bucket != "harness-bucket" || cfg.Region != "ap-beijing" ||
		cfg.AccessKeyID != "harness-id" || cfg.SecretAccessKey != "harness-key" ||
		cfg.SessionToken != "harness-token" {
		t.Fatalf("harness config = %+v", cfg)
	}
	if cfg.Endpoint != "https://cos.ap-beijing.myqcloud.com" {
		t.Fatalf("derived endpoint = %q", cfg.Endpoint)
	}

	legacy := map[string]string{
		"COS_BUCKET": "legacy-bucket", "COS_REGION": "ap-shanghai",
		"COS_ENDPOINT":  "https://cos.ap-shanghai.myqcloud.com",
		"COS_SECRET_ID": "legacy-id", "COS_SECRET_KEY": "legacy-key",
	}
	cfg, err = cosProviderConfig(func(name string) string { return legacy[name] })
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Bucket != "legacy-bucket" || cfg.Endpoint != "https://cos.ap-shanghai.myqcloud.com" {
		t.Fatalf("legacy config = %+v", cfg)
	}

	if _, err := cosProviderConfig(func(string) string { return "" }); err == nil ||
		!strings.Contains(err.Error(), "WHALEREIN_S3_BUCKET") {
		t.Fatalf("missing config error = %v", err)
	}
}
