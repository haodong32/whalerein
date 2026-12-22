package main

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/meter"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

type fakeWSAuthService struct {
	identity     auth.Identity
	deviceErr    error
	authorizeErr error
	hostErr      error
}

func (f *fakeWSAuthService) AuthenticateDeviceToken(context.Context, string) (auth.Identity, error) {
	return f.identity, f.deviceErr
}

func (f *fakeWSAuthService) AuthorizeHost(context.Context, auth.Identity, string) error {
	return f.authorizeErr
}

func (f *fakeWSAuthService) AuthenticateHost(context.Context, string, string) error {
	return f.hostErr
}

// TestWSAuthAdapterMapsTransportErrors proves each auth refusal is projected onto
// the WebSocket transport's retryable or terminal sentinel.
func TestWSAuthAdapterMapsTransportErrors(t *testing.T) {
	service := &fakeWSAuthService{identity: auth.Identity{DeviceID: "device-1", SessionID: "session-1"}}
	adapter := wsAuth{service: service}
	identity, err := adapter.AuthenticateDeviceToken(context.Background(), "token")
	if err != nil || identity.DeviceID != "device-1" || identity.SessionID != "session-1" {
		t.Fatalf("device identity = %+v, %v", identity, err)
	}
	service.deviceErr = auth.ErrUnavailable
	if _, err := adapter.AuthenticateDeviceToken(context.Background(), "token"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable device error = %v", err)
	}
	service.deviceErr = auth.ErrUnauthorized
	if _, err := adapter.AuthenticateDeviceToken(context.Background(), "token"); !errors.Is(err, auth.ErrUnauthorized) {
		t.Fatalf("terminal device error = %v", err)
	}

	service.authorizeErr = nil
	if err := adapter.AuthorizeHost(context.Background(), ws.DeviceIdentity{DeviceID: "d"}, "h"); err != nil {
		t.Fatalf("authorize success = %v", err)
	}
	service.authorizeErr = auth.ErrUnavailable
	if err := adapter.AuthorizeHost(context.Background(), ws.DeviceIdentity{DeviceID: "d"}, "h"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable authority error = %v", err)
	}
	service.authorizeErr = &auth.AuthorityDenial{
		StatusCode: 503,
		Cause:      errors.New("db down"),
	}
	if err := adapter.AuthorizeHost(context.Background(), ws.DeviceIdentity{DeviceID: "d"}, "h"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable authority denial = %v", err)
	}
	service.authorizeErr = auth.ErrForbidden
	if err := adapter.AuthorizeHost(context.Background(), ws.DeviceIdentity{DeviceID: "d"}, "h"); !errors.Is(err, auth.ErrForbidden) {
		t.Fatalf("terminal authority error = %v", err)
	}

	service.hostErr = nil
	if host, err := adapter.AuthenticateHost(context.Background(), "h", "credential"); err != nil || host.HostID != "h" {
		t.Fatalf("host identity = %+v, %v", host, err)
	}
	service.hostErr = auth.ErrUnavailable
	if _, err := adapter.AuthenticateHost(context.Background(), "h", "credential"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable Host error = %v", err)
	}
	service.hostErr = auth.ErrUnauthorized
	if _, err := adapter.AuthenticateHost(context.Background(), "h", "credential"); !errors.Is(err, auth.ErrUnauthorized) {
		t.Fatalf("terminal Host error = %v", err)
	}
}

type fakeExternalPermitService struct {
	session store.DeviceSession
	err     error
}

func (f *fakeExternalPermitService) AdmitSessionPermit(context.Context, string) (store.DeviceSession, error) {
	return f.session, f.err
}

