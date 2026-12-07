package main

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/authority"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func externalTrust(cfg config.Config) (external.Trust, error) {
	trust := external.Trust{
		Issuer:                   cfg.External.Issuer,
		ServiceIdentity:          cfg.External.ServiceIdentity,
		Region:                   cfg.External.Region,
		SessionEnvironment:       cfg.External.SessionEnvironment,
		SessionAuthorityRevision: cfg.External.SessionAuthorityRevision,
		ClockSkew:                cfg.External.ClockSkew.D(),
	}
	for _, key := range cfg.External.VerificationKeys {
		material, err := base64.RawURLEncoding.DecodeString(key.PublicKey)
		if err != nil {
			return external.Trust{}, fmt.Errorf("external key %s: %w", key.ID, err)
		}
		if len(material) != ed25519.PublicKeySize {
			return external.Trust{}, fmt.Errorf("external key %s is not an Ed25519 public key", key.ID)
		}
		trust.Keys = append(trust.Keys, external.VerificationKey{
			ID:        key.ID,
			PublicKey: ed25519.PublicKey(material),
			NotBefore: key.NotBefore.Time(),
			NotAfter:  key.NotAfter.Time(),
		})
	}
	return trust, nil
}

func authorityPublicKey(trust external.Trust) []byte {
	if len(trust.Keys) == 0 {
		return nil
	}
	return trust.Keys[0].PublicKey
}

func runAuthorityWorker(ctx context.Context, client authority.AuthorityIssuer, db *store.Store,
	routes *route.Service, publisher authority.Publisher, publications *authority.Tracker,
	cfg config.Config, logger *slog.Logger) {
	if client == nil || cfg.External.SessionEnvironment == "" {
		return
	}
	if publications == nil {
		publications = authority.NewTracker()
	}
	worker := &authority.Worker{
		Scopes: db, Routes: routes, Control: client, Publisher: publisher,
		Publications: publications,
		NodeID:       cfg.External.NodeID, Incarnation: cfg.External.Incarnation,
		Environment: cfg.External.SessionEnvironment, Logger: logger,
	}
	worker.Run(ctx)
}

func pendingRoutes(service *route.Service) float64 {
	if service == nil {
		return 0
	}
	return float64(service.PendingCount())
}

func earliestSessionExpiryUnix(db *store.Store) float64 {
	ctx, cancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
	defer cancel()
	expires, ok, err := db.EarliestSessionExpiry(ctx)
	if err != nil || !ok {
		return 0
	}
	return float64(expires.Unix())
}

func observeRoute(metrics *diagnostics.Metrics, operation string, ok bool) {
	outcome := "failure"
	if ok {
		outcome = "success"
	}
	if operation == "close" {
		metrics.RouteClose.WithLabelValues(outcome).Inc()
		return
	}
	metrics.RouteAttach.WithLabelValues(outcome).Inc()
}

// processHostReady runs readiness side effects in a fixed order. A graceful
// close is terminal for the route and does not advance enrollment readiness.
// Display metadata is Host-owned and metadata-only, so persisting it is
// non-fatal to readiness and logs only a stable code: neither the values nor
// the storage error may reach a log.
func processHostReady(ctx context.Context, hostID string, ready *whalereinv1.HostReady, routes *route.Service,
	setDirectory func(context.Context, string, string, string) error,
	replayRevocations func(context.Context, string) error, handleEnrollment func(context.Context, string) error,
	logger *slog.Logger) error {
	if setDirectory != nil {
		if err := setDirectory(ctx, hostID, ready.GetDisplayName(), ready.GetOsFamily()); err != nil && logger != nil {
			logger.Warn("host directory persist failed", "code", "host_directory_persist_failed")
		}
	}
	if ready.GetRouteClosing() {
		return routes.Close(ctx, hostID, ready)
	}
	revocationErr := replayRevocations(ctx, hostID)
	routeErr := routes.Attach(ctx, hostID, ready)
	enrollmentErr := handleEnrollment(ctx, hostID)
	return errors.Join(revocationErr, enrollmentErr, routeErr)
}

// blockSetReadiness reports readiness until the block enforcement worker has
// completed its first reconcile.
func blockSetReadiness(ready func() bool) func(context.Context) error {
	return func(context.Context) error {
		if !ready() {
			return errors.New("workspace block set is not reconciled")
		}
		return nil
	}
}
