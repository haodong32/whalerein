package main

import (
	"context"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/whalerein/whalerein/services/access/internal/alerts"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

func TestNewSessionAlertForwarderRequiresCloudControl(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	client, err := newSessionAlertForwarder(config.Config{}, false, logger, nil)
	if err != nil || client != nil {
		t.Fatalf("disabled forwarder = %v, %v", client, err)
	}

	cfg := config.Config{}
	cfg.External.ControlURL = "https://central.example"
	cfg.External.NodeToken = "node-token"
	client, err = newSessionAlertForwarder(cfg, true, logger, nil)
	if err != nil || client == nil {
		t.Fatalf("forwarder = %v, %v", client, err)
	}

	cfg.External.ControlURL = "not-a-url"
	if _, err := newSessionAlertForwarder(cfg, true, logger, nil); err == nil {
		t.Fatal("invalid control URL accepted")
	}
}

// TestNewSessionAlertForwarderWiresCounters proves the production forwarder is
// built with the Access Metrics sink: an attention signal whose bounded retry
// is exhausted by a failing Cloud increments the exported failure counter.
func TestNewSessionAlertForwarderWiresCounters(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		requests.Add(1)
		writer.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer server.Close()
	cfg := config.Config{}
	cfg.External.ControlURL = server.URL
	cfg.External.NodeToken = "node-token"
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	metrics := diagnostics.NewMetrics()
	client, err := newSessionAlertForwarder(cfg, true, logger, metrics)
	if err != nil || client == nil {
		t.Fatalf("forwarder = %v, %v", client, err)
	}
	signal := alerts.Signal{
		HostID:          "host-1",
		RouteKey:        strings.Repeat("a", 32),
		EventID:         strings.Repeat("b", 32),
		Phase:           alerts.PhaseAwaitingApproval,
		PendingCount:    1,
		TimestampUnixMs: 1_798_000_000_000,
		RelayVersion:    alerts.RelayVersion,
	}
	if !client.Enqueue(signal) {
		t.Fatal("signal rejected by the wired forwarder")
	}
	if !client.RunOnce(context.Background()) {
		t.Fatal("forwarder delivered nothing")
	}
	if requests.Load() != 2 {
		t.Fatalf("requests = %d, want 2", requests.Load())
	}
	if got := testutil.ToFloat64(metrics.SessionAlertFailedTotal.WithLabelValues(alerts.PhaseAwaitingApproval)); got != 1 {
		t.Fatalf("session_alert_failed_total = %v, want 1", got)
	}
	if got := testutil.ToFloat64(metrics.SessionAlertSentTotal); got != 0 {
		t.Fatalf("session_alert_sent_total = %v, want 0", got)
	}
}
