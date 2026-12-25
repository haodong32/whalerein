package config

import (
	"strings"
	"testing"
)

// The s3 provider normalizes and validates storage.s3.prefix at startup
// (s3payload.normalizeConfig -> validPrefix): after trimming surrounding
// whitespace and slashes it rejects empty path segments, "." segments and
// backslashes. -check-config must refuse those same values instead of printing
// "config ok" for a configuration the server would refuse when it constructs
// the provider.
func TestS3PrefixPreflightMatchesProviderValidation(t *testing.T) {
	base := func(t *testing.T) Config {
		t.Helper()
		cfg, err := Parse([]byte(s3YAML()), env(validEnv()))
		if err != nil {
			t.Fatalf("parse base s3 config: %v", err)
		}
		return cfg
	}
	for _, tc := range []struct {
		name   string
		prefix string
	}{
		{"empty segment", "whalerein-relay//objects"},
		{"dot segment", "whalerein-relay/./objects"},
		{"dot only", "."},
		{"trailing dot segment", "whalerein-relay/."},
		{"backslash", `whalerein-relay\objects`},
		{"padded empty segment", " whalerein-relay//objects "},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg := base(t)
			cfg.Storage.S3.Prefix = tc.prefix
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), "storage.s3.prefix") {
				t.Fatalf("Validate(prefix=%q) = %v, want a storage.s3.prefix error", tc.prefix, err)
			}
		})
	}
	for _, prefix := range []string{
		"",                       // bucket root
		"whalerein-relay/test",   // ordinary prefix
		"whalerein-relay/test/",  // provider trims the trailing slash
		" whalerein-relay/test ", // provider trims surrounding spaces
	} {
		t.Run("accepts/"+prefix, func(t *testing.T) {
			cfg := base(t)
			cfg.Storage.S3.Prefix = prefix
			if err := cfg.Validate(); err != nil {
				t.Fatalf("Validate(prefix=%q) = %v, want nil", prefix, err)
			}
		})
	}
}
