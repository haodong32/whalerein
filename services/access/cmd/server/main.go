// Command server runs WhaleRein Access as one modular Go process: HTTPS API,
// internal callbacks, node-local SQLite state and one WebSocket data plane.
package main

import (
	"context"
	"flag"
	"fmt"
	"io"
	"log/slog"
	"net"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/clientaddr"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

const version = "0.1.0"

func main() {
	os.Exit(entrypoint())
}

func entrypoint() int {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	return run(ctx, os.Args[1:], os.Stdout, os.Stderr)
}

type options struct {
	configPath  string
	checkConfig bool
	migrateOnly bool
	showVersion bool
}

func parseOptions(args []string, stderr io.Writer) (options, error) {
	var opts options
	fs := flag.NewFlagSet("whalerein-access", flag.ContinueOnError)
	fs.SetOutput(stderr)
	fs.StringVar(&opts.configPath, "config", "services/access/config.yaml", "path to the Access YAML config")
	fs.BoolVar(&opts.checkConfig, "check-config", false, "validate the config and exit")
	fs.BoolVar(&opts.migrateOnly, "migrate-only", false, "apply the schema migration and exit")
	fs.BoolVar(&opts.showVersion, "version", false, "print the Access version and exit")
	if err := fs.Parse(args); err != nil {
		return options{}, err
	}
	if fs.NArg() != 0 {
		return options{}, fmt.Errorf("unexpected positional arguments: %v", fs.Args())
	}
	return opts, nil
}

func run(ctx context.Context, args []string, stdout, stderr io.Writer) int {
	// Admin subcommands run against the loopback management listener and never
	// load the server configuration. The no-subcommand invocation keeps the
	// existing server flag surface unchanged.
	if isAdminSubcommand(args) {
		return runAdminCLI(ctx, args, os.Stdin, stdout, stderr)
	}
	return runWith(ctx, args, stdout, stderr, defaultStartupStoreOps(), runServer)
}

func runWith(ctx context.Context, args []string, stdout, stderr io.Writer, ops startupStoreOps, serve func(context.Context, config.Config, *slog.Logger) error) int {
	opts, err := parseOptions(args, stderr)
	if err != nil {
		fmt.Fprintf(stderr, "access: %v\n", err)
		return 2
	}
	if opts.showVersion {
		fmt.Fprintf(stdout, "whalerein-access %s\n", version)
		return 0
	}
	cfg, err := config.Load(opts.configPath)
	if err != nil {
		fmt.Fprintf(stderr, "access: invalid configuration: %v\n", err)
		return 2
	}
	if _, err := metricsAddress(os.Getenv("WHALEREIN_INTERNAL_ADDR")); err != nil {
		fmt.Fprintf(stderr, "access: invalid configuration: %v\n", err)
		return 2
	}
	if opts.checkConfig {
		wsURL, derived := cfg.ResolveWSPublicURL()
		source := "configured"
		if derived {
			source = "derived"
		}
		effective, err := cfg.ResolveTransport()
		if err != nil {
			fmt.Fprintf(stderr, "access: invalid configuration: %v\n", err)
			return 2
		}
		fmt.Fprintf(stdout, "config ok: mode=%s listen=%s protocol=%d ws_public_url=%s (%s)\n",
			cfg.Mode, cfg.Listen, cfg.Protocol.Version, wsURL, source)
		fmt.Fprintf(stdout, "storage: backend=%s enabled=%t root=%s node=%s s3_bucket=%s s3_region=%s s3_endpoint=%s s3_prefix=%s s3_presign_ttl=%s max_object_bytes=%d max_host_bytes=%d max_node_bytes=%d max_objects=%d max_active_uploads=%d free_space_reserve_bytes=%d retention=%s cleanup_interval=%s\n",
			cfg.Storage.Backend, cfg.Storage.Enabled, cfg.Storage.RootDir, cfg.Storage.NodeID,
			cfg.Storage.S3.Bucket, cfg.Storage.S3.Region, cfg.Storage.S3.Endpoint,
			cfg.Storage.S3.Prefix, cfg.Storage.S3.PresignTTL.D(),
			cfg.Storage.MaxObjectBytes, cfg.Storage.MaxHostBytes, cfg.Storage.MaxNodeBytes,
			cfg.Storage.MaxObjects, cfg.Storage.MaxActiveUploads,
			cfg.Storage.FreeSpaceReserveBytes, cfg.Storage.Retention.D(), cfg.Storage.CleanupInterval.D())
		fmt.Fprintf(stdout, "transport: profile=%s packet_bytes=%d overhead_bytes=%d envelope_bytes=%d bulk_concurrency=%d reserved_bytes=%d transfer_timeout=%s result_limit_bytes=%d http_max_body_bytes=%d\n",
			effective.Profile, effective.PacketBytes, effective.PacketOverheadBytes,
			effective.EnvelopeBytes, effective.BulkConcurrency, effective.ReservedBytes,
			effective.TransferTimeout,
			effective.ResultLimitBytes, effective.HTTPBodyBytes)
		fmt.Fprintf(stdout, "sync: report_interval=%s fresh_window=%s\n",
			cfg.External.Sync.ReportInterval.D(), cfg.External.Sync.FreshWindow.D())
		if cfg.Mode == "standalone" {
			fmt.Fprintf(stdout, "admin: listen=%s enroll_path=/v1/standalone/hosts/enroll\n", cfg.AdminListen)
		}
		return 0
	}

	referencer, err := clientaddr.NewReferencerFromConfig(
		cfg.HTTP.ClientReference.Key, cfg.HTTP.ClientReference.Window)
	if err != nil {
		fmt.Fprintf(stderr, "access: invalid client reference: %v\n", err)
		return 2
	}
	logger := diagnostics.NewLogger(cfg.Log.Level, clientaddr.NewRedactor(stderr, referencer))
	if opts.migrateOnly {
		db, err := ops.open(ctx, cfg.DatabasePath)
		if err != nil {
			logger.Error("migration failed", "error", err.Error())
			return 1
		}
		defer ops.close(db)
		if err := ops.migrate(ctx, db); err != nil {
			logger.Error("migration failed", "error", err.Error())
			return 1
		}
		logger.Info("migration complete")
		return 0
	}
	if err := serve(ctx, cfg, logger); err != nil {
		logger.Error("access stopped with error", "error", err.Error())
		return 1
	}
	return 0
}

type startupStoreOps struct {
	open    func(context.Context, string) (*store.Store, error)
	migrate func(context.Context, *store.Store) error
	close   func(*store.Store)
	cleanup func(context.Context, cleanupStore, time.Duration, time.Duration, time.Duration, *slog.Logger, *diagnostics.Metrics)
	// wired is a test seam invoked after the shared service context, listeners
	// and lifecycle wiring exist but before runServices starts serving. It lets
	// production-wiring tests inspect the actual context and force a serve
	// error. Production leaves it nil.
	wired func(serviceCtx context.Context, cancelService context.CancelFunc, publicListener net.Listener)
}

func defaultStartupStoreOps() startupStoreOps {
	return startupStoreOps{
		open:    store.Open,
		migrate: func(ctx context.Context, db *store.Store) error { return db.MigrateSQLite(ctx) },
		close:   func(db *store.Store) { db.Close() },
		cleanup: runCleanup,
	}
}

// externalTrust converts the configured issuer keys into the verification
// trust the external service uses.
