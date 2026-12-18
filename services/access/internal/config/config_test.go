package config

import (
	"encoding/base64"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"gopkg.in/yaml.v3"
)

const minimalYAML = `
listen: "127.0.0.1:18080"
public_url: "https://access.example.com"
database_path: "${DB_URL}"
admin_token: "${ADMIN_TOKEN}"
host_provisioning_token: "${HOST_TOKEN}"
ws:
  public_url: "wss://ws.example.com/v1/ws"
storage:
  backend: access-http
`

func env(lookup map[string]string) func(string) (string, bool) {
	return func(name string) (string, bool) {
		value, ok := lookup[name]
		return value, ok
	}
}

func validEnv() map[string]string {
	return map[string]string{
		"DB_URL":      "postgres://access@db/access",
		"ADMIN_TOKEN": "admin-secret",
		"HOST_TOKEN":  "host-secret",
	}
}

func TestParseMinimalConfigurationAppliesDefaults(t *testing.T) {
	cfg, err := Parse([]byte(minimalYAML), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	if cfg.Listen != "127.0.0.1:18080" {
		t.Fatalf("listen = %s", cfg.Listen)
	}
	if cfg.Pairing.InvitationTTL.D() != 10*time.Minute || cfg.Requests.Lease.D() != 30*time.Second {
		t.Fatalf("defaults not applied: %+v", cfg)
	}
	if cfg.HTTP.MaxBodyBytes != 24<<20 || cfg.Requests.MaxResultBytes != 16<<20 || cfg.Protocol.Version != MinSupportedProtocolVersion || cfg.Log.Level != "info" {
		t.Fatalf("defaults not applied: %+v", cfg)
	}
	if cfg.WS.MaxFrame != 1<<20 || cfg.WS.PingInterval.D() != 20*time.Second || cfg.WS.IdleTimeout.D() != 60*time.Second {
		t.Fatalf("ws defaults not applied: %+v", cfg.WS)
	}
	if cfg.Admission.MaxEntries != 10000 || cfg.Admission.TTL.D() != 5*time.Minute || cfg.Admission.MaxBackgroundLoads != 64 {
		t.Fatalf("admission defaults not applied: %+v", cfg.Admission)
	}
	if cfg.Storage.FenceRetention.D() != 30*24*time.Hour || cfg.Storage.FenceMaxPerHost != 4096 {
		t.Fatalf("fence defaults not applied: retention=%s max=%d", cfg.Storage.FenceRetention.D(), cfg.Storage.FenceMaxPerHost)
	}
}

func TestParseDrainFlag(t *testing.T) {
	cfg, err := Parse([]byte(minimalYAML+"\ndrain: true\n"), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	if !cfg.Drain {
		t.Fatal("drain flag was not parsed")
	}
}

func TestParseEnvironmentDefaultsAndEscapedDollarSigns(t *testing.T) {
	yaml := strings.Replace(minimalYAML, "${DB_URL}", "${DB_URL}", 1)
	yaml = strings.Replace(yaml, "${ADMIN_TOKEN}", "${MISSING:-fallback-admin}", 1)
	yaml = strings.Replace(yaml, "access.example.com", "access.example.com", 1)
	yaml += "\nlog:\n  level: \"${LOG_LEVEL:-debug}\"\n"
	cfg, err := Parse([]byte(yaml), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	if cfg.AdminToken != "fallback-admin" || cfg.Log.Level != "debug" {
		t.Fatalf("env defaults not applied: admin=%q log=%q", cfg.AdminToken, cfg.Log.Level)
	}
	escaped, err := expandEnv([]byte("password: $$literal"), env(nil))
	if err != nil {
		t.Fatal(err)
	}
	if string(escaped) != "password: $literal" {
		t.Fatalf("escaped = %q", escaped)
	}
}

func TestParseRejectsMissingEnvironmentVariable(t *testing.T) {
	_, err := Parse([]byte(minimalYAML), env(map[string]string{}))
	if err == nil || !strings.Contains(err.Error(), "missing required environment") {
		t.Fatalf("err = %v", err)
	}
}

func TestParseRejectsUnknownConfigurationField(t *testing.T) {
	_, err := Parse([]byte(strings.Replace(minimalYAML, "listen:", "unknown_field: 1\nlisten:", 1)), env(validEnv()))
	if err == nil || !strings.Contains(err.Error(), "field unknown_field not found") {
		t.Fatalf("err = %v", err)
	}
}

func TestParseRejectsInvalidDuration(t *testing.T) {
	_, err := Parse([]byte(minimalYAML+"\nrequests:\n  lease: nonsense\n"), env(validEnv()))
	if err == nil || !strings.Contains(err.Error(), "invalid duration") {
		t.Fatalf("err = %v", err)
	}
}

func TestLoadResolvesEnvironmentAndReadsConfiguration(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte(minimalYAML), 0o600); err != nil {
		t.Fatal(err)
	}
	for name, value := range validEnv() {
		t.Setenv(name, value)
	}
	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if cfg.DatabasePath == "" {
		t.Fatal("database URL empty")
	}
	if _, err := LoadWithEnv(filepath.Join(dir, "missing.yaml"), env(validEnv())); err == nil {
		t.Fatal("expected missing file error")
	}
	if _, err := LoadWithEnv(path, env(validEnv())); err != nil {
		t.Fatalf("LoadWithEnv: %v", err)
	}
}

func validConfig(t *testing.T) Config {
	t.Helper()
	cfg, err := Parse([]byte(minimalYAML), env(validEnv()))
	if err != nil {
		t.Fatal(err)
	}
	return cfg
}

func TestValidateRejectsInvalidConfigurationValues(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*Config)
		want   string
	}{
		{"rejects unsupported public URL scheme", func(c *Config) { c.PublicURL = "ftp://x" }, "public_url must be"},
		{"rejects unsupported advertised ws URL scheme", func(c *Config) { c.WS.PublicURL = "http://x" }, "ws.public_url must use"},
		{"rejects negative HTTP body limit", func(c *Config) { c.HTTP.MaxBodyBytes = -1 }, "max_body_bytes"},
		{"rejects nonpositive HTTP timeout", func(c *Config) { c.HTTP.ReadTimeout = 0 }, "http timeouts"},
		{"rejects malformed trusted proxy", func(c *Config) { c.HTTP.ClientAddress.TrustedProxies = []string{"172.18.0.0"} }, "trusted_proxies"},
		{"rejects whole-space trusted proxy", func(c *Config) { c.HTTP.ClientAddress.TrustedProxies = []string{"0.0.0.0/0"} }, "whole address space"},
		{"rejects invalid reference window", func(c *Config) { c.HTTP.ClientReference.Window = "weekly" }, "client_reference.window"},
		{"rejects invalid reference key", func(c *Config) { c.HTTP.ClientReference.Key = "not-base64!" }, "client_reference.key"},
		{"rejects nonpositive admission entries", func(c *Config) { c.Admission.MaxEntries = 0 }, "admission tunables"},
		{"rejects nonpositive admission TTL", func(c *Config) { c.Admission.TTL = 0 }, "admission tunables"},
		{"rejects nonpositive admission load timeout", func(c *Config) { c.Admission.LoadTimeout = 0 }, "admission tunables"},
		{"rejects nonpositive background loads", func(c *Config) { c.Admission.MaxBackgroundLoads = 0 }, "admission tunables"},
		{"rejects nonpositive pairing failure limit", func(c *Config) { c.Pairing.MaxFailures = 0 }, "max_failures"},
		{"rejects nonpositive request batch size", func(c *Config) { c.Requests.BatchSize = 0 }, "requests tunables"},
		{"rejects negative retained result bound", func(c *Config) { c.Requests.MaxResultBytes = -1 }, "max_result_bytes"},
		{"rejects nonpositive revocation acknowledgement timeout", func(c *Config) { c.Revocation.AckTimeout = 0 }, "ack_timeout"},
		{"rejects nonpositive cleanup interval", func(c *Config) { c.Cleanup.Interval = 0 }, "cleanup durations"},
		{"rejects negative verify burst", func(c *Config) { c.Storage.Backend = StorageBackendAccessHTTP; c.Storage.VerifyBurst = -1 }, "verify_burst"},
		{"rejects nonfinite verify rate", func(c *Config) {
			c.Storage.Backend = StorageBackendAccessHTTP
			c.Storage.VerifyRatePerSecond = math.Inf(1)
		}, "verify_rate_per_second"},
		{"rejects negative fence burst", func(c *Config) { c.Storage.FenceBurst = -1 }, "fence_burst"},
		{"rejects nonfinite fence rate", func(c *Config) { c.Storage.FenceRatePerSecond = math.Inf(1) }, "fence_rate_per_second"},
		{"rejects negative fence cap", func(c *Config) { c.Storage.FenceMaxPerHost = -1 }, "fence_max_per_host"},
		{"rejects fence retention below object retention", func(c *Config) {
			c.Storage.Retention = Duration(48 * time.Hour)
			c.Storage.FenceRetention = Duration(24 * time.Hour)
		}, "fence_retention must exceed"},
		{"rejects unsupported protocol version", func(c *Config) { c.Protocol.Version = 0 }, "protocol.version"},
		{"rejects unsupported log level", func(c *Config) { c.Log.Level = "trace" }, "log.level"},
		{"rejects missing database URL", func(c *Config) { c.DatabasePath = "" }, "database_path is required"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg := validConfig(t)
			tc.mutate(&cfg)
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestRedactedConfigurationOmitsCredentials(t *testing.T) {
	cfg := validConfig(t)
	summary := cfg.Redacted()
	text := summaryString(summary)
	for _, secret := range []string{cfg.AdminToken, cfg.HostProvisioningToken, cfg.DatabasePath, "url-password"} {
		if secret != "" && strings.Contains(text, secret) {
			t.Fatalf("redacted summary contains secret %q: %s", secret, text)
		}
	}
	if !strings.Contains(text, "wss://ws.example.com/v1/ws") {
		t.Fatalf("summary missing sanitized relay URL: %s", text)
	}
}

func TestClientAddressConfigurationAndRedaction(t *testing.T) {
	cfg := validConfig(t)
	if cfg.HTTP.ClientReference.Window != "monthly" {
		t.Fatalf("default window = %q", cfg.HTTP.ClientReference.Window)
	}
	cfg.HTTP.ClientAddress.TrustedProxies = []string{"172.18.0.0/16"}
	cfg.HTTP.ClientReference.Key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="
	cfg.HTTP.ClientReference.Window = "daily"
	if err := cfg.Validate(); err != nil {
		t.Fatalf("valid client address config rejected: %v", err)
	}
	summary := cfg.Redacted()
	text := summaryString(summary)
	if strings.Contains(text, cfg.HTTP.ClientReference.Key) {
		t.Fatalf("redacted summary contains the reference key: %s", text)
	}
	if summary["client_reference_enabled"] != true || summary["client_reference_window"] != "daily" {
		t.Fatalf("redacted client reference summary = %v", summary)
	}
	if summary["client_address_trusted_proxies"] != 1 {
		t.Fatalf("redacted trusted proxy count = %v", summary["client_address_trusted_proxies"])
	}
}

func summaryString(value map[string]any) string {
	var builder strings.Builder
	for key, item := range value {
		builder.WriteString(key)
		builder.WriteString("=")
		builder.WriteString(toString(item))
		builder.WriteString(";")
	}
	return builder.String()
}

func toString(value any) string {
	switch typed := value.(type) {
	case string:
		return typed
	default:
		return "other"
	}
}

func TestResolveWSPublicURLDerivesEndpointFromAccessScheme(t *testing.T) {
	cases := []struct {
		name    string
		cfg     Config
		want    string
		derived bool
	}{
		{"preserves explicitly configured WebSocket URL", Config{WS: WSConfig{PublicURL: "wss://ws.example.com/v1/ws/"}}, "wss://ws.example.com/v1/ws", false},
		{"derives WebSocket TLS URL from HTTPS origin", Config{PublicURL: "https://access.example.com"}, "wss://access.example.com/v1/ws", true},
		{"preserves custom HTTPS port in derived WebSocket URL", Config{PublicURL: "https://access.example.com:8443"}, "wss://access.example.com:8443/v1/ws", true},
		{"derives plaintext WebSocket URL from HTTP endpoint", Config{PublicURL: "http://127.0.0.1:8080"}, "ws://127.0.0.1:8080/v1/ws", true},
		{"returns no WebSocket URL for invalid Access URL", Config{PublicURL: ":::"}, "", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, derived := tc.cfg.ResolveWSPublicURL()
			if got != tc.want || derived != tc.derived {
				t.Fatalf("got %q derived=%v, want %q derived=%v", got, derived, tc.want, tc.derived)
			}
		})
	}
}

func yamlNode(value string) *yaml.Node {
	return &yaml.Node{Kind: yaml.ScalarNode, Value: value}
}

func TestDurationMarshalSerializesConfiguredDuration(t *testing.T) {
	value := Duration(90 * time.Second)
	marshaled, err := value.MarshalYAML()
	if err != nil || marshaled != "1m30s" {
		t.Fatalf("marshaled = %v, err = %v", marshaled, err)
	}
	var parsed Duration
	if err := parsed.UnmarshalYAML(yamlNode("2s")); err != nil || parsed.D() != 2*time.Second {
		t.Fatalf("parsed = %v, err = %v", parsed, err)
	}
	if err := parsed.UnmarshalYAML(yamlNode("")); err == nil {
		t.Fatal("expected invalid duration error")
	}
}

func TestExternalAccountModeRequiresExplicitTrust(t *testing.T) {
	// Selecting external mode without trust settings must fail: Access may not
	// guess an account service or silently stay in Standalone.
	c := validConfig(t)
	c.Mode = "external"
	err := c.Validate()
	if err == nil {
		t.Fatal("external mode without settings was accepted")
	}
	for _, required := range []string{
		"external.service_identity", "external.issuer", "external.region",
		"external.ws_url", "external.verification_keys",
	} {
		if !strings.Contains(err.Error(), required) {
			t.Fatalf("error should name %s: %v", required, err)
		}
	}
}

func TestUnknownModeIsRejected(t *testing.T) {
	c := Default()
	c.Mode = "managed"
	if err := c.Validate(); err == nil || !strings.Contains(err.Error(), `mode must be "standalone" or "external"`) {
		t.Fatalf("an unknown mode was accepted: %v", err)
	}
}

func TestExternalSettingsAreInvalidInStandaloneMode(t *testing.T) {
	for name, mutate := range map[string]func(*Config){
		"issuer":        func(c *Config) { c.External.Issuer = "fixture://issuer/a" },
		"node capacity": func(c *Config) { c.External.NodeCapacity = 8 },
	} {
		t.Run(name, func(t *testing.T) {
			c := validConfig(t)
			mutate(&c)
			if err := c.Validate(); err == nil || !strings.Contains(err.Error(), "only valid in external mode") {
				t.Fatalf("standalone accepted external %s setting: %v", name, err)
			}
		})
	}
}

func TestFullyConfiguredExternalModeIsAccepted(t *testing.T) {
	c := validConfig(t)
	c.Mode = "external"
	c.External = ExternalConfig{
		ServiceIdentity:          "https://access.fixture.test",
		Issuer:                   "fixture://issuer/a",
		Region:                   "fixture-a",
		WSURL:                    "wss://access.fixture.test/v1/ws",
		RequireDeviceSession:     true,
		SessionEnvironment:       "local",
		SessionAuthorityRevision: "revision-1",
		ClockSkew:                Duration(30 * time.Second),
		VerificationKeys: []ExternalVerificationKey{{
			ID:        "issuer-1",
			PublicKey: base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			NotBefore: Timestamp(time.Time{}),
			NotAfter:  Timestamp(time.Time{}),
		}},
	}
	if err := c.Validate(); err != nil {
		t.Fatalf("a complete external configuration was refused: %v", err)
	}
}

func TestExternalClockSkewIsBounded(t *testing.T) {
	base := func() Config {
		c := validConfig(t)
		c.Mode = "external"
		c.External = ExternalConfig{
			ServiceIdentity:          "https://access.fixture.test",
			Issuer:                   "fixture://issuer/a",
			Region:                   "fixture-a",
			WSURL:                    "wss://access.fixture.test/v1/ws",
			RequireDeviceSession:     true,
			SessionEnvironment:       "local",
			SessionAuthorityRevision: "revision-1",
			VerificationKeys: []ExternalVerificationKey{{
				ID:        "issuer-1",
				PublicKey: base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			}},
		}
		return c
	}
	for name, skew := range map[string]time.Duration{
		"negative":      -time.Second,
		"over a minute": 61 * time.Second,
	} {
		t.Run(name, func(t *testing.T) {
			c := base()
			c.External.ClockSkew = Duration(skew)
			if err := c.Validate(); err == nil || !strings.Contains(err.Error(), "external.clock_skew") {
				t.Fatalf("clock skew %s accepted: %v", skew, err)
			}
		})
	}
	for _, skew := range []time.Duration{0, 60 * time.Second} {
		c := base()
		c.External.ClockSkew = Duration(skew)
		if err := c.Validate(); err != nil {
			t.Fatalf("valid clock skew %s refused: %v", skew, err)
		}
	}
}

func TestExternalVerificationKeysAreValidated(t *testing.T) {
	base := func() Config {
		c := validConfig(t)
		c.Mode = "external"
		c.External = ExternalConfig{
			ServiceIdentity: "https://access.fixture.test",
			Issuer:          "fixture://issuer/a",
			Region:          "fixture-a",
			WSURL:           "wss://access.fixture.test/v1/ws",
			VerificationKeys: []ExternalVerificationKey{{
				ID:        "issuer-1",
				PublicKey: base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
			}},
		}
		return c
	}

	for name, mutate := range map[string]func(*Config){
		"duplicate id": func(c *Config) {
			key := c.External.VerificationKeys[0]
			c.External.VerificationKeys = append(c.External.VerificationKeys, key)
		},
		"missing id": func(c *Config) { c.External.VerificationKeys[0].ID = "" },
		"not base64": func(c *Config) { c.External.VerificationKeys[0].PublicKey = "not base64!" },
		"inverted window": func(c *Config) {
			c.External.VerificationKeys[0].NotBefore = Timestamp(time.Date(2040, 1, 1, 0, 0, 0, 0, time.UTC))
			c.External.VerificationKeys[0].NotAfter = Timestamp(time.Date(2030, 1, 1, 0, 0, 0, 0, time.UTC))
		},
		"service identity": func(c *Config) { c.External.ServiceIdentity = "not-a-url" },
	} {
		t.Run(name, func(t *testing.T) {
			c := base()
			mutate(&c)
			if err := c.Validate(); err == nil {
				t.Fatal("expected a validation error")
			}
		})
	}
}

func TestProtocolVersionOutsideTheSupportedRangeFailsConfiguration(t *testing.T) {
	for _, version := range []uint32{0, 2, 3} {
		t.Run("rejects protocol version", func(t *testing.T) {
			cfg := validConfig(t)
			cfg.Protocol.Version = version
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), "supported versions: 1-1") {
				t.Fatalf("version %d err = %v", version, err)
			}
		})
	}
	cfg := validConfig(t)
	cfg.Protocol.Version = MinSupportedProtocolVersion
	if err := cfg.Validate(); err != nil {
		t.Fatalf("supported version rejected: %v", err)
	}
}

