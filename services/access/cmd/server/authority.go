package main

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"errors"
	"fmt"
	"log/slog"
	"time"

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
	routeReady := routeErr == nil
	if routeErr != nil && !errors.Is(routeErr, route.ErrRouteAttachRefused) {
		// A duplicate HostReady can race a transient control failure after its
		// route already opened. That exact generation is ready even though the
		// redundant attach push is queued for retry; a terminal refusal or an
		// unopened route must not advance enrollment.
		if current, open := routes.Route(hostID); open &&
			current.GetGeneration() == ready.GetRouteGeneration() {
			routeReady = true
			routeErr = nil
		}
	}
	var enrollmentErr error
	if routeReady && handleEnrollment != nil {
		enrollmentErr = handleEnrollment(ctx, hostID)
	}
	return errors.Join(revocationErr, enrollmentErr, routeErr)
}

// hostReadyAdvancer marks a pending external enrollment ready.
type hostReadyAdvancer interface {
	HandleHostReady(ctx context.Context, hostID string) error
}

// hostAdmissionReconciler refreshes the cached admission decisions for one
// Host from the durable authority view.
type hostAdmissionReconciler interface {
	ReconcileHost(ctx context.Context, hostID string) error
}

// advanceHostReadyAndAdmission marks an external enrollment ready and then
// refreshes that Host's local admission decisions. A Host that returns under
// the same enrollment generation after eviction revives its preserved grants
// in grant_authority, so the eviction denial must be cleared once readiness is
// re-established (mirroring Standalone re-enrollment). A superseded generation
// stays inactive and denied.
func advanceHostReadyAndAdmission(ctx context.Context, hostID string, advance hostReadyAdvancer, admission hostAdmissionReconciler) error {
	if advance == nil {
		return nil
	}
	if err := advance.HandleHostReady(ctx, hostID); err != nil {
		return err
	}
	if admission == nil {
		return nil
	}
	if err := admission.ReconcileHost(ctx, hostID); err != nil {
		return fmt.Errorf("host readiness: reconcile admission: %w", err)
	}
	return nil
}

// reconcileHostWithRetry retries transient admission reconcile failures during
// one-shot Host re-enrollment so non-expiring denies are not left stuck when
// storage returns a brief busy error.
func reconcileHostWithRetry(ctx context.Context, admission hostAdmissionReconciler, hostID string, attempts int, baseDelay time.Duration) error {
	if admission == nil {
		return nil
	}
	if attempts < 1 {
		attempts = 1
	}
	var err error
	for attempt := 0; attempt < attempts; attempt++ {
		if err = admission.ReconcileHost(ctx, hostID); err == nil {
			return nil
		}
		if attempt+1 >= attempts {
			break
		}
		delay := baseDelay << attempt
		if delay > 0 {
			timer := time.NewTimer(delay)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
		}
	}
	return err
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
