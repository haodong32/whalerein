package config

import (
	"encoding/base64"
	"strings"
	"testing"
	"time"
)

func TestExternalMeterDefaultsAreEnabledAndBounded(t *testing.T) {
	cfg := Default()
	meter := cfg.External.Meter
	if !meter.Enabled {
		t.Fatal("meter is disabled by default")
	}
	if meter.ReportInterval.D() != 60*time.Second || meter.NICInterface != "eth0" ||
		meter.NICScope != "host" || meter.MaxInflightObjects != 8 {
		t.Fatalf("meter defaults = %+v", meter)
	}
	external := validExternalConfig(t)
	if err := external.Validate(); err != nil {
		t.Fatalf("an existing external configuration without a meter section was refused: %v", err)
	}
}

func TestExternalMeterSectionIsParsedAndRedacted(t *testing.T) {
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
  meter:
    enabled: false
    report_interval: 30s
    nic_interface: eth1
    nic_scope: container
    max_inflight_objects: 12
`
	cfg, err := Parse([]byte(raw), env(validEnv()))
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}
	meter := cfg.External.Meter
	if meter.Enabled || meter.ReportInterval.D() != 30*time.Second ||
		meter.NICInterface != "eth1" || meter.NICScope != "container" ||
		meter.MaxInflightObjects != 12 {
		t.Fatalf("meter section = %+v", meter)
	}
	redacted := cfg.Redacted()
	if redacted["external_meter_enabled"] != false ||
		redacted["external_meter_nic_scope"] != "container" ||
		redacted["external_meter_report_interval"] != "30s" ||
		redacted["external_meter_max_inflight_objects"] != 12 {
		t.Fatalf("redacted meter = %v", redacted)
	}
}

func TestExternalMeterValidation(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*ExternalMeterConfig)
		want   string
	}{
		{"zero interval", func(m *ExternalMeterConfig) { m.ReportInterval = 0 }, "report_interval must be positive"},
		{"too short", func(m *ExternalMeterConfig) { m.ReportInterval = Duration(9 * time.Second) }, "at least 10s"},
		{"too long", func(m *ExternalMeterConfig) { m.ReportInterval = Duration(11 * time.Minute) }, "must not exceed 10m"},
		{"bad scope", func(m *ExternalMeterConfig) { m.NICScope = "namespace" }, `nic_scope must be "host" or "container"`},
		{"missing interface", func(m *ExternalMeterConfig) { m.NICInterface = " " }, "nic_interface is required"},
		{"zero inflight uses the default", func(m *ExternalMeterConfig) { m.MaxInflightObjects = 0 }, ""},
		{"negative inflight", func(m *ExternalMeterConfig) { m.MaxInflightObjects = -1 }, "between 1 and 1024"},
		{"too many inflight", func(m *ExternalMeterConfig) { m.MaxInflightObjects = 1025 }, "between 1 and 1024"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cfg := validExternalConfig(t)
			cfg.External.Meter = Default().External.Meter
			tc.mutate(&cfg.External.Meter)
			err := cfg.Validate()
			if tc.want == "" {
				if err != nil {
					t.Fatalf("zero max_inflight_objects was refused: %v", err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestDisabledMeterMayOmitTheInterface(t *testing.T) {
	cfg := validExternalConfig(t)
	cfg.External.Meter = ExternalMeterConfig{Enabled: false, ReportInterval: Duration(time.Minute), NICScope: "host"}
	if err := cfg.Validate(); err != nil {
		t.Fatalf("disabled meter without an interface was refused: %v", err)
	}
}

func TestStandaloneModeRejectsAnExplicitMeterSection(t *testing.T) {
	cfg := validConfig(t)
	cfg.External.Meter.ReportInterval = Duration(30 * time.Second)
	err := cfg.Validate()
	if err == nil || !strings.Contains(err.Error(), "external settings are only valid in external mode") {
		t.Fatalf("err = %v", err)
	}
}