func TestExternalModeRequiresDeviceSessions(t *testing.T) {
	c := validExternalConfig(t)
	c.External.RequireDeviceSession = false
	err := c.Validate()
	if err == nil || !strings.Contains(err.Error(), "external.require_device_session must be true") {
		t.Fatalf("external mode accepted disabled device sessions: %v", err)
	}
}

func TestExternalKeyWindowUsesTimestamps(t *testing.T) {
	base := validConfig(t)
	base.Mode = "external"
	base.External = ExternalConfig{
		ServiceIdentity:          "https://access.fixture.test",
		Issuer:                   "fixture://issuer/a",
		Region:                   "fixture-a",
		WSURL:                    "wss://access.fixture.test/v1/ws",
		RequireDeviceSession:     true,
		SessionEnvironment:       "local",
		SessionAuthorityRevision: "revision-1",
		VerificationKeys: []ExternalVerificationKey{{
			ID:        "issuer-1",
			PublicKey: base64.RawURLEncoding.EncodeToString(make([]byte, 32)),
		}},
	}

	// An omitted window is open on both sides: the operator pins the key, not
	// an expiry that was never written down.
	if err := base.Validate(); err != nil {
		t.Fatalf("an open window was refused: %v", err)
	}

	yaml := minimalYAML + `
mode: external
external:
  service_identity: "https://access.fixture.test"
  issuer: "fixture://issuer/a"
  region: "fixture-a"
  require_device_session: true
  session_environment: local
  session_authority_revision: revision-1
  ws_url: "wss://access.fixture.test:443"
  verification_keys:
    - id: k
      public_key: ` + base64.RawURLEncoding.EncodeToString(make([]byte, 32)) + `
      not_after: 2040-01-01T00:00:00Z
`
	parsed, err := Parse([]byte(yaml), env(validEnv()))
	if err != nil {
		t.Fatal(err)
	}
	key := parsed.External.VerificationKeys[0]
	if got := key.NotAfter.Time().UTC().Format(time.RFC3339); got != "2040-01-01T00:00:00Z" {
		t.Fatalf("not_after = %q", got)
	}
	if !key.NotBefore.Time().IsZero() {
		t.Fatalf("an omitted not_before must stay open: %v", key.NotBefore.Time())
	}
}