// TestExternalPermitAdmitterMapsErrors proves external permit admission maps
// terminal authorization refusals to auth.ErrUnauthorized and transient
// enforcement/store errors to auth.ErrUnavailable.
func TestExternalPermitAdmitterMapsErrors(t *testing.T) {
	want := store.DeviceSession{ID: "session-1", DeviceID: "device-1"}
	svc := &fakeExternalPermitService{session: want}
	adapter := externalPermitAdmitter{service: svc}
	got, err := adapter.AdmitSessionPermit(context.Background(), "token")
	if err != nil || got.ID != want.ID {
		t.Fatalf("admit success = %+v, %v", got, err)
	}
	for _, terminal := range []error{
		external.ErrAuthorizationMismatch,
		external.ErrAuthorizationSignature,
		external.ErrAuthorizationExpired,
	} {
		svc.err = terminal
		if _, err := adapter.AdmitSessionPermit(context.Background(), "token"); !errors.Is(err, auth.ErrUnauthorized) {
			t.Fatalf("terminal %v mapped to %v, want ErrUnauthorized", terminal, err)
		}
	}
	for _, transient := range []error{
		external.ErrEnforcementUnavailable,
		errors.New("sqlite busy"),
	} {
		svc.err = transient
		if _, err := adapter.AdmitSessionPermit(context.Background(), "token"); !errors.Is(err, auth.ErrUnavailable) {
			t.Fatalf("transient %v mapped to %v, want ErrUnavailable", transient, err)
		}
	}
}

type fakeGrantReader struct {
	grant store.AdmissionGrant
	err   error
}

func (f fakeGrantReader) AdmissionGrantFor(context.Context, string, string) (store.AdmissionGrant, error) {
	return f.grant, f.err
}

// TestHostDeviceGrantGateFailsClosed proves a missing, revoked or unavailable
// grant never admits a Host presence subscription.
func TestHostDeviceGrantGateFailsClosed(t *testing.T) {
	ctx := context.Background()
	if err := (hostDeviceGrants{store: fakeGrantReader{grant: store.AdmissionGrant{Active: true}}}).
		HostHasDeviceGrant(ctx, "h", "d"); err != nil {
		t.Fatalf("active grant error = %v", err)
	}
	if err := (hostDeviceGrants{store: fakeGrantReader{grant: store.AdmissionGrant{}}}).
		HostHasDeviceGrant(ctx, "h", "d"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("inactive grant error = %v", err)
	}
	if err := (hostDeviceGrants{store: fakeGrantReader{err: store.ErrNotFound}}).
		HostHasDeviceGrant(ctx, "h", "d"); !errors.Is(err, ws.ErrForbidden) {
		t.Fatalf("missing grant error = %v", err)
	}
	if err := (hostDeviceGrants{store: fakeGrantReader{err: errors.New("db down")}}).
		HostHasDeviceGrant(ctx, "h", "d"); !errors.Is(err, ws.ErrUnavailable) {
		t.Fatalf("unavailable grant error = %v", err)
	}
}

// TestRunRejectsAnInvalidInternalMetricsAddress proves the process exits before
// opening the database when the internal metrics address is not a loopback.
func TestRunRejectsAnInvalidInternalMetricsAddress(t *testing.T) {
	t.Setenv("WHALEREIN_INTERNAL_ADDR", "0.0.0.0:9000")
	path := writeConfig(t, configValues{publicPort: 1, internalPort: 2, databaseURL: "postgres://localhost:1/fixture?sslmode=disable"})
	stdout, stderr := &byteBuffer{}, &byteBuffer{}
	code := run(context.Background(), []string{"-config", path, "-check-config"}, stdout, stderr)
	if code != 2 {
		t.Fatalf("code = %d, stderr = %q", code, stderr.String())
	}
	if err := runServerWithStore(context.Background(), config.Config{}, slog.New(slog.NewTextHandler(io.Discard, nil)), defaultStartupStoreOps()); err == nil {
		t.Fatal("invalid metrics address reached server startup")
	}
}

// byteBuffer is a minimal io.Writer for command output assertions.
type byteBuffer struct{ data []byte }

func (b *byteBuffer) Write(p []byte) (int, error) {
	b.data = append(b.data, p...)
	return len(p), nil
}

func (b *byteBuffer) String() string { return string(b.data) }

