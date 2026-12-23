package config

import (
	"strings"
	"testing"
)

// TestAdminListenIsLoopbackOnly pins the Standalone admin-plane listener: it is
// a required loopback host:port in Standalone mode and is never started by an
// External deployment.
func TestAdminListenIsLoopbackOnly(t *testing.T) {
	base := validConfig(t)
	if base.Mode != "standalone" {
		t.Fatalf("validConfig mode = %q", base.Mode)
	}
	if base.AdminListen != DefaultAdminListen {
		t.Fatalf("default admin_listen = %q", base.AdminListen)
	}
	cases := []struct {
		name   string
		mutate func(*Config)
		want   string
	}{
		{"rejects a public bind address", func(c *Config) { c.AdminListen = "0.0.0.0:8081" }, "admin_listen must bind a loopback address"},
		{"rejects a routable address", func(c *Config) { c.AdminListen = "192.0.2.10:8081" }, "admin_listen must bind a loopback address"},
		{"rejects a missing port", func(c *Config) { c.AdminListen = "127.0.0.1" }, "admin_listen must be a host:port address"},
		{"rejects a non-numeric port", func(c *Config) { c.AdminListen = "127.0.0.1:admin" }, "admin_listen must use a numeric port"},
		{"requires a value", func(c *Config) { c.AdminListen = "" }, "admin_listen is required in standalone mode"},
		{"rejects whitespace in the host", func(c *Config) { c.AdminListen = "127.0.0 .1:8081" }, "admin_listen must have a host without whitespace"},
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

	// localhost and IPv6 loopback are accepted.
	for _, address := range []string{"localhost:8081", "[::1]:8081", "127.0.0.1:0"} {
		cfg := validConfig(t)
		cfg.AdminListen = address
		if err := cfg.Validate(); err != nil {
			t.Fatalf("loopback %q rejected: %v", address, err)
		}
	}

	// Redacted reports the listener without exposing any secret, and external
	// mode needs no admin listener validation.
	cfg := validConfig(t)
	cfg.AdminListen = "127.0.0.1:9999"
	summary := cfg.Redacted()
	if summary["admin_listen"] != "127.0.0.1:9999" {
		t.Fatalf("redacted admin_listen = %v", summary["admin_listen"])
	}
	external := externalConfigForTest()
	external.AdminListen = ""
	if err := external.Validate(); err != nil {
		t.Fatalf("external mode unexpectedly validated the admin listener: %v", err)
	}
}

// externalConfigForTest builds an otherwise valid External configuration. It is
// local to this file because the package's main fixture is Standalone.
func externalConfigForTest() Config {
	cfg := Default()
	cfg.Mode = "external"
	cfg.Listen = "127.0.0.1:8080"
	cfg.PublicURL = "https://access.example.com"
	cfg.DatabasePath = "/var/lib/whalerein/data/access.db"
	cfg.AdminToken = "admin-token"
	cfg.HostProvisioningToken = "host-token"
	cfg.Storage.Backend = StorageBackendAccessHTTP
	cfg.External = ExternalConfig{
		RequireDeviceSession:     true,
		SessionEnvironment:       "fixture",
		SessionAuthorityRevision: "revision-1",
		ServiceIdentity:          "https://access.fixture.test",
		Issuer:                   "fixture://issuer/a",
		Region:                   "fixture-a",
		WSURL:                    "wss://access.fixture.test/v1/ws",
		VerificationKeys: []ExternalVerificationKey{{
			ID:        "issuer-1",
			PublicKey: "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
		}},
		Sync:  Default().External.Sync,
		Meter: Default().External.Meter,
	}
	return cfg
}