func TestExternalKeyWindowRejectsDurationsAndInvertedWindows(t *testing.T) {
	t.Setenv("WA_ACCEPTANCE", "1")
	for name, window := range map[string]string{
		"duration": "      not_after: 613620h\n",
		"inverted": "      not_before: 2040-01-01T00:00:00Z\n      not_after: 2030-01-01T00:00:00Z\n",
	} {
		t.Run(name, func(t *testing.T) {
			yaml := minimalYAML + `
mode: external
external:
  service_identity: "https://access.fixture.test"
  issuer: "fixture://issuer/a"
  region: "fixture-a"
  require_device_session: true
  session_environment: local
  session_authority_revision: revision-1
  ws_url: "wss://access.fixture.test:443"
  verification_keys:
    - id: k
      public_key: ` + base64.RawURLEncoding.EncodeToString(make([]byte, 32)) + `
` + window
			cfg, err := Parse([]byte(yaml), env(validEnv()))
			if err != nil {
				return // a duration fails at unmarshal time, which is correct
			}
			if err := cfg.Validate(); err == nil {
				t.Fatal("an invalid window was accepted")

			}
		})
	}
}

func TestExternalCentralNodeSettingsAreValidated(t *testing.T) {
	base := minimalYAML + `
mode: external
external:
  service_identity: "https://access.fixture.test"
  issuer: "fixture://issuer/a"
  region: "fixture-a"
  require_device_session: true
  session_environment: local
  session_authority_revision: revision-1
  ws_url: "wss://access.fixture.test:443"
  verification_keys:
    - id: k
      public_key: ` + base64.RawURLEncoding.EncodeToString(make([]byte, 32)) + `
`
	if _, err := Parse([]byte(base+`  control_url: "https://central.fixture.test"
`), env(validEnv())); err == nil {
		t.Fatal("partial central node settings were accepted")
	}
	complete := base + `  control_url: "https://central.fixture.test"
  node_id: "node-a"
  node_token: "node-token-value"
  incarnation: "inc-1"
  node_capacity: 8
`
	parsed, err := Parse([]byte(complete), env(validEnv()))
	if err != nil {
		t.Fatal(err)
	}
	if parsed.External.NodeID != "node-a" || parsed.External.NodeCapacity != 8 {
		t.Fatalf("node config = %#v", parsed.External)
	}
	redacted := parsed.Redacted()
	if _, ok := redacted["external.node_token"]; ok {
		t.Fatal("node token was redacted into a printable field")
	}
	insecure := strings.Replace(complete, "https://central.fixture.test", "http://central.example.test", 1)
	if _, err := Parse([]byte(insecure), env(validEnv())); err == nil {
		t.Fatal("plaintext Central control URL was accepted")
	}
	loopback := strings.Replace(complete, "https://central.fixture.test", "http://127.0.0.1:8080", 1)
	if _, err := Parse([]byte(loopback), env(validEnv())); err != nil {
		t.Fatalf("loopback control URL: %v", err)
	}
}

