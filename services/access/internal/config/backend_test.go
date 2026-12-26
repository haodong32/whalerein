package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// withoutStorageBlock keeps every valid base setting but removes the default
// access-http backend block so a test can supply its own.
func withoutStorageBlock() string {
	return strings.Replace(minimalYAML, "storage:\n  backend: access-http\n", "", 1)
}

func s3YAML() string {
	return withoutStorageBlock() + `storage:
  backend: s3
  # root_dir is intentionally absent for s3.
  node_id: "node-1"
  owner_id: "owner-1"
  s3:
    bucket: "relay-objects"
    region: "test-region-1"
    endpoint: "https://s3.example.com"
    force_path_style: true
    prefix: "whalerein-relay/test"
    presign_ttl: 10m
    access_key_id: "test-access-key"
    secret_access_key: "test-secret-value"
    session_token: "test-session-value"
`
}

func TestStorageBackendIsRequiredAndExactlyKnown(t *testing.T) {
	cases := []struct {
		name string
		yaml string
		want string
	}{
		{"missing", withoutStorageBlock(), "storage.backend is required"},
		{"empty", withoutStorageBlock() + "storage:\n  backend: \"\"\n", "storage.backend is required"},
		{"invalid", withoutStorageBlock() + "storage:\n  backend: ftp\n", "storage.backend must be exactly"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := Parse([]byte(tc.yaml), env(validEnv()))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error = %v, want %q", err, tc.want)
			}
		})
	}
}

func TestAccessHTTPBackendIgnoresS3Settings(t *testing.T) {
	root := t.TempDir()
	yaml := minimalYAML + `  enabled: true
  root_dir: "` + root + `"
  s3:
    bucket: ""
    prefix: "../unsafe"
`
	cfg, err := Parse([]byte(yaml), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	if cfg.Storage.Backend != StorageBackendAccessHTTP || !cfg.Storage.Enabled {
		t.Fatalf("storage = %+v", cfg.Storage)
	}
	if cfg.Storage.S3.Prefix != "../unsafe" {
		t.Fatalf("s3 settings were not preserved verbatim: %+v", cfg.Storage.S3)
	}
}

func TestS3BackendDoesNotRequireRootDirOrTouchFilesystem(t *testing.T) {
	t.Run("root_dir omitted", func(t *testing.T) {
		cfg, err := Parse([]byte(strings.Replace(s3YAML(),
			"  # root_dir is intentionally absent for s3.\n", "", 1)), env(validEnv()))
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}
		if cfg.Storage.Backend != StorageBackendS3 || cfg.Storage.RootDir != Default().Storage.RootDir {
			t.Fatalf("storage = %+v", cfg.Storage)
		}
		if cfg.Storage.S3.Bucket != "relay-objects" || cfg.Storage.S3.Prefix != "whalerein-relay/test" {
			t.Fatalf("s3 = %+v", cfg.Storage.S3)
		}
	})

	t.Run("root_dir points at a missing directory", func(t *testing.T) {
		root := filepath.Join(t.TempDir(), "must-not-be-created")
		yaml := strings.Replace(s3YAML(),
			"  # root_dir is intentionally absent for s3.\n",
			"  root_dir: \""+root+"\"\n", 1)
		cfg, err := Parse([]byte(yaml), env(validEnv()))
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}
		if cfg.Storage.RootDir != root {
			t.Fatalf("root_dir = %q", cfg.Storage.RootDir)
		}
		if _, err := os.Stat(root); !os.IsNotExist(err) {
			t.Fatalf("s3 mode touched the payload directory: %v", err)
		}
	})
}

