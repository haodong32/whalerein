package main

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/line"
)

type serviceLifecycle struct {
	readiness                   *diagnostics.Readiness
	readyDelay, shutdownTimeout time.Duration
	metrics                     *http.Server
	metricsListener             net.Listener
}

// runServices owns server and worker shutdown after resources are initialized.
func runServices(ctx context.Context, publicServer, internalServer *http.Server, publicListener, internalListener net.Listener,
	runBroker, runForwarder, runNotices, runLineWorker func(context.Context) error, cleanup func(context.Context), logger *slog.Logger, lifecycle serviceLifecycle) error {
	runCtx, cancel := context.WithCancel(context.WithoutCancel(ctx))
	defer cancel()

	// Start the HTTP listeners before the MQTT loop: the broker plugin posts
	// CONNECT validation to the internal listener while Access establishes its
	// own broker connection, so the endpoint must already be serving.
	errCh := make(chan error, 3)
	go serve(publicServer, publicListener, "public", errCh)
	go serve(internalServer, internalListener, "internal", errCh)
	if lifecycle.metrics != nil {
		go serve(lifecycle.metrics, lifecycle.metricsListener, "metrics", errCh)
	}
	logger.Info("access listening",
		"public", publicListener.Addr().String(),
		"internal", internalListener.Addr().String())

	var workers sync.WaitGroup
	workers.Add(4)
	go func() {
		defer workers.Done()
		if err := runBroker(runCtx); err != nil {
			logger.Warn("broker loop stopped", "error", err.Error())
		}
	}()
	go func() {
		defer workers.Done()
		if err := runForwarder(runCtx); err != nil {
			logger.Warn("forward loop stopped", "error", err.Error())
		}
	}()
	go func() {
		defer workers.Done()
		if err := runNotices(runCtx); err != nil {
			logger.Warn("notice loop stopped", "error", err.Error())
		}
	}()
	go func() {
		defer workers.Done()
		if err := runLineWorker(runCtx); err != nil {
			logger.Warn("line loop stopped", "error", err.Error())
		}
	}()
	workers.Go(func() { cleanup(runCtx) })

	var runErr error
	select {
	case <-ctx.Done():
	case runErr = <-errCh:
	}
	if lifecycle.readiness != nil {
		lifecycle.readiness.BeginDrain()
	}
	if runErr == nil {
		// Health probes can observe 503 before the listener closes.
		time.Sleep(lifecycle.readyDelay)
	}

	shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), lifecycle.shutdownTimeout)
	defer shutdownCancel()
	// Keep broker callbacks and workers available to requests draining on
	// the public listener. Close internal listeners after the drain.
	shutdownErr := publicServer.Shutdown(shutdownCtx)
	if shutdownErr != nil {
		_ = publicServer.Close()
	}
	shutdownErr = errors.Join(shutdownErr, internalServer.Shutdown(shutdownCtx))
	if lifecycle.metrics != nil {
		shutdownErr = errors.Join(shutdownErr, lifecycle.metrics.Shutdown(shutdownCtx))
	}
	if shutdownErr != nil {
		_ = internalServer.Close()
		if lifecycle.metrics != nil {
			_ = lifecycle.metrics.Close()
		}
	}

	cancel()
	workers.Wait()
	if runErr != nil {
		return runErr
	}
	if shutdownErr != nil {
		return fmt.Errorf("shutdown: %w", shutdownErr)
	}
	logger.Info("access stopped")
	return nil
}

func serve(server *http.Server, listener net.Listener, name string, errCh chan<- error) {
	if err := server.Serve(listener); err != nil && !errors.Is(err, http.ErrServerClosed) {
		select {
		case errCh <- fmt.Errorf("%s server: %w", name, err):
		default:
		}
	}
}

func runExpirySweep(ctx context.Context, interval time.Duration, sweeps ...func()) {
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for ctx.Err() == nil {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			for _, sweep := range sweeps {
				sweep()
			}
		}
	}
}

// runLine keeps the broker policy validity window fresh and periodically
// reconciles durable policy. A failed pass keeps the previous policy and the
// broker fails closed when the validity window elapses.
func runLine(ctx context.Context, manager *line.Manager, cfg config.Config, logger *slog.Logger) error {
	heartbeat := time.NewTicker(cfg.Line.HeartbeatInterval.D())
	defer heartbeat.Stop()
	reconcile := time.NewTicker(cfg.Line.ReconcileInterval.D())
	defer reconcile.Stop()
	failures := 0
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-heartbeat.C:
			if err := manager.Heartbeat(ctx); err != nil {
				failures++
				if failures == 1 || failures%20 == 0 {
					logger.Warn("line policy heartbeat failed", "failures", failures, "error", err.Error())
				}
			} else {
				failures = 0
			}
		case <-reconcile.C:
			if err := manager.Reconcile(ctx); err != nil {
				logger.Warn("line policy reconcile failed", "error", err.Error())
			}
		}
	}
}
