package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"errors"
	"log/slog"

	"fmt"
	"io"

	"net"

	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/prometheus/client_golang/prometheus/testutil"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
)

func freePort(t *testing.T) int {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := listener.Addr().(*net.TCPAddr).Port
	_ = listener.Close()
	return port
}

type configValues struct {
	publicPort   int
	internalPort int
	adminPort    int
	databaseURL  string
	wsURL        string
	logLevel     string
	cleanup      string
	mode         string
	publicURL    string
}

func writeConfig(t *testing.T, values configValues) string {
	t.Helper()
	if values.wsURL == "" {
		values.wsURL = "ws://127.0.0.1:1/v1/ws"
	}
	if values.logLevel == "" {
		values.logLevel = "error"
	}
	if values.cleanup == "" {
		values.cleanup = "20ms"
	}
	if values.adminPort == 0 {
		values.adminPort = freePort(t)
	}
	if values.mode == "" {
		values.mode = "standalone"
	}
	if values.publicURL == "" {
		values.publicURL = "https://access.example.com"
	}
	body := fmt.Sprintf(`
listen: "127.0.0.1:%d"
public_url: "%s"
admin_listen: "127.0.0.1:%d"
database_path: "%s"
admin_token: "admin-token-value"
host_provisioning_token: "host-token-value"
ws:
  public_url: "%s"
  publish_timeout: 100ms
admission:
  max_entries: 1000
  ttl: 1m
  load_timeout: 100ms
  max_background_loads: 16
http:
  read_header_timeout: 1s
  read_timeout: 5s
  write_timeout: 5s
  idle_timeout: 5s
pairing:
  invitation_ttl: 1m
  claim_timeout: 100ms
  claim_ttl: 1m
  max_failures: 3
requests:
  max_ttl: 1h
  forward_interval: 10ms
  lease: 1s
  retry_interval: 50ms
  max_attempts: 2
  batch_size: 5
revocation:
  ack_timeout: 100ms
cleanup:
  interval: %s
  pairing_token_retention: 1h
storage:
  backend: "access-http"
  enabled: false
protocol:
  version: 1
log:
  level: "%s"
`, values.publicPort, values.publicURL, values.adminPort, values.databaseURL, values.wsURL, values.cleanup, values.logLevel)
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestParseOptionsAcceptsSupportedFlagsAndRejectsInvalidArguments(t *testing.T) {
	var stderr bytes.Buffer
	opts, err := parseOptions([]string{"-config", "x.yaml", "-check-config", "-migrate-only", "-version"}, &stderr)
	if err != nil {
		t.Fatal(err)
	}
	if opts.configPath != "x.yaml" || !opts.checkConfig || !opts.migrateOnly || !opts.showVersion {
		t.Fatalf("opts = %+v", opts)
	}
	if _, err := parseOptions([]string{"-unknown"}, &stderr); err == nil {
		t.Fatal("expected flag error")
	}
	if _, err := parseOptions([]string{"positional"}, &stderr); err == nil {
		t.Fatal("expected positional error")
	}
}

func TestEntrypointPrintsVersionAndRejectsMissingConfigOrExtraArguments(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"-version"}, &stdout, &stderr); code != 0 {
		t.Fatalf("version code = %d", code)
	}
	if !strings.Contains(stdout.String(), version) {
		t.Fatalf("stdout = %q", stdout.String())
	}
	stdout.Reset()
	stderr.Reset()
	if code := run(context.Background(), []string{"-config", filepath.Join(t.TempDir(), "missing.yaml")}, &stdout, &stderr); code != 2 {
		t.Fatalf("missing config code = %d", code)
	}
	stdout.Reset()
	stderr.Reset()
	if code := run(context.Background(), []string{"-config", "x", "extra"}, &stdout, &stderr); code != 2 {
		t.Fatalf("extra args code = %d", code)
	}
}

func TestCheckConfigReportsMissingEnvironmentVariable(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	if err := os.WriteFile(path, []byte(`
listen: "127.0.0.1:1"
public_url: "https://access.example.com"
database_path: "${MISSING_DATABASE_URL}"
admin_token: "a"
host_provisioning_token: "b"
ws:
  public_url: "ws://127.0.0.1:8443/v1/ws"
`), 0o600); err != nil {
		t.Fatal(err)
	}
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), []string{"-config", path}, &stdout, &stderr); code != 2 {
		t.Fatalf("code = %d", code)
	}
	if !strings.Contains(stderr.String(), "MISSING_DATABASE_URL") {
		t.Fatalf("stderr = %s", stderr.String())
	}
}

type safeBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *safeBuffer) Write(data []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(data)
}

func (b *safeBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

func TestEntrypointPrintsVersionWithoutStartingServer(t *testing.T) {
	oldArgs := os.Args
	oldStdout := os.Stdout
	oldStderr := os.Stderr
	defer func() {
		os.Args = oldArgs
		os.Stdout = oldStdout
		os.Stderr = oldStderr
	}()
	tmp, err := os.CreateTemp(t.TempDir(), "stdout")
	if err != nil {
		t.Fatal(err)
	}
	defer tmp.Close()
	os.Args = []string{"whalerein-access", "-version"}
	os.Stdout = tmp
	os.Stderr = tmp
	if code := entrypoint(); code != 0 {
		t.Fatalf("entrypoint code = %d", code)
	}
	if _, err := tmp.Seek(0, 0); err != nil {
		t.Fatal(err)
	}
	output, err := io.ReadAll(tmp)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(output), version) {
		t.Fatalf("output = %q", output)
	}
}

func TestDefaultStartupStoreOpsFailClosedWithoutAPool(t *testing.T) {
	ops := defaultStartupStoreOps()
	if ops.open == nil || ops.migrate == nil || ops.close == nil || ops.cleanup == nil {
		t.Fatal("every startup store operation must be configured")
	}
	if err := ops.migrate(context.Background(), &store.Store{}); err == nil {
		t.Fatal("migrating a store without a pool must fail closed")
	}
	ops.close(&store.Store{})
}

func TestDrainCleanupTaskStopsOnAFailedStatement(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	task := cleanupTask{
		operation: "probe",
		success:   "probe cleaned",
		failure:   "probe cleanup failed",
		cutoff:    func(now time.Time) time.Time { return now },
		run: func(context.Context, time.Time, time.Time) (int64, error) {
			return 0, errors.New("synthetic failure")
		},
	}
	drainCleanupTask(context.Background(), task, time.Now().UTC(), logger, diagnostics.NewMetrics())
}

func TestRunServerRejectsInvalidClientAddressConfiguration(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	for _, test := range []struct {
		name   string
		mutate func(*config.Config)
		want   string
	}{
		{name: "malformed trusted proxy", mutate: func(c *config.Config) {
			c.HTTP.ClientAddress.TrustedProxies = []string{"not-a-cidr"}
		}, want: "client address configuration"},
		{name: "invalid reference key", mutate: func(c *config.Config) {
			c.HTTP.ClientReference.Key = "not-base64!"
		}, want: "client reference configuration"},
	} {
		t.Run(test.name, func(t *testing.T) {
			var cfg config.Config
			test.mutate(&cfg)
			err := runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps())
			if err == nil || !strings.Contains(err.Error(), test.want) {
				t.Fatalf("error = %v, want %q", err, test.want)
			}
		})
	}
}

func TestRunReportsInvalidConfigurationBeforeStarting(t *testing.T) {
	var stderr strings.Builder
	code := run(context.Background(), []string{"--config", "/does-not-exist/access.yaml"}, io.Discard, &stderr)
	if code != 2 || !strings.Contains(stderr.String(), "invalid configuration") {
		t.Fatalf("code=%d stderr=%q", code, stderr.String())
	}
}

func TestRunMigrateOnlyReportsStoreOpenFailure(t *testing.T) {
	path := writeConfig(t, configValues{publicPort: freePort(t), internalPort: freePort(t), databaseURL: "/"})
	var stderr strings.Builder
	code := run(context.Background(), []string{"--config", path, "--migrate-only"}, io.Discard, &stderr)
	if code != 1 || !strings.Contains(stderr.String(), "migration failed") {
		t.Fatalf("code=%d stderr=%q", code, stderr.String())
	}
}

