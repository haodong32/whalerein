package main

import (
	"context"
	"errors"
	"log/slog"
	"net"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"
)

// TestProductionShutdownBudgetIsTenSeconds pins the deployment shutdown budget
// shared by docs/deploy.md, the Compose stop grace period and the acceptance
// test. A regression back to the old 120s budget fails here.
func TestProductionShutdownBudgetIsTenSeconds(t *testing.T) {
	if shutdownBudget != 10*time.Second {
		t.Fatalf("shutdownBudget = %s, want 10s", shutdownBudget)
	}
	lifecycle := newServiceLifecycle(nil)
	if lifecycle.shutdownTimeout != 10*time.Second {
		t.Fatalf("production shutdown timeout = %s, want 10s", lifecycle.shutdownTimeout)
	}
	if lifecycle.readyDelay != time.Second {
		t.Fatalf("production readiness drain = %s, want 1s", lifecycle.readyDelay)
	}
}

// TestRunServicesAbortsInFlightHTTPAtShutdownBudget proves an active HTTP
// request is aborted when the shutdown budget expires (Shutdown times out, then
// Close cancels the handler) rather than holding shutdown open for its own
// transfer timeout.
func TestRunServicesAbortsInFlightHTTPAtShutdownBudget(t *testing.T) {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	entered := make(chan struct{})
	aborted := make(chan struct{})
	server := &http.Server{Handler: http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		close(entered)
		<-r.Context().Done()
		close(aborted)
	})}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	idleWorker := func(ctx context.Context) error {
		<-ctx.Done()
		return nil
	}
	cleanup := func(ctx context.Context) { <-ctx.Done() }
	result := make(chan error, 1)
	startedAt := time.Now()
	go func() {
		result <- runServices(ctx, server, listener, idleWorker, idleWorker, idleWorker, nil, cleanup,
			slog.New(slog.NewTextHandler(&syncBuffer{}, nil)),
			serviceLifecycle{shutdownTimeout: 100 * time.Millisecond})
	}()
	clientDone := make(chan struct{})
	go func() {
		response, _ := http.Get("http://" + listener.Addr().String())
		if response != nil {
			_ = response.Body.Close()
		}
		close(clientDone)
	}()
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("in-flight request did not reach Access")
	}
	cancel()
	var runErr error
	select {
	case runErr = <-result:
	case <-time.After(2 * time.Second):
		t.Fatal("shutdown did not abort the in-flight request at budget expiry")
	}
	select {
	case <-aborted:
	case <-time.After(time.Second):
		t.Fatal("in-flight handler did not observe request context cancellation")
	}
	select {
	case <-clientDone:
	case <-time.After(time.Second):
		t.Fatal("client did not observe the aborted request")
	}
	if runErr == nil || !errors.Is(runErr, context.DeadlineExceeded) || !strings.Contains(runErr.Error(), "shutdown") {
		t.Fatalf("missing shutdown deadline error: %v", runErr)
	}
	if elapsed := time.Since(startedAt); elapsed >= 2*time.Second {
		t.Fatalf("in-flight request held shutdown for %s", elapsed)
	}
}

// TestProductionShutdownCompletesCleanlyWithinBudget proves a normal stop with
// the real production lifecycle policy drains readiness, stops workers and logs
// the clean stop record well inside the 10s budget.
func TestProductionShutdownCompletesCleanlyWithinBudget(t *testing.T) {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	started := make(chan struct{})
	var startOnce sync.Once
	worker := func(ctx context.Context) error {
		startOnce.Do(func() { close(started) })
		<-ctx.Done()
		return nil
	}
	cleanup := func(ctx context.Context) { <-ctx.Done() }
	logs := &syncBuffer{}
	result := make(chan error, 1)
	startedAt := time.Now()
	go func() {
		result <- runServices(ctx, &http.Server{}, listener, worker, worker, worker, nil, cleanup,
			slog.New(slog.NewTextHandler(logs, nil)), newServiceLifecycle(nil))
	}()
	select {
	case <-started:
	case <-time.After(2 * time.Second):
		t.Fatal("workers did not start")
	}
	cancel()
	select {
	case err := <-result:
		if err != nil {
			t.Fatalf("clean shutdown returned %v, logs=%s", err, logs.String())
		}
	case <-time.After(3 * time.Second):
		t.Fatal("clean shutdown did not finish within its budget")
	}
	if elapsed := time.Since(startedAt); elapsed >= shutdownBudget {
		t.Fatalf("clean shutdown took %s, budget is %s", elapsed, shutdownBudget)
	}
	if !strings.Contains(logs.String(), "access stopped") {
		t.Fatalf("clean shutdown did not log the stop record: %s", logs.String())
	}
}

