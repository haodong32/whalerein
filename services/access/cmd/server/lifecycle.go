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

	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

type serviceLifecycle struct {
	readiness                   *diagnostics.Readiness
	onDrain                     func()
	readyDelay, shutdownTimeout time.Duration
	metrics                     *http.Server
	metricsListener             net.Listener
	// admin is the loopback-only Standalone management listener. External mode
	// leaves both fields nil: no admin server is created and no /v1/standalone
	// route exists on any listener.
	admin         *http.Server
	adminListener net.Listener
	// workerCtx is the cancellable service context shared by background
	// workers and WebSocket readiness work. Production creates it before
	// BindHandlers and passes its cancel func here; tests that do not need a
	// shared context may leave both fields nil.
	workerCtx     context.Context
	cancelWorkers context.CancelFunc
}

const (
	// shutdownBudget is the total post-signal Access shutdown budget shared by
	// the readiness drain, HTTP server shutdown, worker cancellation and the
	// bounded worker wait. docs/deploy.md, deploy/compose/stack.yaml and the
	// deployment shutdown acceptance test rely on this contract.
	shutdownBudget = 10 * time.Second
	// shutdownReadyDelay lets health probes observe 503 before listeners close.
	shutdownReadyDelay = time.Second
)

// newServiceLifecycle returns the production shutdown policy. Tests may inject
// shorter timeouts directly into serviceLifecycle.
func newServiceLifecycle(readiness *diagnostics.Readiness) serviceLifecycle {
	return serviceLifecycle{
		readiness:       readiness,
		readyDelay:      shutdownReadyDelay,
		shutdownTimeout: shutdownBudget,
	}
}

// bindServiceHandlers creates the shared service context and binds the relay
// handlers to it. Keeping both steps together makes the WS readiness context
// and the worker cancellation context the same cancellable value on every
// startup path.
func bindServiceHandlers(ctx context.Context, wsServer *ws.Server, handlers ws.Handlers) (context.Context, context.CancelFunc, error) {
	serviceCtx, cancelService := context.WithCancel(context.WithoutCancel(ctx))
	if err := wsServer.BindHandlers(serviceCtx, handlers); err != nil {
		cancelService()
		return nil, nil, err
	}
	return serviceCtx, cancelService, nil
}