type usageDeviceAuth struct{}

func (usageDeviceAuth) AuthenticateDeviceToken(context.Context, string) (ws.DeviceIdentity, error) {
	return ws.DeviceIdentity{DeviceID: "device-1", SessionID: "session-1"}, nil
}

func (usageDeviceAuth) AuthorizeHost(context.Context, ws.DeviceIdentity, string) error { return nil }

type usageHostAuth struct{}

func (usageHostAuth) AuthenticateHost(context.Context, string, string) (ws.HostIdentity, error) {
	return ws.HostIdentity{HostID: "host-1"}, nil
}

type usageResolver struct{}

func (usageResolver) Enrollment(context.Context, string) (store.ExternalEnrollment, error) {
	return store.ExternalEnrollment{WorkspaceID: "workspace-1"}, nil
}

func (usageResolver) WorkspaceForDevice(context.Context, string, string) (string, error) {
	return "workspace-1", nil
}

type usageReporter struct {
	mu       sync.Mutex
	interval time.Duration
	in       uint64
	out      uint64
	batches  int
}

func (r *usageReporter) ReportUsage(_ context.Context, samples []meter.UsageSample) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.batches++
	for _, sample := range samples {
		r.in += sample.BytesIn
		r.out += sample.BytesOut
	}
	return nil
}

func (r *usageReporter) ReportInterval() time.Duration {
	if r.interval <= 0 {
		return time.Minute
	}
	return r.interval
}

func (r *usageReporter) totals() (in, out uint64, batches int) {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.in, r.out, r.batches
}

