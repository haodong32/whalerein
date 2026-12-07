package sync

import (
	"context"
	"log/slog"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// NewFromConfig builds the durable node sync client from the Access
// configuration. It returns nil without an error when the channel is not
// configured, so standalone and legacy deployments keep their existing
// startup path.
//
// An optional health provider supplies boot id, interface and cumulative NIC
// counters. When omitted, the client reports the content-free capacity
// heartbeat it always reported.
func NewFromConfig(cfg config.Config, version string, db *store.Store, logger *slog.Logger, onSuccess func(time.Time), health ...func(context.Context) Health) (*Client, error) {
	if cfg.Mode != "external" || !cfg.External.Sync.Enabled ||
		cfg.External.ControlURL == "" || cfg.External.NodeToken == "" {
		return nil, nil
	}
	healthProvider := func(context.Context) Health {
		return Health{Ready: true, Capacity: uint32(cfg.External.NodeCapacity)}
	}
	if len(health) > 0 && health[0] != nil {
		healthProvider = health[0]
	}
	reportInterval := cfg.External.Sync.ReportInterval.D()
	if cfg.External.Meter.Enabled && cfg.External.Meter.ReportInterval.D() > 0 {
		reportInterval = cfg.External.Meter.ReportInterval.D()
	}
	return New(Config{
		BaseURL:        cfg.External.ControlURL,
		Token:          cfg.External.NodeToken,
		NodeID:         cfg.External.NodeID,
		Incarnation:    cfg.External.Incarnation,
		RegionID:       cfg.External.Region,
		HTTPSURL:       cfg.PublicURL,
		MQTTURL:        cfg.External.MQTTURL,
		Version:        version,
		Capacity:       uint32(cfg.External.NodeCapacity),
		NICScope:       cfg.External.Meter.NICScope,
		Hold:           cfg.External.Sync.Hold.D(),
		ReportInterval: reportInterval,
		RequestTimeout: cfg.External.Sync.RequestTimeout.D(),
		PushTimeout:    cfg.External.Sync.PushTimeout.D(),
		Health:         healthProvider,
		// There is no operator drain setting in this milestone. The hello
		// therefore advertises the current operational state (ready); when a
		// drain flag is added, return "draining" here so the next hello carries
		// it without a separate control call.
		State:        func() string { return "ready" },
		NextSequence: db.NextNodeSequence,
		OnSuccess:    onSuccess,
	}, db, logger)
}