// runServices owns server and worker shutdown after resources are initialized.
func runServices(ctx context.Context, publicServer *http.Server, publicListener net.Listener,
	runRelay, runForwarder, runNotices, runTransport func(context.Context) error, cleanup func(context.Context), logger *slog.Logger, lifecycle serviceLifecycle) error {
	runCtx, cancel := lifecycle.workerCtx, lifecycle.cancelWorkers
	if runCtx == nil {
		runCtx, cancel = context.WithCancel(context.WithoutCancel(ctx))
	} else if cancel == nil {
		runCtx, cancel = context.WithCancel(runCtx)
	}
	defer cancel()

	errCh := make(chan error, 3)
	go serve(publicServer, publicListener, "public", errCh)
	if lifecycle.metrics != nil {
		go serve(lifecycle.metrics, lifecycle.metricsListener, "metrics", errCh)
	}
	if lifecycle.admin != nil {
		go serve(lifecycle.admin, lifecycle.adminListener, "admin", errCh)
	}
	logger.Info("access listening", "public", publicListener.Addr().String())
	if lifecycle.admin != nil {
		logger.Info("access admin listening", "admin", lifecycle.adminListener.Addr().String())
	}

	var workers sync.WaitGroup
	workers.Go(func() {
		if err := runRelay(runCtx); err != nil {
			logger.Warn("relay loop stopped", "error", err.Error())
		}
	})
	workers.Go(func() {
		if err := runForwarder(runCtx); err != nil {
			logger.Warn("forward loop stopped", "error", err.Error())
		}
	})
	workers.Go(func() {
		if err := runNotices(runCtx); err != nil {
			logger.Warn("notice loop stopped", "error", err.Error())
		}
	})
	if runTransport != nil {
		workers.Go(func() {
			if err := runTransport(runCtx); err != nil {
				logger.Warn("transport loop stopped", "error", err.Error())
			}
		})
	}
	workers.Go(func() { cleanup(runCtx) })

	var runErr error
	select {
	case <-ctx.Done():
	case runErr = <-errCh:
	}
	if lifecycle.readiness != nil {
		lifecycle.readiness.BeginDrain()
	}
	if lifecycle.onDrain != nil {
		lifecycle.onDrain()
	}
	timeout := lifecycle.shutdownTimeout
	if timeout <= 0 {
		timeout = shutdownBudget
	}
	shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), timeout)
	defer shutdownCancel()
	var shutdownErr error
	if runErr == nil {
		// Health probes can observe 503 before the listener closes. The drain
		// delay shares the shutdown budget with HTTP abort and workers.
		if err := waitForReadyDelay(shutdownCtx, lifecycle.readyDelay); err != nil {
			shutdownErr = errors.Join(shutdownErr, fmt.Errorf("readiness drain: %w", err))
		}
	}

	if publicErr := publicServer.Shutdown(shutdownCtx); publicErr != nil {
		_ = publicServer.Close()
		shutdownErr = errors.Join(shutdownErr, publicErr)
	}
	if lifecycle.metrics != nil {
		metricsErr := lifecycle.metrics.Shutdown(shutdownCtx)
		if metricsErr != nil {
			_ = lifecycle.metrics.Close()
		}
		shutdownErr = errors.Join(shutdownErr, metricsErr)
	}
	if lifecycle.admin != nil {
		adminErr := lifecycle.admin.Shutdown(shutdownCtx)
		if adminErr != nil {
			_ = lifecycle.admin.Close()
		}
		shutdownErr = errors.Join(shutdownErr, adminErr)
	}

	cancel()
	shutdownErr = errors.Join(shutdownErr, waitForWorkers(shutdownCtx, &workers))
	if runErr != nil {
		return errors.Join(runErr, shutdownErr)
	}
	if shutdownErr != nil {
		return fmt.Errorf("shutdown: %w", shutdownErr)
	}
	logger.Info("access stopped")
	return nil
}

// waitForReadyDelay waits for the pre-listener-close probe window without
// sleeping past the shutdown budget.
func waitForReadyDelay(ctx context.Context, delay time.Duration) error {
	if delay <= 0 {
		return nil
	}
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// waitForWorkers waits for the worker group only until the remaining shutdown
// budget expires. A worker that ignores cancellation cannot hold the process
// past the budget; runServices reports the timeout to its caller.
func waitForWorkers(ctx context.Context, workers *sync.WaitGroup) error {
	done := make(chan struct{})
	go func() {
		workers.Wait()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		select {
		case <-done:
			return nil
		default:
		}
		return fmt.Errorf("workers did not stop within the shutdown budget: %w", ctx.Err())
	}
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

// usageInterval is how often the transport's cumulative connection counters
// are handed to the meter. It is short enough to account a connection that
// closes between ticks and long enough to keep the run loop idle.
const usageInterval = 5 * time.Second

// runUsageCollection drains cumulative WebSocket byte counters into the usage
// meter. Counters are per connection reference, so a repeated drain is
// idempotent and a reconnect starts a new reference. interval <= 0 selects the
// production cadence; tests inject a shorter one.
func runUsageCollection(ctx context.Context, server *ws.Server, usage *meter.Meter, interval time.Duration) error {
	if interval <= 0 {
		interval = usageInterval
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
			samples := server.DrainUsage()
			if len(samples) == 0 {
				continue
			}
			batch := make([]meter.Sample, 0, len(samples))
			for _, sample := range samples {
				batch = append(batch, meter.Sample{
					Kind: sample.Kind, HostID: sample.HostID, DeviceID: sample.DeviceID,
					Epoch: sample.Epoch, InBytes: sample.InBytes, OutBytes: sample.OutBytes,
					ConnSeq: sample.ConnSeq, Reference: sample.Reference, Closed: sample.Closed,
				})
			}
			usage.Observe(batch)
		}
	}
}