// TestRunServicesBoundsWorkerWaitWithinShutdownBudget proves a worker that
// ignores cancellation cannot hold shutdown past the remaining budget; the
// service returns a clear deadline error instead of blocking indefinitely.
func TestRunServicesBoundsWorkerWaitWithinShutdownBudget(t *testing.T) {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	blocking := make(chan struct{})
	release := make(chan struct{})
	var releaseOnce sync.Once
	releaseWorkers := func() { releaseOnce.Do(func() { close(release) }) }
	t.Cleanup(releaseWorkers)
	var blockingOnce sync.Once
	stuckWorker := func(context.Context) error {
		blockingOnce.Do(func() { close(blocking) })
		<-release
		return nil
	}
	idleWorker := func(ctx context.Context) error {
		<-ctx.Done()
		return nil
	}
	cleanup := func(ctx context.Context) { <-ctx.Done() }
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	logs := &syncBuffer{}
	result := make(chan error, 1)
	startedAt := time.Now()
	go func() {
		result <- runServices(ctx, &http.Server{}, listener, stuckWorker, idleWorker, idleWorker, nil, cleanup,
			slog.New(slog.NewTextHandler(logs, nil)),
			serviceLifecycle{shutdownTimeout: 100 * time.Millisecond})
	}()
	select {
	case <-blocking:
	case <-time.After(2 * time.Second):
		t.Fatal("stuck worker did not start")
	}
	cancel()
	var runErr error
	select {
	case runErr = <-result:
	case <-time.After(2 * time.Second):
		t.Fatal("worker shutdown did not respect the injected shutdown budget")
	}
	releaseWorkers()
	if runErr == nil {
		t.Fatal("worker timeout returned a clean shutdown")
	}
	if !errors.Is(runErr, context.DeadlineExceeded) {
		t.Fatalf("worker timeout does not wrap context.DeadlineExceeded: %v", runErr)
	}
	if !strings.Contains(runErr.Error(), "workers did not stop within the shutdown budget") {
		t.Fatalf("worker timeout is not explicit: %v", runErr)
	}
	if elapsed := time.Since(startedAt); elapsed >= 2*time.Second {
		t.Fatalf("bounded worker wait took %s for a 100ms budget", elapsed)
	}
	if strings.Contains(logs.String(), "access stopped") {
		t.Fatalf("timed-out shutdown incorrectly logged a clean stop: %s", logs.String())
	}
}

// TestRunErrPathCancelsSharedServiceContext simulates the runErr shutdown path
// with a still-live outer context. The shared service context that owns
// WebSocket readiness work must be canceled before workers are awaited, or
// ShutdownRelay's HostReady wait would outlive the shutdown budget.
func TestRunErrPathCancelsSharedServiceContext(t *testing.T) {
	serviceCtx, cancelService := context.WithCancel(context.WithoutCancel(context.Background()))
	defer cancelService()
	readinessReleased := make(chan struct{})
	relayWorker := func(ctx context.Context) error {
		<-ctx.Done()
		// ShutdownRelay waits for HostReady readiness work parented to the
		// shared service context. Assert that context is canceled too.
		select {
		case <-serviceCtx.Done():
			close(readinessReleased)
		case <-time.After(time.Second):
			return errors.New("shared service context was not canceled")
		}
		return nil
	}
	idleWorker := func(ctx context.Context) error {
		<-ctx.Done()
		return nil
	}
	cleanup := func(ctx context.Context) { <-ctx.Done() }
	logs := &syncBuffer{}
	result := make(chan error, 1)
	go func() {
		result <- runServices(context.Background(), &http.Server{}, failedListener{},
			relayWorker, idleWorker, idleWorker, nil, cleanup,
			slog.New(slog.NewTextHandler(logs, nil)),
			serviceLifecycle{
				shutdownTimeout: time.Second,
				workerCtx:       serviceCtx,
				cancelWorkers:   cancelService,
			})
	}()
	var runErr error
	select {
	case runErr = <-result:
	case <-time.After(2 * time.Second):
		t.Fatal("runErr shutdown path blocked instead of canceling the shared service context")
	}
	select {
	case <-readinessReleased:
	default:
		t.Fatalf("runErr shutdown did not cancel the shared service context: %v", runErr)
	}
	if runErr == nil || !strings.Contains(runErr.Error(), "public server") {
		t.Fatalf("missing listener error: %v", runErr)
	}
	if strings.Contains(logs.String(), "access stopped") {
		t.Fatalf("failed shutdown incorrectly logged a clean stop: %s", logs.String())
	}
}
