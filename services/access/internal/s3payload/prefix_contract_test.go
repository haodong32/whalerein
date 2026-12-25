package s3payload

import (
	"errors"
	"testing"
	"time"
)

// TestPrefixContractRejectsUnsafeSegments is the provider-side oracle for the
// config preflight test TestS3PrefixPreflightMatchesProviderValidation. Once
// surrounding whitespace and slashes are trimmed, a configured prefix must not
// contain empty or "." path segments or a backslash; -check-config has to
// refuse the same values before the server opens its database and constructs
// this provider.
func TestPrefixContractRejectsUnsafeSegments(t *testing.T) {
	base := func(prefix string) Config {
		return Config{
			Bucket:          "relay-objects",
			Region:          "test-region-1",
			AccessKeyID:     "test-access-key",
			SecretAccessKey: "test-secret-value",
			PresignTTL:      time.Minute,
			Prefix:          prefix,
		}
	}
	for _, prefix := range []string{
		"whalerein-relay//objects",
		"whalerein-relay/./objects",
		".",
		"whalerein-relay/.",
		`whalerein-relay\objects`,
		" whalerein-relay//objects ",
	} {
		t.Run("rejects/"+prefix, func(t *testing.T) {
			if _, err := normalizeConfig(base(prefix)); !errors.Is(err, ErrInvalid) {
				t.Fatalf("normalizeConfig(prefix=%q) = %v, want ErrInvalid", prefix, err)
			}
		})
	}
	for _, prefix := range []string{
		"",
		"whalerein-relay/test",
		"whalerein-relay/test/",
		" whalerein-relay/test ",
	} {
		t.Run("accepts/"+prefix, func(t *testing.T) {
			normalized, err := normalizeConfig(base(prefix))
			if err != nil {
				t.Fatalf("normalizeConfig(prefix=%q) = %v, want nil", prefix, err)
			}
			if normalized.Prefix == "" && prefix != "" {
				t.Fatalf("normalizeConfig(prefix=%q) produced an empty prefix", prefix)
			}
		})
	}
}