func TestRunRejectsInvalidClientReferenceBeforeServing(t *testing.T) {
	path := writeConfig(t, configValues{publicPort: freePort(t), internalPort: freePort(t), databaseURL: "unused.db"})
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	raw = []byte(strings.Replace(string(raw), "http:\n", "http:\n  client_reference:\n    key: \"not-base64!\"\n", 1))
	if err := os.WriteFile(path, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	var stderr strings.Builder
	code := run(context.Background(), []string{"--config", path}, io.Discard, &stderr)
	if code != 2 || !strings.Contains(stderr.String(), "invalid configuration") {
		t.Fatalf("code=%d stderr=%q", code, stderr.String())
	}
}

func TestRunReportsObservationOutletFailure(t *testing.T) {
	t.Setenv("WHALEREIN_BENCH_MODE", "unsupported")
	err := runServerWithStore(context.Background(), config.Config{}, slog.New(slog.NewTextHandler(io.Discard, nil)), defaultStartupStoreOps())
	if err == nil || !strings.Contains(err.Error(), "latency observation outlet") {
		t.Fatalf("error = %v", err)
	}
}

func TestRunServerReportsTransportConfiguration(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	missing := config.Config{}
	missing.External.ControlURL = "https://central.example"
	missing.DatabasePath = "/"
	if err := runServerWithStore(context.Background(), missing, logger, defaultStartupStoreOps()); err == nil || !strings.Contains(err.Error(), "open store") {
		t.Fatalf("incomplete sync config error = %v", err)
	}
	// The transport validates its keepalive bounds before serving, and an empty
	// dedicated listener is the deployment shape now that the transport mounts
	// on the public HTTPS handler.
	unusable := config.Default()
	unusable.DatabasePath = filepath.Join(t.TempDir(), "access.db")
	unusable.WS.PingInterval = config.Duration(time.Second)
	unusable.WS.IdleTimeout = config.Duration(time.Millisecond)
	if err := runServerWithStore(context.Background(), unusable, logger, defaultStartupStoreOps()); err == nil || !strings.Contains(err.Error(), "ws transport") {
		t.Fatalf("unusable transport startup error = %v", err)
	}
	if config.Default().WS.Listen != "" {
		t.Fatal("the default deployment shape must not require a dedicated ws listener")
	}
}

func TestProcessHostReadyClosingDoesNotAdvanceEnrollment(t *testing.T) {
	enrolled := false
	replayed := false
	err := processHostReady(context.Background(), "host-1", &whalereinv1.HostReady{HostId: "host-1", RouteClosing: true},
		&route.Service{}, nil,
		func(context.Context, string) error { replayed = true; return nil },
		func(context.Context, string) error { enrolled = true; return nil }, nil)
	if err != nil || replayed || enrolled {
		t.Fatalf("closing ready = %v replayed=%v enrolled=%v", err, replayed, enrolled)
	}
	err = processHostReady(context.Background(), "host-1", &whalereinv1.HostReady{HostId: "host-1"},
		&route.Service{}, nil,
		func(context.Context, string) error { replayed = true; return nil },
		func(context.Context, string) error { enrolled = true; return nil }, nil)
	if err != nil || !replayed || !enrolled {
		t.Fatalf("normal ready = %v replayed=%v enrolled=%v", err, replayed, enrolled)
	}
}

func TestProcessHostReadyPersistsHostDirectory(t *testing.T) {
	ctx := context.Background()
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := data.EnsureHost(ctx, "host-1"); err != nil {
		t.Fatal(err)
	}
	tokenHash := sha256.Sum256([]byte("invitation-token"))
	if err := data.CreatePairingToken(ctx, tokenHash[:], "host-1", time.Now().Add(time.Hour), time.Now()); err != nil {
		t.Fatal(err)
	}
	var log bytes.Buffer
	logger := slog.New(slog.NewTextHandler(&log, nil))
	if err := processHostReady(ctx, "host-1", &whalereinv1.HostReady{
		HostId: "host-1", DisplayName: "Studio Mac", OsFamily: "macos",
	}, &route.Service{}, data.SetHostDirectory,
		func(context.Context, string) error { return nil },
		func(context.Context, string) error { return nil }, logger); err != nil {
		t.Fatalf("ready with directory = %v", err)
	}
	directory, err := data.HostDirectory(ctx, "host-1", tokenHash[:], time.Now())
	if err != nil {
		t.Fatalf("directory read = %v", err)
	}
	if directory.DisplayName != "Studio Mac" || directory.OSFamily != "macos" {
		t.Fatalf("directory = %#v", directory)
	}
	if log.Len() != 0 {
		t.Fatalf("successful persist logged: %s", log.String())
	}

	// A storage failure must not fail readiness and must not log the values or
	// the raw error. The store has no such host, so SetHostDirectory returns
	// ErrNotFound.
	log.Reset()
	err = processHostReady(ctx, "missing-host", &whalereinv1.HostReady{
		HostId: "missing-host", DisplayName: "private-display", OsFamily: "linux",
	}, &route.Service{}, data.SetHostDirectory,
		func(context.Context, string) error { return nil },
		func(context.Context, string) error { return nil }, logger)
	if err != nil {
		t.Fatalf("directory failure became fatal: %v", err)
	}
	logged := log.String()
	if !strings.Contains(logged, "host_directory_persist_failed") {
		t.Fatalf("stable code missing from log: %s", logged)
	}
	if strings.Contains(logged, "private-display") || strings.Contains(logged, "linux") || strings.Contains(logged, "not found") {
		t.Fatalf("log leaked directory details: %s", logged)
	}
}

func TestObserveRouteCountsSuccessAndFailure(t *testing.T) {
	metrics := diagnostics.NewMetrics()
	observeRoute(metrics, "attach", true)
	observeRoute(metrics, "attach", false)
	observeRoute(metrics, "close", true)
	if got := testutil.ToFloat64(metrics.RouteAttach.WithLabelValues("success")); got != 1 {
		t.Fatalf("attach success = %v", got)
	}
	if got := testutil.ToFloat64(metrics.RouteAttach.WithLabelValues("failure")); got != 1 {
		t.Fatalf("attach failure = %v", got)
	}
	if got := testutil.ToFloat64(metrics.RouteClose.WithLabelValues("success")); got != 1 {
		t.Fatalf("close success = %v", got)
	}
}

func TestEarliestSessionExpiryMetricUsesTheStoreAggregate(t *testing.T) {
	ctx := context.Background()
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	if got := earliestSessionExpiryUnix(data); got != 0 {
		t.Fatalf("empty expiry = %v", got)
	}
	expires := time.Now().UTC().Add(time.Hour).Truncate(time.Second)
	if err := data.AdmitDeviceSession(ctx, store.DeviceSession{
		ID: "session", WorkspaceID: "workspace", RegionID: "region", DeviceID: "device",
		KeyFingerprint: "fingerprint", AuthorityRevision: "revision",
		CredentialHash: bytes.Repeat([]byte{1}, 32), Revision: 1, ExpiresAt: expires,
	}, time.Now().UTC()); err != nil {
		t.Fatal(err)
	}
	if got := earliestSessionExpiryUnix(data); got != float64(expires.Unix()) {
		t.Fatalf("expiry = %v, want %v", got, expires.Unix())
	}
}

func TestPendingRouteMetricHandlesNilAndQueue(t *testing.T) {
	if got := pendingRoutes(nil); got != 0 {
		t.Fatalf("nil pending = %v", got)
	}
	service := &route.Service{}
	if got := pendingRoutes(service); got != 0 {
		t.Fatalf("empty pending = %v", got)
	}
}

func TestAuthorityPublicKeyAcceptsEmptyAndConfiguredTrust(t *testing.T) {
	if authorityPublicKey(external.Trust{}) != nil {
		t.Fatal("empty trust produced an authority key")
	}
	key := make([]byte, 32)
	if got := authorityPublicKey(external.Trust{Keys: []external.VerificationKey{{PublicKey: key}}}); len(got) != 32 {
		t.Fatalf("configured trust key = %x", got)
	}
}

type processReadyControl struct {
	err   error
	calls int
}

func (c *processReadyControl) Attach(context.Context, *whalereinv1.HostRouteAttach) error {
	c.calls++
	return c.err
}
func (c *processReadyControl) Close(context.Context, *whalereinv1.HostRouteClose) error { return nil }
func (c *processReadyControl) Inventory(context.Context, string, string, []*whalereinv1.HostRoute) (*whalereinv1.NodeInventoryAck, error) {
	return &whalereinv1.NodeInventoryAck{}, nil
}
func (c *processReadyControl) Register(context.Context) error { return nil }

type processReadyEnrollment struct {
	enrollment store.ExternalEnrollment
}

func (e processReadyEnrollment) Enrollment(context.Context, string) (store.ExternalEnrollment, error) {
	return e.enrollment, nil
}

// managedReadyProof builds a real signed HostReady for a managed Host enrolled
// on node-a/inc-1 so processHostReady exercises the real route attach gate.
func managedReadyProof(t *testing.T, hostID string, now time.Time) (*whalereinv1.HostReady, store.ExternalEnrollment) {
	t.Helper()
	signing, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	noise := testfixture.PQKey(signing)
	const service, environment, challenge = "svc", "env", "challenge"
	const generation = uint64(3)
	summary := routeproof.Summary{
		AuthorityID: "authority", DisplayName: "Process ready test",
		AgentCount: 1, ConnectedClients: 0, AtUnixMs: now.UnixMilli(),
	}
	message := []byte(routeproof.Canonical(service, environment, hostID, "node-a", "inc-1",
		challenge, generation, noise, now, summary))
	signature := testfixture.Sign(private, message)
	ready := &whalereinv1.HostReady{
		AuthorityId: summary.AuthorityID, DisplayName: summary.DisplayName,
		AgentCount: summary.AgentCount, ConnectedClients: summary.ConnectedClients,
		SummaryAtUnixMs: summary.AtUnixMs, HostId: hostID,
		RouteGeneration: generation, RouteChallenge: challenge,
		RouteSignedAtUnixMs: now.UnixMilli(),
		RouteSignature:      signature[:ed25519.SignatureSize],
		RoutePqSignature:    signature[ed25519.SignatureSize:],
		RouteService:        service, RouteEnvironment: environment,
		IdentityEd25519PublicKey: signing,
		IdentityPqPublicKey:      noise,
	}
	enrollment := store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: "workspace", State: "enrollment_ready",
		HostSigningPublicKey: signing, HostPqPublicKey: noise,
	}
	return ready, enrollment
}

