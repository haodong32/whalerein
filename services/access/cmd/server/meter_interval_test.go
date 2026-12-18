package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/control"
)

type staticUsageSequence struct{}

func (staticUsageSequence) UsageReportSequence(context.Context) (uint64, error) { return 0, nil }
func (staticUsageSequence) AdvanceUsageReportSequence(context.Context, uint64) error {
	return nil
}
func (staticUsageSequence) UsageReportIncarnation(context.Context) (string, error) {
	return "inc00001", nil
}
func (staticUsageSequence) RotateUsageReportIncarnation(context.Context) (string, error) {
	return "inc00001", nil
}

// TestUsageReporterUsesTheHeartbeatReportIntervalHint proves the Cloud
// heartbeat's reportIntervalMs reaches the meter reporter's cadence and that
// the reporter keeps the initial configured interval until a usable hint
// arrives. The near-quota hint is clamped to the usage meter's bounds.
func TestUsageReporterUsesTheHeartbeatReportIntervalHint(t *testing.T) {
	var mu sync.Mutex
	advertised := int64(0)
	cloud := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/heartbeat" {
			http.NotFound(w, r)
			return
		}
		mu.Lock()
		interval := advertised
		mu.Unlock()
		_ = json.NewEncoder(w).Encode(control.HeartbeatResponse{
			PlacementEligible: true, ReportIntervalMs: interval,
		})
	}))
	defer cloud.Close()

	client, err := control.New(control.Config{
		BaseURL: cloud.URL, Token: "node-credential", NodeID: "node-1",
	})
	if err != nil {
		t.Fatal(err)
	}
	cfg := config.Default()
	cfg.External.ControlURL = cloud.URL
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Meter.ReportInterval = config.Duration(10 * time.Minute)
	reporter, err := newUsageReporter(cfg, client, staticUsageSequence{})
	if err != nil {
		t.Fatal(err)
	}
	if got := reporter.ReportInterval(); got != 10*time.Minute {
		t.Fatalf("initial report interval = %s, want configured 10m", got)
	}
	set := func(ms int64) {
		t.Helper()
		mu.Lock()
		advertised = ms
		mu.Unlock()
		if _, err := client.Heartbeat(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	set(60_000)
	if got := reporter.ReportInterval(); got != time.Minute {
		t.Fatalf("heartbeat-hinted report interval = %s, want 1m", got)
	}
	set(10_000)
	if got := reporter.ReportInterval(); got != 10*time.Second {
		t.Fatalf("near-quota report interval = %s, want 10s", got)
	}
	set(1_000)
	if got := reporter.ReportInterval(); got != config.MinMeterReportInterval {
		t.Fatalf("meter-clamped report interval = %s, want %s", got, config.MinMeterReportInterval)
	}
}

func TestClampMeterReportInterval(t *testing.T) {
	cases := []struct {
		in   time.Duration
		want time.Duration
	}{
		{0, 0},
		{-time.Second, 0},
		{5 * time.Second, config.MinMeterReportInterval},
		{config.MinMeterReportInterval, config.MinMeterReportInterval},
		{time.Minute, time.Minute},
		{config.MaxMeterReportInterval, config.MaxMeterReportInterval},
		{2 * config.MaxMeterReportInterval, config.MaxMeterReportInterval},
	}
	for _, tc := range cases {
		if got := clampMeterReportInterval(tc.in); got != tc.want {
			t.Errorf("clampMeterReportInterval(%s) = %s, want %s", tc.in, got, tc.want)
		}
	}
}
