package diagnostics

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestBusinessMetricsExposeBrokerGaugesAndBoundedHTTPLabels(t *testing.T) {
	metrics := NewMetrics()
	metrics.ObserveBusinessHTTP(http.MethodGet, "", http.StatusOK, time.Second)
	metrics.RegisterBusinessMetrics("release-a", "canary", func() (int, int) { return 2, 7 })
	metrics.ObserveBusinessHTTP(http.MethodGet, "/readyz", http.StatusServiceUnavailable, 12*time.Millisecond)
	metrics.ObserveBusinessHTTP("arbitrary", "", http.StatusNotFound, time.Millisecond)
	recorder := httptest.NewRecorder()
	metrics.Handler().ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	for _, want := range []string{
		"whalerein_access_hosts_online 2",
		"whalerein_access_mqtt_connections_active 7",
		`whalerein_access_info{ring="canary",version="release-a"} 1`,
		`whalerein_access_http_requests_total{method="GET",route="/readyz",status="503"} 1`,
		`whalerein_access_http_requests_total{method="OTHER",route="unmatched",status="404"} 1`,
		"# TYPE whalerein_access_http_request_duration_seconds histogram",
		"whalerein_access_http_request_duration_seconds_count 2",
	} {
		if recorder.Code != http.StatusOK || !strings.Contains(recorder.Body.String(), want) {
			t.Errorf("expected scrape sample %q", want)
		}
	}
}

func TestDrainReadinessAvoidsDependencyProbe(t *testing.T) {
	readiness := NewReadiness()
	checked := false
	readiness.Add("dependency", func(ctx context.Context) error {
		checked = true
		return nil
	})
	readiness.BeginDrain()
	response := httptest.NewRecorder()
	readiness.ReadyHandler().ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/readyz", nil))
	if response.Code != http.StatusServiceUnavailable || checked {
		t.Fatalf("draining readiness got %d, checked=%v", response.Code, checked)
	}
}