// TestWSConfigIsValidated proves the WebSocket transport keeps the same
// fail-closed shape as the rest of the node configuration.
func TestWSConfigIsValidated(t *testing.T) {
	base := validConfig(t)
	base.WS = Default().WS
	if err := base.Validate(); err != nil {
		t.Fatalf("disabled transport rejected: %v", err)
	}

	// The deployment mounts the transport on the public HTTPS handler, so no
	// dedicated listener is required and the config must accept an empty value.
	empty := base
	empty.WS.Listen = ""
	if err := empty.Validate(); err != nil {
		t.Fatalf("public-mount transport without a dedicated listener rejected: %v", err)
	}

	loopback := base
	loopback.WS.Listen = "127.0.0.1:8443"
	if err := loopback.Validate(); err != nil {
		t.Fatalf("loopback plaintext transport rejected: %v", err)
	}

	public := base
	public.WS.Listen = "0.0.0.0:8443"
	if err := public.Validate(); err == nil || !strings.Contains(err.Error(), "loopback") {
		t.Fatalf("public plaintext transport accepted: %v", err)
	}

	tls := public
	tls.WS.TLSCert, tls.WS.TLSKey = "/tmp/cert.pem", "/tmp/key.pem"
	if err := tls.Validate(); err != nil {
		t.Fatalf("TLS transport rejected: %v", err)
	}

	halfTLS := tls
	halfTLS.WS.TLSKey = ""
	if err := halfTLS.Validate(); err == nil || !strings.Contains(err.Error(), "configured together") {
		t.Fatalf("half TLS configuration accepted: %v", err)
	}

	disabledTLS := base
	disabledTLS.WS.Listen = ""
	disabledTLS.WS.TLSCert = "/tmp/cert.pem"
	if err := disabledTLS.Validate(); err == nil || !strings.Contains(err.Error(), "require ws.listen") {
		t.Fatalf("TLS without a listener accepted: %v", err)
	}

	for name, mutate := range map[string]func(*WSConfig){
		"frame bound":   func(ws *WSConfig) { ws.MaxFrame = 0 },
		"frame too big": func(ws *WSConfig) { ws.MaxFrame = (1 << 20) + 1 },
		"ping interval": func(ws *WSConfig) { ws.PingInterval = 0 },
		"idle timeout":  func(ws *WSConfig) { ws.IdleTimeout = ws.PingInterval },
		"missing port":  func(ws *WSConfig) { ws.Listen = "127.0.0.1" },
	} {
		cfg := loopback
		mutate(&cfg.WS)
		if err := cfg.Validate(); err == nil {
			t.Fatalf("%s: invalid transport accepted", name)
		}
	}
}

