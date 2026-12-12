// Package authority requests Central-signed App-session permits on the serving
// Access node, publishes them to Hosts, and exposes explicit delivery state. It
// never signs or extends authority locally.
package authority

import (
	"context"
	"errors"
	"log/slog"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// AuthorityIssuer asks Cloud to sign one App-session permit. Cloud remains the
// only signer; a refusal is definitive for this renewal attempt.
type AuthorityIssuer interface {
	Authority(context.Context, *whalereinv1.AuthorityRenewalRequest) (*whalereinv1.ScopedAuthority, error)
}

// ScopeSource lists live sessions eligible for a permit.
type ScopeSource interface {
	AuthorityScopes(context.Context, time.Time) ([]store.AuthorityScope, error)
}

// Publisher delivers one verified permit to the Host.
type Publisher interface {
	PublishAuthority(context.Context, string, *whalereinv1.ScopedAuthority) error
}

// RouteSource returns the current open route for a Host.
type RouteSource interface {
	Route(string) (*whalereinv1.HostRoute, bool)
}

// Worker renews permits for current sessions and records explicit
// pending/delivered/failed states in its publication pipeline. Renewal and
// delivery are separate observable steps; they are never one transaction.
type Worker struct {
	Scopes       ScopeSource
	Routes       RouteSource
	Control      AuthorityIssuer
	Publisher    Publisher
	Publications *Tracker
	NodeID       string
	Incarnation  string
	Environment  string
	Interval     time.Duration
	Now          func() time.Time
	Logger       *slog.Logger
}

// Renew requests one permit for every eligible session with a current route and
// records the outcome before moving on. A failed request or delivery stays
// visible and is never treated as authorization.
func (w *Worker) Renew(ctx context.Context) error {
	if w == nil || w.Scopes == nil || w.Control == nil {
		return nil
	}
	now := time.Now().UTC()
	if w.Now != nil {
		now = w.Now().UTC()
	}
	if w.Publications == nil {
		w.Publications = NewTracker()
	}
	scopes, err := w.Scopes.AuthorityScopes(ctx, now)
	if err != nil {
		return err
	}
	w.Publications.Retain(scopes)
	var errs []error
	for _, scope := range scopes {
		var route *whalereinv1.HostRoute
		ok := false
		if w.Routes != nil {
			route, ok = w.Routes.Route(scope.HostID)
		}
		if !ok || route.GetNodeId() != w.NodeID || route.GetIncarnation() != w.Incarnation {
			w.Publications.Failed(scope, "host route is not current", now)
			continue
		}
		w.Publications.Begin(scope, now)
		permit, err := w.Control.Authority(ctx, &whalereinv1.AuthorityRenewalRequest{
			HostId: scope.HostID, DeviceId: scope.DeviceID, SessionId: scope.SessionID,
			GrantGeneration: scope.GrantGeneration, RouteGeneration: route.GetGeneration(),
			NodeId: w.NodeID, Incarnation: w.Incarnation, Environment: w.Environment,
			SessionProofPublicKey: scope.ProofPublicKey,
		})
		if err != nil {
			w.Publications.Failed(scope, err.Error(), now)
			errs = append(errs, err)
			if w.Logger != nil {
				w.Logger.Warn("authority renewal failed", "code", "authority_unavailable")
			}
			continue
		}
		if w.Publisher == nil {
			err := errors.New("authority publisher is not configured")
			w.Publications.Failed(scope, err.Error(), now)
			errs = append(errs, err)
			if w.Logger != nil {
				w.Logger.Warn("authority delivery failed", "code", "authority_delivery_unavailable")
			}
			continue
		}
		if err := w.Publisher.PublishAuthority(ctx, scope.HostID, permit); err != nil {
			w.Publications.Failed(scope, err.Error(), now)
			errs = append(errs, err)
			if w.Logger != nil {
				w.Logger.Warn("authority delivery failed", "code", "authority_delivery_unavailable", "error", err.Error())
			}
			continue
		}
		w.Publications.Delivered(scope, permit.GetAuthorityId(), now)
	}
	return errors.Join(errs...)
}

// Run renews immediately and then on the configured interval until cancel.
func (w *Worker) Run(ctx context.Context) {
	if w == nil {
		return
	}
	if w.Publications == nil {
		w.Publications = NewTracker()
	}
	interval := w.Interval
	if interval <= 0 {
		interval = 20 * time.Second
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		_ = w.Renew(ctx)
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		case <-w.Publications.renewal:
		}
	}
}