func TestS3BackendRequiresProviderSettings(t *testing.T) {
	cases := []struct {
		name string
		old  string
		new  string
		want string
	}{
		{"missing bucket", `bucket: "relay-objects"`, `bucket: ""`, "storage.s3.bucket"},
		{"missing region", `region: "test-region-1"`, `region: ""`, "storage.s3.region"},
		{"missing access key", `access_key_id: "test-access-key"`, `access_key_id: ""`, "storage.s3.access_key_id"},
		{"missing secret", `secret_access_key: "test-secret-value"`, `secret_access_key: ""`, "storage.s3.secret_access_key"},
		{"leading slash prefix", `prefix: "whalerein-relay/test"`, `prefix: "/absolute"`, "storage.s3.prefix"},
		{"parent traversal prefix", `prefix: "whalerein-relay/test"`, `prefix: "relay/../escape"`, "storage.s3.prefix"},
		{"non-printable prefix", `prefix: "whalerein-relay/test"`, `prefix: "relay/\u0001"`, "storage.s3.prefix"},
		{"zero presign ttl", `presign_ttl: 10m`, `presign_ttl: 0s`, "storage.s3.presign_ttl must be positive"},
		{"presign ttl above limit", `presign_ttl: 10m`, `presign_ttl: 169h`, "must not exceed 7 days"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			yaml := strings.Replace(s3YAML(), tc.old, tc.new, 1)
			_, err := Parse([]byte(yaml), env(validEnv()))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error = %v, want %q", err, tc.want)
			}
		})
	}
}

func TestS3BackendRequiresPositiveIOTimeouts(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*Config)
		want   string
	}{
		{"zero upload timeout", func(c *Config) { c.Storage.UploadTimeout = 0 }, "storage.upload_timeout"},
		{"zero read timeout", func(c *Config) { c.Storage.ReadTimeout = 0 }, "storage.read_timeout"},
		{"presign reaches retention", func(c *Config) { c.Storage.S3.PresignTTL = c.Storage.Retention }, "presign_ttl must leave"},
		{"missing node_id", func(c *Config) { c.Storage.NodeID = "" }, "storage.node_id is required"},
		{"invalid owner_id", func(c *Config) { c.Storage.OwnerID = "bad|owner" }, "storage.owner_id"},
		{"inverted host byte limit", func(c *Config) { c.Storage.MaxHostBytes = c.Storage.MaxObjectBytes - 1 }, "storage.max_host_bytes"},
		{"zero cleanup batch", func(c *Config) { c.Storage.CleanupBatch = 0 }, "storage.cleanup_batch"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg, err := Parse([]byte(s3YAML()), env(validEnv()))
			if err != nil {
				t.Fatalf("Parse: %v", err)
			}
			tc.mutate(&cfg)
			err = cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error = %v, want %q", err, tc.want)
			}
		})
	}
}

func TestS3BackendAcceptsExactLimits(t *testing.T) {
	// A seven-day presign TTL is the provider maximum and is accepted only
	// while retention still leaves a positive clock-skew budget below it.
	yaml := strings.Replace(s3YAML(), `  s3:`, "  retention: 192h\n  s3:", 1)
	yaml = strings.Replace(yaml, `presign_ttl: 10m`, `presign_ttl: 168h`, 1)
	cfg, err := Parse([]byte(yaml), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	if cfg.Storage.S3.PresignTTL.D() != 7*24*time.Hour {
		t.Fatalf("s3 bounds = %+v", cfg.Storage.S3)
	}
}

func TestS3RedactionOmitsCredentials(t *testing.T) {
	cfg, err := Parse([]byte(s3YAML()), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	redacted := cfg.Redacted()
	want := map[string]any{
		"storage_backend":        StorageBackendS3,
		"storage_s3_bucket":      "relay-objects",
		"storage_s3_region":      "test-region-1",
		"storage_s3_endpoint":    "https://s3.example.com",
		"storage_s3_prefix":      "whalerein-relay/test",
		"storage_s3_presign_ttl": "10m0s",
	}
	for key, value := range want {
		got, ok := redacted[key]
		if !ok || got != value {
			t.Fatalf("redacted[%s] = %v, want %v", key, got, value)
		}
	}
	for key, value := range redacted {
		lower := strings.ToLower(key)
		if strings.Contains(lower, "access_key") || strings.Contains(lower, "secret") || strings.Contains(lower, "session") {
			t.Fatalf("redacted summary exposes credential key %q", key)
		}
		text, ok := value.(string)
		if !ok {
			continue
		}
		for _, secret := range []string{"test-secret-value", "test-session-value"} {
			if strings.Contains(text, secret) {
				t.Fatalf("redacted[%s] leaked a credential: %q", key, text)
			}
		}
	}
}
