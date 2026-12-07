package sync

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
)

// externalSyncConfig returns a complete external-mode configuration with the
// sync channel enabled and no other dependencies.
func externalSyncConfig() config.Config {
	cfg := config.Default()
	cfg.Mode = "external"
	cfg.External.ControlURL = "https://cloud.example.test"
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Incarnation = "inc-1"
	return cfg
}

func TestNewFromConfigIsNilWhenTheChannelIsNotConfigured(t *testing.T) {
	cfg := config.Default()
	client, err := NewFromConfig(cfg, "test", nil, nil, nil)
	if err != nil || client != nil {
		t.Fatalf("standalone client = %v, err = %v", client, err)
	}

	cfg = externalSyncConfig()
	cfg.External.Sync.Enabled = false
	client, err = NewFromConfig(cfg, "test", nil, nil, nil)
	if err != nil || client != nil {
		t.Fatalf("disabled client = %v, err = %v", client, err)
	}

	for name, mutate := range map[string]func(*config.Config){
		"no control URL": func(c *config.Config) { c.External.ControlURL = "" },
		"no node token":  func(c *config.Config) { c.External.NodeToken = "" },
	} {
		cfg = externalSyncConfig()
		mutate(&cfg)
		client, err = NewFromConfig(cfg, "test", nil, nil, nil)
		if err != nil || client != nil {
			t.Errorf("%s: client = %v, err = %v", name, client, err)
		}
	}
}

func TestNewFromConfigRequiresACompleteIdentity(t *testing.T) {
	cfg := externalSyncConfig()
	cfg.External.NodeID = ""
	if _, err := NewFromConfig(cfg, "test", newTestStore(t), nil, nil); err == nil {
		t.Fatal("a node without an id was accepted")
	}

	cfg = externalSyncConfig()
	cfg.External.Incarnation = ""
	if _, err := NewFromConfig(cfg, "test", newTestStore(t), nil, nil); err == nil {
		t.Fatal("a node without an incarnation was accepted")
	}

	cfg = externalSyncConfig()
	cfg.External.ControlURL = "cloud.example.test"
	if _, err := NewFromConfig(cfg, "test", newTestStore(t), nil, nil); err == nil {
		t.Fatal("a relative control URL was accepted")
	}

	// A complete identity without a migrated store cannot build a client: the
	// durable outbox is required before the first poll.
	cfg = externalSyncConfig()
	if _, err := NewFromConfig(cfg, "test", nil, nil, nil); err == nil {
		t.Fatal("a nil store was accepted")
	}
}

func TestNewFromConfigBuildsAnEnabledChannel(t *testing.T) {
	cfg := externalSyncConfig()
	called := 0
	client, err := NewFromConfig(cfg, "test-version", newTestStore(t), nil, func(time.Time) { called++ })
	if err != nil || client == nil {
		t.Fatalf("client = %v, err = %v", client, err)
	}
	if client.Hold() != cfg.External.Sync.Hold.D() {
		t.Fatalf("hold = %s", client.Hold())
	}
	if client.ReportInterval() != cfg.External.Sync.ReportInterval.D() {
		t.Fatalf("report interval = %s", client.ReportInterval())
	}
	if client.config.Version != "test-version" {
		t.Fatalf("version = %q", client.config.Version)
	}
	// The success hook is a callback: construction must not invoke it.
	if called != 0 {
		t.Fatalf("success hook fired %d times at construction", called)
	}
	// The health closure is content-free and reports the configured capacity.
	health := client.config.Health(context.Background())
	if !health.Ready || health.Capacity != uint32(cfg.External.NodeCapacity) {
		t.Fatalf("health = %+v", health)
	}
	if state := client.config.State(); state != "ready" {
		t.Fatalf("state = %q", state)
	}
	cfg.Drain = true
	draining, err := NewFromConfig(cfg, "test-version", newTestStore(t), nil, nil)
	if err != nil || draining == nil {
		t.Fatalf("draining client = %v, err = %v", draining, err)
	}
	if state := draining.config.State(); state != "draining" {
		t.Fatalf("draining state = %q", state)
	}
}