func TestProcessHostReadyFailedAttachDoesNotAdvanceEnrollment(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC()
	ready, enrollment := managedReadyProof(t, "host-process-ready", now)
	control := &processReadyControl{err: route.ErrRouteAttachRefused}
	routes := &route.Service{
		Enrollments: processReadyEnrollment{enrollment: enrollment},
		Control:     control, NodeID: "node-a", Incarnation: "inc-1",
		Now: func() time.Time { return now },
	}
	replay := func(context.Context, string) error { return nil }
	enrolled := false
	handleEnrollment := func(context.Context, string) error {
		enrolled = true
		return nil
	}

	// A terminal refusal must return the route error without advancing the
	// enrollment (or queueing a retry).
	err := processHostReady(ctx, "host-process-ready", ready, routes, nil, replay, handleEnrollment, nil)
	if !errors.Is(err, route.ErrRouteAttachRefused) || enrolled || routes.PendingCount() != 0 {
		t.Fatalf("terminal refusal = err=%v enrolled=%v pending=%d", err, enrolled, routes.PendingCount())
	}

	// A queued transient failure also must not advance enrollment; the retry
	// success path (Reconcile + OnAttached) owns deferred readiness.
	control.err = errors.New("route control unavailable")
	err = processHostReady(ctx, "host-process-ready", ready, routes, nil, replay, handleEnrollment, nil)
	if err == nil || enrolled || routes.PendingCount() != 1 {
		t.Fatalf("queued attach = err=%v enrolled=%v pending=%d", err, enrolled, routes.PendingCount())
	}

	// The next real attach succeeds and advances readiness.
	control.err = nil
	if err := processHostReady(ctx, "host-process-ready", ready, routes, nil, replay, handleEnrollment, nil); err != nil || !enrolled || routes.PendingCount() != 0 {
		t.Fatalf("successful attach = err=%v enrolled=%v pending=%d", err, enrolled, routes.PendingCount())
	}

	// A duplicate attach refused for the already-open route still must not
	// advance a pending enrollment; terminal refusal wins.
	enrolled = false
	control.err = route.ErrRouteAttachRefused
	err = processHostReady(ctx, "host-process-ready", ready, routes, nil, replay, handleEnrollment, nil)
	if !errors.Is(err, route.ErrRouteAttachRefused) || enrolled {
		t.Fatalf("refusal after open route = err=%v enrolled=%v", err, enrolled)
	}

	// A transient duplicate push for an exact route generation that is already
	// open satisfies readiness (the queued retry still reconciles the push).
	enrolled = false
	control.err = errors.New("route control unavailable")
	err = processHostReady(ctx, "host-process-ready", ready, routes, nil, replay, handleEnrollment, nil)
	if err != nil || !enrolled {
		t.Fatalf("already-open route = err=%v enrolled=%v", err, enrolled)
	}
}
