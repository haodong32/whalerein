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
func NewFromConfig(cfg config.Config, version string, db *store.Store, logger *slog.Logger, onSuccess func(time.Time)) (*Client, error) {
	if cfg.Mode != "external" || !cfg.External.Sync.Enabled ||
		cfg.External.ControlURL == "" || cfg.External.NodeToken == "" {
		return nil, nil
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
		Hold:           cfg.External.Sync.Hold.D(),
		ReportInterval: cfg.External.Sync.ReportInterval.D(),
		RequestTimeout: cfg.External.Sync.RequestTimeout.D(),
		PushTimeout:    cfg.External.Sync.PushTimeout.D(),
		Health: func(context.Context) Health {
			return Health{Ready: true, Capacity: uint32(cfg.External.NodeCapacity)}
		},
		NextSequence: db.NextNodeSequence,
		OnSuccess:    onSuccess,
	}, db, logger)
}
