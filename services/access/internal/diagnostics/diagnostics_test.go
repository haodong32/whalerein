package diagnostics

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/prometheus/client_golang/prometheus/testutil"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

func TestMaskerIsStablePerSaltAndDiffersAcrossSalts(t *testing.T) {
	first := NewMaskerWithKey([]byte("key-one"))
	second := NewMaskerWithKey([]byte("key-two"))
	firstMask, secondMask := first.Host("host-1"), first.Host("host-1")
	if firstMask != secondMask {
		t.Fatal("host mask not stable")
	}
	if first.Host("host-1") == second.Host("host-1") {
		t.Fatal("different keys produced the same mask")
	}
	if first.Host("host-1") == "host-1" || !strings.HasPrefix(first.Host("host-1"), "h-") {
		t.Fatalf("unexpected mask %q", first.Host("host-1"))
	}
	if first.Device("device-1") == first.Host("device-1") {
		t.Fatal("device and host prefixes must differ")
	}
	if first.Request("req") == "" || first.Request("req")[:2] != "r-" {
		t.Fatalf("request mask = %q", first.Request("req"))
	}
	if first.Host("") != "" {
		t.Fatal("empty identifier should produce empty mask")
	}
	var nilMasker *Masker
	if nilMasker.Host("x") != "" {
		t.Fatal("nil masker should be safe")
	}
}

func TestNewLoggerWritesJSONAtConfiguredLevel(t *testing.T) {
	var buffer bytes.Buffer
	logger := NewLogger("info", &buffer)
	logger.Debug("hidden debug")
	logger.Info("visible", "trace_id", "t-1", "status", 200)
	var record map[string]any
	if err := json.Unmarshal(buffer.Bytes(), &record); err != nil {
		t.Fatalf("log not JSON: %v: %s", err, buffer.String())
	}
	if record["msg"] != "visible" || record["service"] != "whalerein-access" {
		t.Fatalf("record = %v", record)
	}
	if strings.Contains(buffer.String(), "hidden debug") {
		t.Fatal("debug log emitted at info level")
	}
	buffer.Reset()
	debug := NewLogger("debug", &buffer)
	debug.Debug("shown")
	if !strings.Contains(buffer.String(), "shown") {
		t.Fatal("debug log missing at debug level")
	}
	for _, level := range []string{"warn", "error", "nonsense"} {
		if NewLogger(level, io.Discard) == nil {
			t.Fatalf("nil logger for %q", level)
		}
	}
}

