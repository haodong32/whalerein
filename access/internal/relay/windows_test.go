package relay

import (
	"strings"
	"testing"
	"time"
)

// TestNewRejectsWindowsWithoutSkewBudget proves startup fails with a clear
// configuration error when retention, transfer, presign and signature windows
// leave no positive clock-skew budget.
func TestNewRejectsWindowsWithoutSkewBudget(t *testing.T) {
	base := func() Config {
		return Config{
			Enabled: true, NodeID: "node-1", OwnerID: "owner-1",
			Retention: 10 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
		}
	}
	build := func(config Config) error {
		backend := &fakeBackend{mode: BackendAccessHTTP}
		if config.Backend == string(BackendS3) {
			backend.mode = BackendS3
		}
		_, err := New(Dependencies{Auth: &fakeAuth{}, Store: &fakeStore{}, Payloads: &fakePayloads{}, Backend: backend, Config: config})
		return err
	}
	if err := build(base()); err != nil {
		t.Fatalf("valid windows rejected: %v", err)
	}

	cases := []struct {
		name   string
		mutate func(*Config)
		want   string
	}{
		{"retention inside signature window", func(c *Config) { c.Retention = 3 * time.Minute }, "signature window"},
		{"upload window leaves no margin", func(c *Config) {
			c.Retention = 5 * time.Minute
			c.UploadTimeout = 4*time.Minute + 30*time.Second
		}, "upload timeout"},
		{"read window leaves no margin", func(c *Config) {
			c.Retention = 5 * time.Minute
			c.ReadTimeout = 4*time.Minute + 30*time.Second
		}, "read timeout"},
		{"s3 presign reaches retention", func(c *Config) {
			c.Backend = string(BackendS3)
			c.PresignTTL = 10 * time.Minute
		}, "presign ttl"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			config := base()
			tc.mutate(&config)
			err := build(config)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error = %v, want %q", err, tc.want)
			}
		})
	}

	// A presign window with a positive margin is accepted in s3 mode.
	config := base()
	config.Backend = string(BackendS3)
	config.PresignTTL = 8 * time.Minute
	if err := build(config); err != nil {
		t.Fatalf("acceptable presign rejected: %v", err)
	}
}
