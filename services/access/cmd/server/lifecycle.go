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
}

// runServices owns server and worker shutdown after resources are initialized.
func runServices(ctx context.Context, publicServer, internalServer *http.Server, publicListener, internalListener net.Listener,
	runRelay, runForwarder, runNotices, runTransport func(context.Context) error, cleanup func(context.Context), logger *slog.Logger, lifecycle serviceLifecycle) error {
	runCtx, cancel := context.WithCancel(context.WithoutCancel(ctx))
	defer cancel()

	// Start the HTTP listeners before the transport session: callbacks and
	// probes need the internal endpoint to be serving before traffic starts.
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
		if err := runRelay(runCtx); err != nil {
			logger.Warn("relay loop stopped", "error", err.Error())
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
		if err := runTransport(runCtx); err != nil {
			logger.Warn("transport loop stopped", "error", err.Error())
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
	if lifecycle.onDrain != nil {
		lifecycle.onDrain()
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

// usageInterval is how often the transport's cumulative connection counters
// are handed to the meter. It is short enough to account a connection that
// closes between ticks and long enough to keep the run loop idle.
const usageInterval = 5 * time.Second

// runUsageCollection drains cumulative WebSocket byte counters into the usage
// meter. Counters are per connection reference, so a repeated drain is
// idempotent and a reconnect starts a new reference.
func runUsageCollection(ctx context.Context, server *ws.Server, usage *meter.Meter) error {
	ticker := time.NewTicker(usageInterval)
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
					ConnSeq: sample.ConnSeq, Reference: sample.Reference,
				})
			}
			usage.Observe(batch)
		}
	}
}

// idleWorker blocks until the process stops, for a deployment with no usage
// meter to drive.
func idleWorker(ctx context.Context) error {
	<-ctx.Done()
	return nil
}