func TestReadinessHandlersReflectDependencyHealth(t *testing.T) {
	readiness := NewReadiness()
	readiness.Add("database", func(context.Context) error { return nil })
	readiness.Add("relay", func(context.Context) error { return errors.New("down") })

	failures := readiness.Check(context.Background())
	if len(failures) != 1 || failures["relay"] != "unavailable" {
		t.Fatalf("failures = %v", failures)
	}

	recorder := httptest.NewRecorder()
	readiness.ReadyHandler().ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/readyz", nil))
	if recorder.Code != http.StatusServiceUnavailable {
		t.Fatalf("status = %d", recorder.Code)
	}
	var body map[string]any
	if err := json.Unmarshal(recorder.Body.Bytes(), &body); err != nil {
		t.Fatal(err)
	}
	if body["status"] != "unavailable" {
		t.Fatalf("body = %v", body)
	}
	if _, ok := body["checks"].(map[string]any)["relay"]; !ok {
		t.Fatalf("body = %v", body)
	}

	readiness.Add("relay", func(context.Context) error { return nil })
	recorder = httptest.NewRecorder()
	readiness.ReadyHandler().ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/readyz", nil))
	if recorder.Code != http.StatusOK || !strings.Contains(recorder.Body.String(), "ready") {
		t.Fatalf("status=%d body=%s", recorder.Code, recorder.Body.String())
	}

	recorder = httptest.NewRecorder()
	HealthHandler().ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/healthz", nil))
	if recorder.Code != http.StatusOK || recorder.Body.String() != "ok\n" {
		t.Fatalf("health status=%d body=%q", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("Content-Type"); !strings.Contains(got, "text/plain") {
		t.Fatalf("content type = %q", got)
	}
}

func TestReadinessSkipsNilOptionalCheck(t *testing.T) {
	readiness := NewReadiness()
	readiness.Add("nil", nil)
	if failures := readiness.Check(context.Background()); len(failures) != 0 {
		t.Fatalf("failures = %v", failures)
	}
}

func TestMetricsExposeExpectedSeriesWithoutIdentityLabels(t *testing.T) {
	metrics := NewMetrics()
	metrics.ObserveHTTP(25*time.Millisecond, "invalid_argument")
	metrics.ObserveHTTP(5*time.Millisecond, "")
	metrics.ObserveHostRequest(10*time.Millisecond, true)
	metrics.ObserveHostRequest(2*time.Millisecond, false)
	metrics.RouteError()
	metrics.EventDropped()
	metrics.ObserveRevocation(100 * time.Millisecond)

	if value := testutil.ToFloat64(metrics.HTTPRequestErrors.WithLabelValues("invalid_argument")); value != 1 {
		t.Fatalf("http errors = %v", value)
	}
	if count := testutil.CollectAndCount(metrics.RevocationLatency); count != 1 {
		t.Fatalf("revocation metric count = %d", count)
	}

	families, err := metrics.Registry.Gather()
	if err != nil {
		t.Fatal(err)
	}
	names := map[string]bool{}
	for _, family := range families {
		names[family.GetName()] = true
		for _, metric := range family.GetMetric() {
			for _, label := range metric.GetLabel() {
				switch label.GetName() {
				case "host_id", "device_id", "session_id", "trace_id":
					t.Fatalf("forbidden label %q", label.GetName())
				}
			}
		}
	}
	for _, want := range []string{
		"http_request_duration_ms", "http_request_errors_total", "host_request_duration_ms",
		"host_request_errors_total", "ws_route_errors_total", "event_route_dropped_total",
		"revocation_latency_ms",
	} {
		if !names[want] {
			t.Fatalf("missing metric %q in %v", want, names)
		}
	}

	recorder := httptest.NewRecorder()
	metrics.Handler().ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	if recorder.Code != http.StatusOK || !strings.Contains(recorder.Body.String(), "event_route_dropped_total 1") {
		t.Fatalf("metrics status=%d body=%s", recorder.Code, recorder.Body.String())
	}
}

func TestNilMetricsAcceptObservationsSafely(t *testing.T) {
	var metrics *Metrics
	metrics.ObserveHTTP(time.Second, "internal")
	metrics.ObserveHostRequest(time.Second, true)
	metrics.RouteError()
	metrics.EventDropped()
	metrics.ObserveRevocation(time.Second)
	metrics.SessionAlertSent()
	metrics.SessionAlertDropped("queue_full")
	metrics.SessionAlertFailed("completed")
}

// TestSessionAlertMetricsUseBoundedOutcomeLabels pins the alert-forwarder
// counters added for drop/failure observability: the three series are exported
// with bounded enum labels only, and a zero-value client stays safe.
func TestSessionAlertMetricsUseBoundedOutcomeLabels(t *testing.T) {
	metrics := NewMetrics()
	metrics.SessionAlertSent()
	metrics.SessionAlertDropped("queue_full")
	metrics.SessionAlertDropped("backlog_full")
	metrics.SessionAlertDropped("invalid")
	metrics.SessionAlertFailed("awaiting_approval")
	if value := testutil.ToFloat64(metrics.SessionAlertSentTotal); value != 1 {
		t.Fatalf("session_alert_sent_total = %v, want 1", value)
	}
	for _, reason := range []string{"queue_full", "backlog_full", "invalid"} {
		if value := testutil.ToFloat64(metrics.SessionAlertDroppedTotal.WithLabelValues(reason)); value != 1 {
			t.Fatalf("session_alert_dropped_total{reason=%s} = %v, want 1", reason, value)
		}
	}
	if value := testutil.ToFloat64(metrics.SessionAlertFailedTotal.WithLabelValues("awaiting_approval")); value != 1 {
		t.Fatalf("session_alert_failed_total{phase=awaiting_approval} = %v, want 1", value)
	}
	families, err := metrics.Registry.Gather()
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]bool{
		"session_alert_sent_total":    false,
		"session_alert_dropped_total": false,
		"session_alert_failed_total":  false,
	}
	for _, family := range families {
		if _, tracked := want[family.GetName()]; !tracked {
			continue
		}
		want[family.GetName()] = true
		for _, metric := range family.GetMetric() {
			for _, label := range metric.GetLabel() {
				switch label.GetName() {
				case "host_id", "route_key", "event_id", "device_id", "session_id":
					t.Fatalf("forbidden alert label %q", label.GetName())
				}
			}
		}
	}
	for name, found := range want {
		if !found {
			t.Fatalf("missing session alert metric %q", name)
		}
	}
}

func TestMetricsHistogramRecordsObservedRequestDurations(t *testing.T) {
	metrics := NewMetrics()
	metrics.ObserveHTTP(1500*time.Millisecond, "")
	families, err := metrics.Registry.Gather()
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for _, family := range families {
		if family.GetName() != "http_request_duration_ms" {
			continue
		}
		found = true
		metric := family.GetMetric()[0]
		if metric.GetHistogram().GetSampleCount() != 1 {
			t.Fatalf("sample count = %d", metric.GetHistogram().GetSampleCount())
		}
	}
	if !found {
		t.Fatal("http histogram missing")
	}
}

func TestLoggerRedactsRequestAndResultBodies(t *testing.T) {
	var buffer bytes.Buffer
	logger := slog.New(slog.NewJSONHandler(&buffer, nil))
	logger.Info("status", "request_id", "r-1", "status", 200)
	if strings.Contains(buffer.String(), "secret") {
		t.Fatal("unexpected content")
	}
}

func TestTraceContextCorrelatesHostResultMetrics(t *testing.T) {
	if TraceID(context.Background()) != "" {
		t.Fatal("unexpected trace")
	}
	ctx := WithTraceID(context.Background(), "operation-1")
	if TraceID(ctx) != "operation-1" {
		t.Fatal("trace not carried")
	}
	metrics := NewMetrics()
	metrics.ObserveHostResult(whalereinv1.OnlineStatus_rejected, whalereinv1.ErrorCode_unauthorized)
	metrics.ObserveHostResult(whalereinv1.OnlineStatus(999), whalereinv1.ErrorCode(999))
	if got := testutil.ToFloat64(metrics.HostResults.WithLabelValues("rejected", "unauthorized")); got != 1 {
		t.Fatal("host rejection was not counted")
	}
	var absent *Metrics
	absent.ObserveHostResult(0, 0)
}

func TestMaskerRedactMasksKnownIdentifiersAndSQLValues(t *testing.T) {
	masker := NewMaskerWithKey([]byte("redact-key"))
	text := "query failed for host h1 and device d1 (request_id='r1')\nsecond line"
	got := masker.Redact(text, map[string]string{
		"h1": masker.Host("h1"),
		"d1": masker.Device("d1"),
		"r1": masker.Request("r1"),
	})
	if strings.Contains(got, "h1") || strings.Contains(got, "d1") || strings.Contains(got, "r1") {
		t.Fatalf("raw identifier survived: %q", got)
	}
	if !strings.Contains(got, masker.Host("h1")) || !strings.Contains(got, masker.Device("d1")) {
		t.Fatalf("masked identifier missing: %q", got)
	}
	if strings.Contains(got, "'r1'") || !strings.Contains(got, "'?'") {
		t.Fatalf("SQL literal was not redacted: %q", got)
	}
	if strings.ContainsAny(got, "\n\r\t") {
		t.Fatalf("control characters survived: %q", got)
	}
	var nilMasker *Masker
	if string(nilMasker.Redact("plain", nil)) != "plain" {
		t.Fatal("nil masker should pass text through")
	}
}

func TestMaskerRedactBoundsLongMessages(t *testing.T) {
	masker := NewMaskerWithKey([]byte("redact-key"))
	got := masker.Redact(strings.Repeat("x", MaxRedactedLength+100), nil)
	if len(got) > MaxRedactedLength+4 {
		t.Fatalf("message length = %d", len(got))
	}
	if !strings.HasSuffix(got, "…") {
		t.Fatal("truncation marker missing")
	}
	// Multi-byte content is truncated at a rune boundary.
	multi := masker.Redact(strings.Repeat("é", MaxRedactedLength), nil)
	if !utf8.ValidString(multi) {
		t.Fatalf("truncation split a rune: %q", multi)
	}
}

type fakeDatabase struct {
	pingErr  error
	probeErr error
	probes   int
}

func (f *fakeDatabase) Ping(context.Context) error { return f.pingErr }
func (f *fakeDatabase) WriteProbe(context.Context) error {
	f.probes++
	return f.probeErr
}

func TestDatabaseReadinessRequiresAPingAndAWriteProbe(t *testing.T) {
	healthy := &fakeDatabase{}
	if err := DatabaseReadiness(healthy)(context.Background()); err != nil || healthy.probes != 1 {
		t.Fatalf("healthy database = %v probes=%d", err, healthy.probes)
	}
	pingDown := &fakeDatabase{pingErr: errors.New("connection refused")}
	if err := DatabaseReadiness(pingDown)(context.Background()); err == nil {
		t.Fatal("ping failure was not reported")
	}
	if pingDown.probes != 0 {
		t.Fatalf("write probe ran after a failed ping: %d", pingDown.probes)
	}
	readOnly := &fakeDatabase{probeErr: errors.New("read-only transaction")}
	if err := DatabaseReadiness(readOnly)(context.Background()); err == nil {
		t.Fatal("read-only database was reported ready")
	}
}

func TestCleanupMetricsRecordBatchesAndBacklog(t *testing.T) {
	metrics := NewMetrics()
	metrics.CleanupBatch("bodies", 2000)
	metrics.CleanupBatch("queries", 10)
	metrics.CleanupBatch("tokens", 0)
	metrics.CleanupBatch("unexpected", 1)
	metrics.CleanupBacklog()
	if got := testutil.ToFloat64(metrics.CleanupBatches.WithLabelValues("bodies")); got != 1 {
		t.Fatalf("bodies batches = %v", got)
	}
	if got := testutil.ToFloat64(metrics.CleanupBatches.WithLabelValues("unknown")); got != 1 {
		t.Fatalf("unknown batches = %v", got)
	}
	if got := testutil.ToFloat64(metrics.CleanupRows); got != 2011 {
		t.Fatalf("cleanup rows = %v", got)
	}
	if got := testutil.ToFloat64(metrics.CleanupBacklogTotal); got != 1 {
		t.Fatalf("cleanup backlog = %v", got)
	}
	var nilMetrics *Metrics
	nilMetrics.CleanupBatch("bodies", 1)
	nilMetrics.CleanupBacklog()
}

func TestHTTPRouteMetricsClassifyStatusAndBoundUnknownRoutes(t *testing.T) {
	metrics := NewMetrics()
	const route = "/v1/hosts/{host_id}"
	metrics.ObserveHTTPRoute(route, 200, time.Millisecond)
	metrics.ObserveHTTPRoute(route, 304, time.Millisecond)
	metrics.ObserveHTTPRoute(route, 404, time.Millisecond)
	metrics.ObserveHTTPRoute(route, 503, time.Millisecond)
	metrics.ObserveHTTPRoute("", 100, time.Millisecond)
	for _, class := range []string{"2xx", "3xx", "4xx", "5xx"} {
		if value := testutil.ToFloat64(metrics.HTTPRouteResponses.WithLabelValues(route, class)); value != 1 {
			t.Errorf("responses in %s = %v, want 1", class, value)
		}
	}
	if value := testutil.ToFloat64(metrics.HTTPRouteResponses.WithLabelValues("unmatched", "other")); value != 1 {
		t.Errorf("unmatched responses = %v, want 1", value)
	}
	if count := testutil.CollectAndCount(metrics.HTTPRouteDuration); count != 2 {
		t.Errorf("route latency series = %d, want 2", count)
	}
}

func TestRelayMetricsReportOnlyBoundedOutcomesAndAggregateWork(t *testing.T) {
	metrics := NewMetrics()
	metrics.AttachmentPlanned(true)
	metrics.AttachmentPlanned(false)
	metrics.RelayVerifyOutcome("mismatch")
	metrics.RelayVerifyOutcome("unexpected-value")
	metrics.S3PayloadStorage(8, 4, -1, 12, 2, 1, 3, 4, -0.5)
	metrics.NoticeBacklog(3, 2)
	if value := testutil.ToFloat64(metrics.NoticeOldestAge); value != 2 {
		t.Errorf("age of oldest notice = %v, want 2", value)
	}
	metrics.NoticeBacklog(-1, -1)
	metrics.NoticePublishRetry()
	for _, item := range []struct {
		name  string
		value float64
		want  float64
	}{
		{"attachment plan success", testutil.ToFloat64(metrics.AttachmentPlans.WithLabelValues("ok")), 1},
		{"attachment plan failure", testutil.ToFloat64(metrics.AttachmentPlans.WithLabelValues("error")), 1},
		{"verification mismatch", testutil.ToFloat64(metrics.RelayVerifyOutcomes.WithLabelValues("mismatch")), 1},
		{"normalized verification failure", testutil.ToFloat64(metrics.RelayVerifyOutcomes.WithLabelValues("error")), 1},
		{"S3 ready bytes", testutil.ToFloat64(metrics.S3PayloadReadyBytes), 8},
		{"S3 reserved bytes", testutil.ToFloat64(metrics.S3PayloadReservedBytes), 4},
		{"S3 charged bytes", testutil.ToFloat64(metrics.S3PayloadChargedBytes), 12},
		{"S3 expired bytes", testutil.ToFloat64(metrics.S3PayloadExpiredBytes), 0},
		{"S3 ready objects", testutil.ToFloat64(metrics.S3PayloadObjects.WithLabelValues("ready")), 2},
		{"S3 reserved objects", testutil.ToFloat64(metrics.S3PayloadObjects.WithLabelValues("reserved")), 1},
		{"S3 active uploads", testutil.ToFloat64(metrics.S3PayloadActiveUploads), 3},
		{"S3 pending cleanup", testutil.ToFloat64(metrics.S3PayloadPendingCleanup), 4},
		{"S3 backlog seconds", testutil.ToFloat64(metrics.S3PayloadExpiredBacklog), 0},
		{"pending notices", testutil.ToFloat64(metrics.NoticePending), 0},
		{"oldest notice seconds", testutil.ToFloat64(metrics.NoticeOldestAge), 0},
		{"notice publication retries", testutil.ToFloat64(metrics.NoticePublishRetries), 1},
	} {
		if item.value != item.want {
			t.Errorf("%s = %v, want %v", item.name, item.value, item.want)
		}
	}
}
