package main

import (
	"context"
	"log/slog"
	"math"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/prometheus/procfs"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

func TestMetricsAddressRequiresLoopbackOrContainerMetricsPort(t *testing.T) {
	for _, address := range []string{"", "127.0.0.1:9080", "[::1]:9080", "0.0.0.0:9080"} {
		if actual, err := metricsAddress(address); actual != address || err != nil {
			t.Fatalf("valid address %q rejected: %v", address, err)
		}
	}
	for _, address := range []string{"0.0.0.0:9081", ":9080", "localhost:9080", "127.0.0.1:0", "127.0.0.1"} {
		if _, err := metricsAddress(address); err == nil {
			t.Fatalf("invalid address %q accepted", address)
		}
	}
}

func TestMachineUsageUsesCounterDeltas(t *testing.T) {
	first := procfs.CPUStat{User: 100, Idle: 70, Iowait: 20}
	second := procfs.CPUStat{User: 105, Idle: 77, Iowait: 28, System: 5, Guest: 2}
	if got := cpuUsage(first, second); got != 40 {
		t.Fatalf("CPU usage = %v, want 40", got)
	}
	if got := cpuUsage(procfs.CPUStat{}, second); got != 0 {
		t.Fatalf("first CPU sample as delta = %v", got)
	}
	if got := cpuUsage(second, first); got != 0 {
		t.Fatalf("counter reset as usage = %v", got)
	}
	if got := percentUsed(300, 400); got != 25 {
		t.Fatalf("memory usage = %v, want 25", got)
	}
	if cpu, mem := (&machineLoad{}).sample(); cpu != 0 || mem != 0 {
		t.Fatalf("unsupported system returned cpu %v, memory %v", cpu, mem)
	}
}

func TestAccessDrainKeepsWorkersAndCallbacksForAnActiveRequest(t *testing.T) {
	newListener := func() net.Listener {
		t.Helper()
		listener, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = listener.Close() })
		return listener
	}
	public, callback := newListener(), newListener()
	readiness := diagnostics.NewReadiness()
	publicMux := http.NewServeMux()
	publicMux.Handle("GET /readyz", readiness.ReadyHandler())
	entered := make(chan struct{})
	finish := make(chan struct{})
	var finishOnce sync.Once
	defer finishOnce.Do(func() { close(finish) })
	publicMux.HandleFunc("PUT /upload", func(w http.ResponseWriter, r *http.Request) {
		close(entered)
		select {
		case <-finish:
			w.WriteHeader(http.StatusNoContent)
		case <-r.Context().Done():
		}
	})
	callbacks := &http.Server{Handler: diagnostics.HealthHandler()}
	metrics, metricsListener, err := openMetricsListener("127.0.0.1:0", diagnostics.NewMetrics().Handler())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = metricsListener.Close() })
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	workerStopped := make(chan struct{}, 4)
	worker := func(ctx context.Context) error {
		<-ctx.Done()
		workerStopped <- struct{}{}
		return nil
	}
	stopped := make(chan error, 1)
	go func() {
		stopped <- runServices(ctx, &http.Server{Handler: publicMux}, callbacks, public, callback,
			worker, worker, worker, worker, func(ctx context.Context) { <-ctx.Done() }, slog.Default(),
			serviceLifecycle{readiness: readiness, readyDelay: time.Second, shutdownTimeout: 2 * time.Second,
				metrics: metrics, metricsListener: metricsListener})
	}()
	client := &http.Client{Timeout: 3 * time.Second}
	publicURL := "http://" + public.Addr().String()
	completed := make(chan int, 1)
	upload, err := http.NewRequest(http.MethodPut, publicURL+"/upload", nil)
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		response, err := client.Do(upload)
		if err != nil {
			completed <- 0
			return
		}
		_ = response.Body.Close()
		completed <- response.StatusCode
	}()
	select {
	case <-entered:
	case <-time.After(time.Second):
		t.Fatal("public request did not reach Access")
	}
	cancel()
	deadline := time.Now().Add(time.Second)
	for {
		response, err := client.Get(publicURL + "/readyz")
		if err != nil {
			t.Fatal(err)
		}
		_ = response.Body.Close()
		if response.StatusCode == http.StatusServiceUnavailable {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("readiness did not flip before shutdown")
		}
		time.Sleep(10 * time.Millisecond)
	}
	response, err := client.Get("http://" + callback.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
	if response.StatusCode != http.StatusOK || len(workerStopped) != 0 {
		t.Fatalf("Access closed worker resources before finishing request: %d", response.StatusCode)
	}
	scrape, err := client.Get("http://" + metricsListener.Addr().String() + "/metrics")
	if err != nil {
		t.Fatal(err)
	}
	_ = scrape.Body.Close()
	if scrape.StatusCode != http.StatusOK {
		t.Fatalf("dedicated metrics listener status = %d", scrape.StatusCode)
	}
	finishOnce.Do(func() { close(finish) })
	if code := <-completed; code != http.StatusNoContent {
		t.Fatalf("active request status = %d", code)
	}
	if err := <-stopped; err != nil || len(workerStopped) != 4 {
		t.Fatalf("Access did not finish shutdown: err = %v, workers stopped = %d", err, len(workerStopped))
	}
}

func TestNodeSnapshotReportsSampledMachineAndBrokerLoad(t *testing.T) {
	directory := t.TempDir()
	write := func(name, value string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(directory, name), []byte(value), 0600); err != nil {
			t.Fatal(err)
		}
	}
	write("stat", "cpu  100 0 0 70 20 0 0 0 0 0\n")
	write("meminfo", "MemTotal: 400 kB\nMemAvailable: 300 kB\n")
	fs, err := procfs.NewFS(directory)
	if err != nil {
		t.Fatal(err)
	}
	load := &machineLoad{fs: fs, enabled: true}
	readiness := diagnostics.NewReadiness()
	snapshot := nodeSnapshot(readiness, func() (int, int) { return 4, 6 }, load, "release-a")
	ready, hosts, telemetry := snapshot(t.Context())
	if !ready || hosts != 4 || telemetry.Version != "release-a" || telemetry.MQTTConnections != 6 ||
		telemetry.CPUPercent != 0 || telemetry.MemPercent != 25 {
		t.Fatalf("first snapshot: ready=%v hosts=%d telemetry=%+v", ready, hosts, telemetry)
	}
	write("stat", "cpu  105 0 5 77 28 0 0 0 2 0\n")
	readiness.BeginDrain()
	ready, _, telemetry = snapshot(t.Context())
	if ready || math.Abs(telemetry.CPUPercent-40) > 1e-9 {
		t.Fatalf("draining snapshot: ready=%v telemetry=%+v", ready, telemetry)
	}
}

func TestMetricsListenerDisabledOrFailsWithOccupiedBind(t *testing.T) {
	if server, listener, err := openMetricsListener("", nil); server != nil || listener != nil || err != nil {
		t.Fatalf("unset metrics listener: server=%v listener=%v err=%v", server, listener, err)
	}
	occupied, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer occupied.Close()
	if _, _, err := openMetricsListener(occupied.Addr().String(), http.NotFoundHandler()); err == nil {
		t.Fatal("metrics listener accepted occupied address")
	}
}
