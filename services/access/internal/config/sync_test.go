package config

import (
	"encoding/base64"
	"strings"
	"testing"
	"time"
)

func validExternalConfig(t *testing.T) Config {
	t.Helper()
	cfg := validConfig(t)
	cfg.Mode = "external"
	cfg.External = ExternalConfig{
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
		Sync: Default().External.Sync,
	}
	return cfg
}

func TestExternalSyncDefaultsAreConservativeAndBackwardCompatible(t *testing.T) {
	cfg := validConfig(t)
	sync := cfg.External.Sync
	if !sync.Enabled {
		t.Fatal("sync is disabled by default")
	}
	if sync.Hold.D() != 20*time.Second || sync.ReportInterval.D() != 60*time.Second ||
		sync.RequestTimeout.D() != 10*time.Second || sync.PushTimeout.D() != 5*time.Second {
		t.Fatalf("sync defaults = %+v", sync)
	}
	external := validExternalConfig(t)
	if err := external.Validate(); err != nil {
		t.Fatalf("existing external configuration without a sync section was refused: %v", err)
	}
}

func TestExternalSyncSectionIsParsed(t *testing.T) {
	raw := minimalYAML + `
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
  control_url: "https://central.fixture.test"
  node_id: "node-a"
  node_token: "node-token-value"
  incarnation: "inc-1"
  node_capacity: 8
  sync:
    enabled: false
    hold: 12s
    report_interval: 30s
    request_timeout: 4s
    push_timeout: 2s
`
	cfg, err := Parse([]byte(raw), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	sync := cfg.External.Sync
	if sync.Enabled || sync.Hold.D() != 12*time.Second || sync.ReportInterval.D() != 30*time.Second ||
		sync.RequestTimeout.D() != 4*time.Second || sync.PushTimeout.D() != 2*time.Second {
		t.Fatalf("sync section = %+v", sync)
	}
	redacted := cfg.Redacted()
	if redacted["external_sync_enabled"] != false {
		t.Fatalf("redacted sync enabled = %v", redacted["external_sync_enabled"])
	}
}

func TestExternalSyncValidation(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*ExternalSyncConfig)
		want   string
	}{
		{"rejects zero hold", func(s *ExternalSyncConfig) { s.Hold = 0 }, "external.sync.hold must be positive"},
		{"rejects negative hold", func(s *ExternalSyncConfig) { s.Hold = Duration(-time.Second) }, "external.sync.hold must be positive"},
		{"rejects excessive hold", func(s *ExternalSyncConfig) { s.Hold = Duration(61 * time.Second) }, "must not exceed 60s"},
		{"rejects zero report interval", func(s *ExternalSyncConfig) { s.ReportInterval = 0 }, "report_interval must be positive"},
		{"rejects zero request timeout", func(s *ExternalSyncConfig) { s.RequestTimeout = 0 }, "request_timeout must be positive"},
		{"rejects zero push timeout", func(s *ExternalSyncConfig) { s.PushTimeout = 0 }, "push_timeout must be positive"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg := validExternalConfig(t)
			tc.mutate(&cfg.External.Sync)
			err := cfg.Validate()
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestStandaloneModeRejectsAnExplicitSyncSection(t *testing.T) {
	cfg := validConfig(t)
	cfg.External.Sync.Hold = Duration(10 * time.Second)
	err := cfg.Validate()
	if err == nil || !strings.Contains(err.Error(), "external settings are only valid in external mode") {
		t.Fatalf("err = %v", err)
	}
}
