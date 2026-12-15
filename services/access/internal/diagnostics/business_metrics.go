package diagnostics

import (
	"net/http"
	"strconv"
	"time"

	"github.com/prometheus/client_golang/prometheus"
)

type businessMetrics struct {
	requests *prometheus.CounterVec
	duration prometheus.Histogram
}

// RegisterBusinessMetrics registers the hosted operational gauges alongside the
// existing local diagnostics. The connection callback reads live WebSocket counts.
func (m *Metrics) RegisterBusinessMetrics(version, ring string, counts func() (hosts, connections int)) {
	m.business = &businessMetrics{
		requests: prometheus.NewCounterVec(prometheus.CounterOpts{
			Name: "whalerein_access_http_requests_total",
			Help: "Access HTTP responses by method, route and status code.",
		}, []string{"method", "route", "status"}),
		duration: prometheus.NewHistogram(prometheus.HistogramOpts{
			Name: "whalerein_access_http_request_duration_seconds",
			Help: "Access HTTP request duration in seconds.",
		}),
	}
	m.Registry.MustRegister(m.business.requests, m.business.duration,
		prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "whalerein_access_hosts_online", Help: "Access-reported online Hosts.",
		}, func() float64 {
			hosts, _ := counts()
			return float64(hosts)
		}),
		prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "whalerein_access_ws_connections_active", Help: "Authenticated live WebSocket connections.",
		}, func() float64 {
			_, connections := counts()
			return float64(connections)
		}),
		prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "whalerein_access_info", Help: "Access release version and ring.",
			ConstLabels: prometheus.Labels{"version": version, "ring": ring},
		}, func() float64 { return 1 }))
}

// ObserveBusinessHTTP records an HTTP completion under a bounded route pattern.
func (m *Metrics) ObserveBusinessHTTP(method, route string, status int, elapsed time.Duration) {
	if m.business == nil {
		return
	}
	if route == "" {
		route = "unmatched"
	}
	switch method {
	case http.MethodGet, http.MethodHead, http.MethodPost, http.MethodPut, http.MethodPatch, http.MethodDelete, http.MethodOptions:
	default:
		method = "OTHER"
	}
	m.business.requests.WithLabelValues(method, route, strconv.Itoa(status)).Inc()
	m.business.duration.Observe(elapsed.Seconds())
}
