package main

import (
	"context"
	"fmt"
	"log/slog"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/relay"
	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type objectStorage struct {
	payloads  *payload.Service
	backend   relay.Backend
	readiness readinessStorage
}

// openObjectStorage binds the configured backend before accepting reservations.
// The binding prevents a configuration change from reinterpreting retained
// objects. Reconciliation runs once before readiness and can retry later.
func openObjectStorage(ctx context.Context, cfg config.Config, db *store.Store, metrics *diagnostics.Metrics, logger *slog.Logger) (objectStorage, error) {
	var storage objectStorage
	switch cfg.Storage.Backend {
	case config.StorageBackendS3:
		s3Config := s3payloadConfig(cfg)
		if err := db.BindObjectTransport(ctx, store.ObjectBackendS3, relay.S3Destination(s3Config)); err != nil {
			return objectStorage{}, fmt.Errorf("object transport binding: %w", err)
		}
		s3Backend, err := relay.NewS3Backend(ctx, s3Config, db, payloadLimits(cfg),
			cfg.Storage.NodeID, ownerNodeID(cfg), metrics, logger)
		if err != nil {
			return objectStorage{}, fmt.Errorf("s3 payload storage: %w", err)
		}
		s3Backend.SetMaxRetention(cfg.Storage.Retention.D())
		storage.backend = s3Backend
		storage.readiness = s3Backend
		// A bounded reconciliation pass settles a lost Complete or a crash
		// before the node advertises readiness. Uncertain work stays charged.
		if err := s3Backend.Recover(ctx); err != nil {
			logger.Warn("s3 payload reconciliation failed", "error", err.Error())
		}
	case "", config.StorageBackendAccessHTTP:
		service, err := payload.New(payload.Dependencies{
			Store:   db,
			Config:  payloadConfig(cfg),
			Metrics: metrics,
			Logger:  logger,
		})
		if err != nil {
			return objectStorage{}, fmt.Errorf("payload storage: %w", err)
		}
		storage.payloads = service
		if service.Enabled() {
			storage.readiness = service
			storage.backend = relay.NewAccessHTTPBackend(service)
			if err := db.BindObjectTransport(ctx, store.ObjectBackendHTTP, cfg.Storage.RootDir); err != nil {
				return objectStorage{}, fmt.Errorf("object transport binding: %w", err)
			}
			// A bounded reconciliation pass repairs a crash before the node
			// advertises readiness. Failures are retryable and stay charged.
			if err := service.Recover(ctx); err != nil {
				logger.Warn("payload storage reconciliation failed", "error", err.Error())
			}
		}
	default:
		return objectStorage{}, fmt.Errorf("unsupported storage backend %q", cfg.Storage.Backend)
	}
	return storage, nil
}

// payloadConfig converts validated operator settings into the payload package
// seam.
func payloadConfig(cfg config.Config) payload.Config {
	return payload.Config{
		Enabled:               cfg.Storage.Enabled,
		RootDir:               cfg.Storage.RootDir,
		NodeID:                cfg.Storage.NodeID,
		OwnerID:               cfg.Storage.OwnerID,
		MaxObjectBytes:        cfg.Storage.MaxObjectBytes,
		MaxHostBytes:          cfg.Storage.MaxHostBytes,
		MaxNodeBytes:          cfg.Storage.MaxNodeBytes,
		MaxObjects:            cfg.Storage.MaxObjects,
		MaxActiveUploads:      cfg.Storage.MaxActiveUploads,
		FreeSpaceReserveBytes: cfg.Storage.FreeSpaceReserveBytes,
		Retention:             cfg.Storage.Retention.D(),
		CleanupInterval:       cfg.Storage.CleanupInterval.D(),
		CleanupBatch:          cfg.Storage.CleanupBatch,
		UploadTimeout:         cfg.Storage.UploadTimeout.D(),
		ReadTimeout:           cfg.Storage.ReadTimeout.D(),
	}
}

// storageWorker runs cleanup through the local payload service when HTTP
// stores bytes on this node. With S3, the relay service delegates to its backend.
func storageWorker(payloadService *payload.Service, relayService *relay.Service) relay.StorageWorker {
	if payloadService != nil {
		return relay.NewPayloadStorageWorker(payloadService)
	}
	return relay.NewObjectBackendWorker(relayService)
}

// payloadLimits converts validated operator settings into the shared
// admission bounds used by both object backends.
func payloadLimits(cfg config.Config) store.PayloadLimits {
	return store.PayloadLimits{
		MaxObjectBytes:   cfg.Storage.MaxObjectBytes,
		MaxHostBytes:     cfg.Storage.MaxHostBytes,
		MaxNodeBytes:     cfg.Storage.MaxNodeBytes,
		MaxObjects:       cfg.Storage.MaxObjects,
		MaxActiveUploads: cfg.Storage.MaxActiveUploads,
	}
}

// s3payloadConfig converts the validated s3 section into the provider adapter
// seam. Credentials stay in memory and are never logged.
func s3payloadConfig(cfg config.Config) s3payload.Config {
	return s3payload.Config{
		Bucket:          cfg.Storage.S3.Bucket,
		Region:          cfg.Storage.S3.Region,
		Endpoint:        cfg.Storage.S3.Endpoint,
		Prefix:          cfg.Storage.S3.Prefix,
		ForcePathStyle:  cfg.Storage.S3.ForcePathStyle,
		PresignTTL:      cfg.Storage.S3.PresignTTL.D(),
		AccessKeyID:     cfg.Storage.S3.AccessKeyID,
		SecretAccessKey: cfg.Storage.S3.SecretAccessKey,
		SessionToken:    cfg.Storage.S3.SessionToken,
		UploadTimeout:   cfg.Storage.UploadTimeout.D(),
		ReadTimeout:     cfg.Storage.ReadTimeout.D(),
	}
}

// ownerNodeID resolves the configured reference owner for admission checks.
func ownerNodeID(cfg config.Config) string {
	if cfg.Storage.OwnerID != "" {
		return cfg.Storage.OwnerID
	}
	return cfg.Storage.NodeID
}