// TestRunUsageCollectionDrainsCumulativeCounters proves the usage loop feeds
// every cumulative transport drain into the meter, reports positive byte deltas
// for a live connection, and includes the final closed-connection reading once
// without charging it again on later ticks.
func TestRunUsageCollectionDrainsCumulativeCounters(t *testing.T) {
	server, err := ws.New(ws.Config{MaxFrame: ws.MaxFrameSize, PingInterval: time.Second, IdleTimeout: 5 * time.Second},
		usageDeviceAuth{}, usageHostAuth{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	socket, _, err := websocket.Dial(ctx, "ws"+strings.TrimPrefix(httpServer.URL, "http")+"/v1/ws", &websocket.DialOptions{
		Subprotocols: []string{ws.Subprotocol},
		HTTPHeader:   http.Header{"Authorization": {"Bearer token"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer socket.CloseNow()
	waitFor := func(what string, ready func() bool) {
		t.Helper()
		deadline := time.Now().Add(4 * time.Second)
		for !ready() {
			if time.Now().After(deadline) {
				t.Fatalf("timed out waiting for %s", what)
			}
			time.Sleep(10 * time.Millisecond)
		}
	}
	waitFor("the admitted connection", func() bool {
		hosts, devices := server.ServingCounts()
		return hosts+devices == 1
	})
	// One acknowledged subscription first gives the connection nonzero inbound
	// and outbound counters before the first drain.
	subscribe := func(id uint64) {
		t.Helper()
		raw, encodeErr := ws.Encode(ws.Frame{
			Type: ws.TypeSubscribe, MessageID: id, Channel: "presence/device/device-1",
		})
		if encodeErr != nil {
			t.Fatal(encodeErr)
		}
		writeCtx, writeCancel := context.WithTimeout(context.Background(), time.Second)
		defer writeCancel()
		if err := socket.Write(writeCtx, websocket.MessageBinary, raw); err != nil {
			t.Fatalf("write subscribe: %v", err)
		}
		readCtx, readCancel := context.WithTimeout(context.Background(), time.Second)
		defer readCancel()
		_, reply, err := socket.Read(readCtx)
		if err != nil {
			t.Fatalf("read subscribe ack: %v", err)
		}
		frame, err := ws.Decode(reply, ws.MaxFrameSize)
		if err != nil || frame.Type != ws.TypeAck {
			t.Fatalf("subscribe reply = %+v %v, want an ACK", frame, err)
		}
	}
	subscribe(1)

	reporter := &usageReporter{interval: 10 * time.Millisecond}
	usage, err := meter.New(meter.Config{}, usageResolver{}, reporter, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	runCtx, stop := context.WithCancel(context.Background())
	meterDone := make(chan error, 1)
	collectionDone := make(chan error, 1)
	go func() { meterDone <- usage.Run(runCtx) }()
	go func() { collectionDone <- runUsageCollection(runCtx, server, usage, 200*time.Millisecond) }()
	var shutdown sync.Once
	finish := func() {
		shutdown.Do(func() {
			stop()
			if err := <-collectionDone; err != nil {
				t.Errorf("usage collection: %v", err)
			}
			if err := <-meterDone; err != nil {
				t.Errorf("usage meter: %v", err)
			}
		})
	}
	t.Cleanup(finish)

	// The first cumulative sample covers the subscription exchange.
	waitFor("the first reported usage", func() bool {
		in, out, _ := reporter.totals()
		return in > 0 && out > 0
	})
	firstIn, firstOut, _ := reporter.totals()

	// Generate more bytes, then close immediately. The next drain sees no live
	// connection, so the final cumulative counters arrive only through the
	// closed-connection sample and must still be charged.
	subscribe(2)
	_ = socket.CloseNow()
	waitFor("the closed connection to leave the registry", func() bool {
		hosts, devices := server.ServingCounts()
		return hosts+devices == 0
	})
	waitFor("the closed-connection sample to be reported", func() bool {
		in, out, _ := reporter.totals()
		return in > firstIn && out > firstOut
	})
	settledIn, settledOut, _ := reporter.totals()

	// Later drains with no new traffic must not charge the same final counters
	// again.
	time.Sleep(1300 * time.Millisecond)
	if in, out, _ := reporter.totals(); in != settledIn || out != settledOut {
		t.Fatalf("final sample charged more than once: totals = %d/%d, settled = %d/%d", in, out, settledIn, settledOut)
	}
	finish()
}

// TestRunServicesClosesMetricsWhenShutdownDeadlineExpires proves the metrics
// server is force-closed when the public request keeps the bounded shutdown open.
func TestRunServicesClosesMetricsWhenShutdownDeadlineExpires(t *testing.T) {
	publicListener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	metricsListener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		_ = publicListener.Close()
		t.Fatal(err)
	}
	entered, release := make(chan struct{}), make(chan struct{})
	publicServer := &http.Server{Handler: http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
		close(entered)
		<-release
	})}
	metricsServer := &http.Server{Handler: http.NotFoundHandler()}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	worker := func(ctx context.Context) error { <-ctx.Done(); return nil }
	result := make(chan error, 1)
	go func() {
		result <- runServices(ctx, publicServer, publicListener, worker, worker, worker, nil,
			func(context.Context) {}, slog.New(slog.NewTextHandler(io.Discard, nil)),
			serviceLifecycle{shutdownTimeout: 100 * time.Millisecond, metrics: metricsServer, metricsListener: metricsListener})
	}()
	clientDone := make(chan struct{})
	go func() {
		response, _ := http.Get("http://" + publicListener.Addr().String())
		if response != nil {
			_ = response.Body.Close()
		}
		close(clientDone)
	}()
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		close(release)
		t.Fatal("handler did not start")
	}
	cancel()
	select {
	case err := <-result:
		if err == nil || !strings.Contains(err.Error(), "shutdown") {
			close(release)
			t.Fatalf("missing shutdown error: %v", err)
		}
	case <-time.After(3 * time.Second):
		close(release)
		t.Fatal("shutdown deadline did not finish")
	}
	close(release)
	_ = publicServer.Close()
	select {
	case <-clientDone:
	case <-time.After(3 * time.Second):
		t.Fatal("client did not exit")
	}
}

// TestRunWithDerivesTheWebSocketURLAndRejectsAnUnknownTransportProfile covers
// the check-config presentation branches that do not need infrastructure.
func TestRunWithDerivesTheWebSocketURLAndRejectsAnUnknownTransportProfile(t *testing.T) {
	original, err := os.ReadFile(writeConfig(t, configValues{
		publicPort: 1, internalPort: 2, databaseURL: "postgres://localhost:1/fixture?sslmode=disable",
	}))
	if err != nil {
		t.Fatal(err)
	}
	derived := strings.Replace(string(original), "  public_url: \"ws://127.0.0.1:1/v1/ws\"\n", "", 1)
	derivedPath := filepath.Join(t.TempDir(), "derived.yaml")
	if err := os.WriteFile(derivedPath, []byte(derived), 0o600); err != nil {
		t.Fatal(err)
	}
	stdout, stderr := &byteBuffer{}, &byteBuffer{}
	if code := run(context.Background(), []string{"-config", derivedPath, "-check-config"}, stdout, stderr); code != 0 {
		t.Fatalf("derived config code=%d error=%q", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "(derived)") {
		t.Fatalf("derived WebSocket URL was not reported: %q", stdout.String())
	}

	unknown := strings.Replace(string(original), "protocol:", "transport:\n  profile: \"no-such-profile\"\nprotocol:", 1)
	unknownPath := filepath.Join(t.TempDir(), "unknown.yaml")
	if err := os.WriteFile(unknownPath, []byte(unknown), 0o600); err != nil {
		t.Fatal(err)
	}
	stdout, stderr = &byteBuffer{}, &byteBuffer{}
	if code := run(context.Background(), []string{"-config", unknownPath, "-check-config"}, stdout, stderr); code != 2 {
		t.Fatalf("unknown transport profile code=%d output=%q", code, stderr.String())
	}
}

// TestWSClientIPFailsClosedForAnUnresolvableAddress proves the admission cap
// never falls back to an arbitrary address when the resolver cannot name one.
func TestWSClientIPFailsClosedForAnUnresolvableAddress(t *testing.T) {
	resolver, err := clientaddr.NewResolver(nil)
	if err != nil {
		t.Fatal(err)
	}
	clientIP := wsClientIP(resolver)
	if got := clientIP(&http.Request{RemoteAddr: "198.51.100.7:1234"}); got != "198.51.100.7" {
		t.Fatalf("resolved client IP = %q", got)
	}
	if got := clientIP(&http.Request{RemoteAddr: "not-an-address"}); got != "" {
		t.Fatalf("unresolvable client IP = %q", got)
	}
}

// TestRunServerRejectsAnUnreadableWebSocketTLSCertificate proves startup closes
// the already-opened public listener when the WebSocket TLS material is invalid.
func TestRunServerRejectsAnUnreadableWebSocketTLSCertificate(t *testing.T) {
	cfg := config.Default()
	cfg.Storage.Backend = config.StorageBackendAccessHTTP
	cfg.DatabasePath = "fixture"
	cfg.PublicURL = "https://access.example.com"
	cfg.Listen = "127.0.0.1:0"
	cfg.WS.Listen = "127.0.0.1:0"
	cfg.WS.TLSCert = filepath.Join(t.TempDir(), "missing.crt")
	cfg.WS.TLSKey = filepath.Join(t.TempDir(), "missing.key")
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Cleanup.Interval = config.Duration(time.Hour)
	ops := startupStoreOps{
		open: func(context.Context, string) (*store.Store, error) {
			return store.NewWithPool(nil), nil
		},
		migrate: func(context.Context, *store.Store) error { return nil },
		close:   func(*store.Store) {},
		cleanup: func(ctx context.Context, _ cleanupStore, _, _, _ time.Duration, _ *slog.Logger, _ *diagnostics.Metrics) {
			<-ctx.Done()
		},
	}
	err := runServerWithStore(context.Background(), cfg, slog.New(slog.NewTextHandler(io.Discard, nil)), ops)
	if err == nil || !strings.Contains(err.Error(), "ws tls") {
		t.Fatalf("missing TLS error: %v", err)
	}
}
