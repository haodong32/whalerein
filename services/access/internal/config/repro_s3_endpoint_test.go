package config

import (
	"strings"
	"testing"
)

// The s3 provider validates its endpoint at startup (s3payload.New): absolute
// URL with a host, https unless it is a loopback test endpoint. -check-config
// must refuse the same values instead of reporting "config ok" for a
// configuration the server would refuse before serving (and after touching the
// database).
func TestS3EndpointMustBeAValidProviderURL(t *testing.T) {
	base := func(t *testing.T) Config {
		t.Helper()
		cfg, err := Parse([]byte(s3YAML()), env(validEnv()))
		if err != nil {
			t.Fatalf("parse base s3 config: %v", err)
		}
		return cfg
	}
	for _, tc := range []struct {
		name     string
		endpoint string
		wantErr  string
	}{
		{"plaintext non-loopback is a downgrade", "http://s3.example.com", "must use https"},
		{"unsupported scheme", "ftp://s3.example.com", "must use https"},
		{"missing host", "not a url", "must be an absolute URL"},
		{"credentials in the URL", "https://access-key:secret@s3.example.com", "must not embed credentials"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg := base(t)
			cfg.Storage.S3.Endpoint = tc.endpoint
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("Validate(endpoint=%q) = %v, want error containing %q", tc.endpoint, err, tc.wantErr)
			}
		})
	}
	for _, endpoint := range []string{
		"", // provider default
		"https://s3.example.com",
		"http://127.0.0.1:9000",
		"http://localhost:9000",
	} {
		t.Run("accepts/"+endpoint, func(t *testing.T) {
			cfg := base(t)
			cfg.Storage.S3.Endpoint = endpoint
			if err := cfg.Validate(); err != nil {
				t.Fatalf("Validate(endpoint=%q) = %v, want nil", endpoint, err)
			}
		})
	}
}

// Redacted promises that no secret value reaches the startup log. The S3
// endpoint is an operator-provided URL and may embed userinfo; it must be
// sanitized like public_url/ws.public_url instead of logged verbatim.
func TestRedactedS3EndpointDropsUserinfo(t *testing.T) {
	cfg, err := Parse([]byte(s3YAML()), env(validEnv()))
	if err != nil {
		t.Fatalf("parse base s3 config: %v", err)
	}
	cfg.Storage.S3.Endpoint = "https://access-key:super-secret@s3.example.com"
	redacted, _ := asString(cfg.Redacted()["storage_s3_endpoint"])
	if strings.Contains(redacted, "super-secret") || strings.Contains(redacted, "access-key") {
		t.Fatalf("Redacted() storage_s3_endpoint leaks endpoint credentials: %q", redacted)
	}
	if !strings.Contains(redacted, "s3.example.com") {
		t.Fatalf("Redacted() storage_s3_endpoint lost the host: %q", redacted)
	}
}

func asString(value any) (string, bool) {
	text, ok := value.(string)
	return text, ok
}
