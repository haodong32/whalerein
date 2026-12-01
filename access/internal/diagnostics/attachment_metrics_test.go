package diagnostics

import (
	"testing"

	"github.com/prometheus/client_golang/prometheus/testutil"
)

// Attachment metrics keep every label bounded and expose the exact requested
// series names. Unknown modes and verification results collapse to the
// documented fallback instead of creating new series.
func TestAttachmentMetricsTrackBoundedOutcomes(t *testing.T) {
	metrics := NewMetrics()
	metrics.AttachmentReserved("access-http", true)
	metrics.AttachmentReserved("s3", false)
	metrics.AttachmentReserved("access-http", false)
	metrics.AttachmentReserved("not-a-mode", true)
	metrics.AttachmentReady(4)
	metrics.AttachmentReady(0)
	metrics.AttachmentReady(-1)
	metrics.AttachmentFetched(true)
	metrics.AttachmentFetched(false)
	metrics.AttachmentVerified("found")
	metrics.AttachmentVerified("missing")
	metrics.AttachmentVerified("not-a-result")

	for label, want := range map[string]float64{
		"access-http/ok":    2, // unknown modes collapse here
		"s3/error":          1,
		"access-http/error": 1,
	} {
		mode, result := splitLabel(t, label)
		if got := testutil.ToFloat64(metrics.AttachmentReservations.WithLabelValues(mode, result)); got != want {
			t.Fatalf("reservations %s = %v, want %v", label, got, want)
		}
	}
	if got := testutil.ToFloat64(metrics.AttachmentReadyBytes); got != 4 {
		t.Fatalf("ready bytes = %v, want 4", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("ok")); got != 1 {
		t.Fatalf("fetch ok = %v", got)
	}
	if got := testutil.ToFloat64(metrics.AttachmentFetches.WithLabelValues("error")); got != 1 {
		t.Fatalf("fetch error = %v", got)
	}
	for result, want := range map[string]float64{"found": 1, "missing": 1, "error": 1} {
		if got := testutil.ToFloat64(metrics.AttachmentVerifications.WithLabelValues(result)); got != want {
			t.Fatalf("verifications %s = %v, want %v", result, got, want)
		}
	}

	families, err := metrics.Registry.Gather()
	if err != nil {
		t.Fatal(err)
	}
	wantNames := map[string]bool{
		"whalerein_relay_attachment_reservations_total":  false,
		"whalerein_relay_attachment_ready_bytes_total":   false,
		"whalerein_relay_attachment_fetches_total":       false,
		"whalerein_relay_attachment_verifications_total": false,
	}
	for _, family := range families {
		if _, ok := wantNames[family.GetName()]; ok {
			wantNames[family.GetName()] = true
		}
	}
	for name, found := range wantNames {
		if !found {
			t.Fatalf("metric %q was not registered", name)
		}
	}
}

// Attachment observations are nil-safe and safe on a zero-value Metrics so a
// partially wired relay cannot panic while publishing.
func TestAttachmentMetricsAreNilSafe(t *testing.T) {
	var nilMetrics *Metrics
	nilMetrics.AttachmentReserved("s3", true)
	nilMetrics.AttachmentReady(1)
	nilMetrics.AttachmentFetched(true)
	nilMetrics.AttachmentVerified("found")

	var zero Metrics
	zero.AttachmentReserved("access-http", false)
	zero.AttachmentReady(1)
	zero.AttachmentFetched(false)
	zero.AttachmentVerified("missing")
}

func splitLabel(t *testing.T, label string) (string, string) {
	t.Helper()
	for index := 0; index < len(label); index++ {
		if label[index] == '/' {
			return label[:index], label[index+1:]
		}
	}
	t.Fatalf("label %q is not mode/result", label)
	return "", ""
}