func TestListenAddressSyntaxIsValidated(t *testing.T) {
	base := validConfig(t)
	base.WS = Default().WS
	wsEmptyHost := base
	wsEmptyHost.WS.Listen = ":8443"
	wsEmptyHost.WS.TLSCert, wsEmptyHost.WS.TLSKey = "/tmp/cert.pem", "/tmp/key.pem"
	if err := wsEmptyHost.Validate(); err == nil || !strings.Contains(err.Error(), "ws.listen must be a host:port address") {
		t.Fatalf("empty ws.listen host error = %v, want host:port validation failure", err)
	}
	invalid := map[string]string{
		"missing port": "127.0.0.1",
		"out of range": "127.0.0.1:65536",
		"non-numeric":  "127.0.0.1:not-a-port",
		"empty port":   "127.0.0.1:",
		"host space":   "127.0.0.1 :8443",
	}
	for name, listen := range invalid {
		t.Run("public "+name, func(t *testing.T) {
			cfg := base
			cfg.Listen = listen
			if err := cfg.Validate(); err == nil || !strings.Contains(err.Error(), "listen must") {
				t.Fatalf("public listen %q error = %v, want listener syntax validation failure", listen, err)
			}
		})
	}
	for name, listen := range invalid {
		t.Run("ws "+name, func(t *testing.T) {
			cfg := base
			cfg.WS.Listen = listen
			// TLS removes the plaintext loopback check so malformed hosts are
			// only caught by listener syntax validation.
			cfg.WS.TLSCert, cfg.WS.TLSKey = "/tmp/cert.pem", "/tmp/key.pem"
			if err := cfg.Validate(); err == nil || !strings.Contains(err.Error(), "ws.listen") {
				t.Fatalf("ws.listen %q error = %v, want listener syntax validation failure", listen, err)
			}
		})
	}
	for _, listen := range []string{":8080", "127.0.0.1:0", "127.0.0.1:8080", "localhost:8080", "[::1]:8080"} {
		cfg := base
		cfg.Listen = listen
		if err := cfg.Validate(); err != nil {
			t.Fatalf("valid public listen %q rejected: %v", listen, err)
		}
	}
	for _, listen := range []string{"127.0.0.1:0", "127.0.0.1:8080", "localhost:8080", "[::1]:8080"} {
		cfg := base
		cfg.WS.Listen = listen
		if err := cfg.Validate(); err != nil {
			t.Fatalf("valid ws.listen %q rejected: %v", listen, err)
		}
	}
}
