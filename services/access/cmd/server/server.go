package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"log"
	"log/slog"
	"net"
	"net/http"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/alerts"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/blocks"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/control"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/enforce"
	"github.com/whalerein/whalerein/services/access/internal/external"
	"github.com/whalerein/whalerein/services/access/internal/hostnic"
	"github.com/whalerein/whalerein/services/access/internal/httpapi"
	"github.com/whalerein/whalerein/services/access/internal/meter"
	latencyobs "github.com/whalerein/whalerein/services/access/internal/observation"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"github.com/whalerein/whalerein/services/access/internal/query"
	"github.com/whalerein/whalerein/services/access/internal/relay"
	"github.com/whalerein/whalerein/services/access/internal/requestlane"
	"github.com/whalerein/whalerein/services/access/internal/requests"
	"github.com/whalerein/whalerein/services/access/internal/revocations"
	"github.com/whalerein/whalerein/services/access/internal/route"
	"github.com/whalerein/whalerein/services/access/internal/selfstatus"
	"github.com/whalerein/whalerein/services/access/internal/standalone"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

func runServer(ctx context.Context, cfg config.Config, logger *slog.Logger) error {
	return runServerWithStore(ctx, cfg, logger, defaultStartupStoreOps())
}

// newUsageReporter builds the node usage reporter. Central's heartbeat
// reportIntervalMs hint overrides the configured cadence within the usage
// meter's bounds, so a node serving a near-quota workspace reports sooner.
func newUsageReporter(cfg config.Config, controlClient *control.Client, sequence meter.SequenceStore) (*meter.HTTPReporter, error) {
	return meter.NewHTTPReporter(meter.HTTPReporterConfig{
		BaseURL:  cfg.External.ControlURL,
		NodeID:   cfg.External.NodeID,
		Token:    cfg.External.NodeToken,
		Interval: cfg.External.Meter.ReportInterval.D(),
		ReportIntervalHint: func() time.Duration {
			return clampMeterReportInterval(controlClient.ReportIntervalHint())
		},
		Sequence: sequence,
	})
}

// clampMeterReportInterval keeps a Cloud heartbeat hint inside the usage
// meter's configured bounds. Zero means no usable hint has arrived yet.
func clampMeterReportInterval(interval time.Duration) time.Duration {
	if interval <= 0 {
		return 0
	}
	if interval < config.MinMeterReportInterval {
		return config.MinMeterReportInterval
	}
	if interval > config.MaxMeterReportInterval {
		return config.MaxMeterReportInterval
	}
	return interval
}

// runServerWithStore wires dependencies before opening either listener. Keep
// resource acquisition here so early startup failures take the same cleanup
// path as normal shutdown. ops allows tests to fail those steps independently.
func runServerWithStore(ctx context.Context, cfg config.Config, logger *slog.Logger, ops startupStoreOps) (runErr error) {
	metrics := diagnostics.NewMetrics()
	metricsAddr, err := metricsAddress(os.Getenv("WHALEREIN_INTERNAL_ADDR"))
	if err != nil {
		return err
	}
	masker := diagnostics.NewMasker()
	// One bounded outlet per Access process, shared by every module below. Off
	// and aggregate mode return a nil sink and create no writer.
	sink, err := latencyobs.Open(latencyobs.Config{})
	if err != nil {
		return fmt.Errorf("latency observation outlet: %w", err)
	}
	defer func() {
		if err := sink.Close(); err != nil {
			runErr = errors.Join(runErr, fmt.Errorf("latency observation shutdown: %w", err))
		}
	}()
	resolver, err := clientaddr.NewResolver(cfg.HTTP.ClientAddress.TrustedProxies)
	if err != nil {
		return fmt.Errorf("client address configuration: %w", err)
	}
	referencer, err := clientaddr.NewReferencerFromConfig(
		cfg.HTTP.ClientReference.Key, cfg.HTTP.ClientReference.Window)
	if err != nil {
		return fmt.Errorf("client reference configuration: %w", err)
	}
	errorLog := log.New(clientaddr.NewRedactor(os.Stderr, referencer), "", 0)

	// Validate the packaged vocabulary and the effective budget before any
	// listener, database or WebSocket connection becomes ready.
	transport, err := cfg.ResolveTransport()
	if err != nil {
		return fmt.Errorf("transport configuration: %w", err)
	}
	logger.Info("transport configured",
		"profile", transport.Profile,
		"packet_bytes", transport.PacketBytes,
		"envelope_bytes", transport.EnvelopeBytes,
		"bulk_concurrency", transport.BulkConcurrency,
		"reserved_bytes", transport.ReservedBytes,
		"transfer_timeout_ms", transport.TransferTimeout.Milliseconds(),
		"result_limit_bytes", transport.ResultLimitBytes,
		"http_max_body_bytes", transport.HTTPBodyBytes)

	db, err := ops.open(ctx, cfg.DatabasePath)
	if err != nil {
		return fmt.Errorf("open store: %w", err)
	}
	defer ops.close(db)
	if err := ops.migrate(ctx, db); err != nil {
		return fmt.Errorf("migrate store: %w", err)
	}
	// First-run guidance: a Standalone node with no Host row cannot be reached
	// by a Desktop Hub yet, so point the operator at the enrollment CLI exactly
	// once per empty installation. External nodes enroll through Cloud.
	if cfg.Mode == "standalone" {
		if count, countErr := db.StandaloneHostCount(ctx); countErr == nil && count == 0 {
			logger.Info("no Host is enrolled yet; run `whalerein-access enroll-host` to mint a one-time enrollment URI")
		}
	}
	var routeService *route.Service
	if metrics != nil && metrics.Registry != nil {
		metrics.Registry.MustRegister(prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "access_sqlite_busy_errors",
			Help: "Retryable SQLite contention errors observed by this node.",
		}, func() float64 { return float64(db.BusyErrors()) }))
		metrics.Registry.MustRegister(prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "access_route_pending",
			Help: "Route attach/close operations waiting for Central acknowledgement.",
		}, func() float64 { return pendingRoutes(routeService) }))
		metrics.Registry.MustRegister(prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Name: "access_device_session_earliest_expiry_unix_seconds",
			Help: "Earliest live managed App-session deadline; zero means none.",
		}, func() float64 { return earliestSessionExpiryUnix(db) }))
	}

	wsServer, err := ws.NewUnbound(ws.Config{
		Listen:                     cfg.WS.Listen,
		MaxFrame:                   cfg.WS.MaxFrame,
		PingInterval:               cfg.WS.PingInterval.D(),
		IdleTimeout:                cfg.WS.IdleTimeout.D(),
		MaxConnectionsPerIP:        cfg.WS.MaxConnectionsPerIP,
		MaxConnectionsPerPrincipal: cfg.WS.MaxConnectionsPerPrincipal,
		ClientIP:                   wsClientIP(resolver),
	}, logger)
	if err != nil {
		return fmt.Errorf("ws transport: %w", err)
	}
	wsServer.ConfigureRelay(ws.RelayConfig{
		Transport:      transport,
		PublishTimeout: cfg.WS.PublishTimeout.D(),
		Metrics:        metrics,
		Masker:         masker,
	})
	readiness := diagnostics.NewReadiness()
	wsReadiness := &wsTransportReadiness{mounted: cfg.WS.Listen == ""}

	releaseVersion := os.Getenv("WHALEREIN_RELEASE_VERSION")
	if releaseVersion == "" {
		releaseVersion = version
	}
	ring := os.Getenv("WHALEREIN_RELEASE_RING")
	if ring == "" {
		ring = "stable"
	}
	metrics.RegisterBusinessMetrics(releaseVersion, ring, wsServer.ServingCounts)
	load := newMachineLoad()
	snapshot := nodeSnapshot(readiness, wsServer.ServingCounts, load, releaseVersion)

	nicReader := hostnic.New(cfg.External.Meter.NICInterface)
	healthProvider := func(ctx context.Context) control.Health {
		ready, hosts, telemetry := snapshot(ctx)
		counters := nicReader.Read()
		return control.Health{
			Ready: ready, HostCount: hosts,
			WSConnections: telemetry.WSConnections,
			CPUPercent:    telemetry.CPUPercent,
			MemPercent:    telemetry.MemPercent,
			BootID:        counters.BootID, NICInterface: cfg.External.Meter.NICInterface,
			NICScope:   cfg.External.Meter.NICScope,
			NICTxBytes: counters.TxBytes, NICRxBytes: counters.RxBytes,
		}
	}
	admissionService, err := admission.New(admission.Dependencies{
		Store: db,
		Config: admission.Config{
			MaximumEntries:     cfg.Admission.MaxEntries,
			TTL:                cfg.Admission.TTL.D(),
			LoadTimeout:        cfg.Admission.LoadTimeout.D(),
			MaxBackgroundLoads: cfg.Admission.MaxBackgroundLoads,
		},
		Metrics: metrics,
		Masker:  masker,
		Logger:  logger,
	})
	if err != nil {
		return err
	}
	warmAdmission(ctx, admissionService, logger)
	var blockEnforcer *blocks.Enforcer
	var blockHandler *blocks.BlockHandler
	var controlClient *control.Client
	if cfg.Mode == "external" && cfg.External.ControlURL != "" && cfg.External.NodeToken != "" && cfg.External.NodeID != "" {
		blockEnforcer, err = blocks.NewEnforcer(blocks.EnforcerConfig{}, db, wsServer, logger)
		if err != nil {
			return fmt.Errorf("workspace block enforcement: %w", err)
		}
		blockHandler, err = blocks.NewBlockHandler(db, blockEnforcer.Notify)
		if err != nil {
			return fmt.Errorf("workspace block handler: %w", err)
		}
		evictor := hostEvictor{
			store: db, admission: admissionService, transport: wsServer,
			// A Host that attached here after the heartbeat snapshot that
			// produced an eviction list is a fresh return and must survive its
			// application. routeService is assigned below before serving.
			fresh: func(hostID string, since time.Time) bool {
				if routeService == nil {
					return false
				}
				return routeService.FreshSince(hostID, since)
			},
		}
		controlClient, err = control.New(control.Config{
			BaseURL:      cfg.External.ControlURL,
			Token:        cfg.External.NodeToken,
			NodeID:       cfg.External.NodeID,
			Incarnation:  cfg.External.Incarnation,
			RegionID:     cfg.External.Region,
			HTTPSURL:     cfg.PublicURL,
			WSURL:        cfg.External.WSURL,
			Version:      releaseVersion,
			Capacity:     uint32(cfg.External.NodeCapacity),
			Interval:     cfg.External.Sync.ReportInterval.D(),
			Health:       healthProvider,
			Store:        db,
			Presence:     wsServer,
			Blocks:       blockHandler,
			OnEvictHosts: evictor.EvictHosts,
			OnSuccess:    func(at time.Time) { metrics.ControlLastSuccess.Set(float64(at.Unix())) },
			Logger:       logger,
		})
		if err != nil {
			return fmt.Errorf("control client: %w", err)
		}
		if cfg.Drain {
			controlClient.SetDraining(true)
		}
	}
	// Session alerts share the node bearer and the Cloud base URL of the control
	// client. They forward only desensitized transitions through a bounded queue,
	// so they are built exactly when the node has a Cloud control URL.
	sessionAlertClient, err := newSessionAlertForwarder(cfg, controlClient != nil, logger, metrics)
	if err != nil {
		return fmt.Errorf("session alert forwarder: %w", err)
	}
	var usageMeter *meter.Meter
	if controlClient != nil && cfg.External.Meter.Enabled {
		usageReporter, reporterErr := newUsageReporter(cfg, controlClient, db)
		if reporterErr != nil {
			return fmt.Errorf("usage reporter: %w", reporterErr)
		}
		usageMeter, err = meter.New(meter.Config{Epoch: wsServer.Epoch()}, db, usageReporter, metrics, logger)
		if err != nil {
			return fmt.Errorf("usage meter: %w", err)
		}
	}

	storage, err := openObjectStorage(ctx, cfg, db, metrics, logger)
	if err != nil {
		return err
	}
	storageEnabled := storage.backend != nil

	wsPublicURL, derived := cfg.ResolveWSPublicURL()
	if derived {
		logger.Warn("ws.public_url is not configured; deriving the pairing WebSocket URL",
			"ws_public_url", wsPublicURL)
	}
	// Standalone enrollment mints the one-line whalerein://enroll URI from the
	// configured public origin and advertises the resolved WebSocket endpoint to
	// the enrolling Hub. External mode has no local enrollment plane.
	var enrollmentService *standalone.EnrollmentService
	if cfg.Mode == "standalone" && strings.TrimSpace(cfg.PublicURL) != "" {
		enrollmentService, err = standalone.NewEnrollment(standalone.EnrollmentDeps{
			Store:     db,
			PublicURL: cfg.PublicURL,
			WSURL:     wsPublicURL,
		})
		if err != nil {
			return fmt.Errorf("standalone enrollment: %w", err)
		}
	}

	enforcer := enforce.New(admissionService)

	authDeps := auth.Dependencies{
		Store:     db.Control(),
		Admission: admissionService,
		Enforcer:  enforcer,
		Presence:  wsServer,
		Transport: wsServer,
		Metrics:   metrics,
		Masker:    masker,
		Logger:    logger,
		Config: auth.Config{
			AdminToken:               cfg.AdminToken,
			HostProvisioningToken:    cfg.HostProvisioningToken,
			ProtocolVersion:          cfg.Protocol.Version,
			RevocationAckTimeout:     cfg.Revocation.AckTimeout.D(),
			RequireHostEnrollment:    cfg.Mode == "external",
			RequireHostWhitelist:     cfg.Mode == "standalone",
			RequireDeviceSession:     cfg.Mode == "external" && cfg.External.RequireDeviceSession,
			SessionAuthorityRevision: cfg.External.SessionAuthorityRevision,
		},
	}
	if cfg.Mode == "external" {
		authDeps.Sessions = db.Control()
	}
	authService, err := auth.New(authDeps)
	if err != nil {
		return err
	}
	// The Standalone admin plane lives on its own loopback listener and is
	// never mounted on the public handler. External mode builds no handler at
	// all, so a public /v1/standalone/* request is a plain 404.
	var adminHandler http.Handler
	if enrollmentService != nil {
		enrollmentService.SetOnHostEnrolled(func(hostID string) {
			reconcileFailed := false
			if admissionService != nil {
				if err := reconcileHostWithRetry(context.Background(), admissionService, hostID, 3, 50*time.Millisecond); err != nil {
					reconcileFailed = true
					logger.Warn("host enrollment admission reconcile failed; dropping host device connections",
						"host", masker.Host(hostID), "error", err.Error())
				}
			}
			wsServer.KickHost(hostID)
			wsServer.DropHostScope(func(pr ws.Principal) bool {
				if pr.Kind != ws.KindDevice {
					return false
				}
				if reconcileFailed {
					return true
				}
				if admissionService == nil {
					return false
				}
				allowed, known := admissionService.Check(hostID, pr.DeviceID)
				return !known || !allowed
			}, hostID)
		})
		admin, adminErr := standalone.NewAdminHandler(standalone.AdminDeps{
			Auth:       authService,
			Store:      db,
			Enrollment: enrollmentService,
			Presence:   standalonePresence{server: wsServer, admission: admissionService, logger: logger, masker: masker},
			Devices:    authService,
			Logger:     logger,
		})
		if adminErr != nil {
			return fmt.Errorf("standalone admin: %w", adminErr)
		}
		adminHandler = admin.Handler()
	}

	var relayMeter relay.TrafficMeter
	if usageMeter != nil {
		relayMeter = usageMeter
	}
	relayService, err := relay.New(relay.Dependencies{
		Auth:        authService,
		Store:       db,
		Payloads:    storage.payloads,
		Backend:     storage.backend,
		Quota:       db,
		Meter:       relayMeter,
		Metrics:     metrics,
		Observation: sink,
		Logger:      logger,
		Config: relay.Config{
			Enabled:          storageEnabled,
			Backend:          cfg.Storage.Backend,
			NodeID:           cfg.Storage.NodeID,
			OwnerID:          cfg.Storage.OwnerID,
			UploadPathPrefix: "/v1/relay/objects",
			Retention:        cfg.Storage.Retention.D(),
			UploadTimeout:    cfg.Storage.UploadTimeout.D(),
			ReadTimeout:      cfg.Storage.ReadTimeout.D(),
			EnvelopeBytes:    transport.EnvelopeBytes,
			PresignTTL:       cfg.Storage.S3.PresignTTL.D(),

			VerifyRatePerSecond: cfg.Storage.VerifyRatePerSecond,
			VerifyBurst:         cfg.Storage.VerifyBurst,
			FenceRatePerSecond:  cfg.Storage.FenceRatePerSecond,
			FenceBurst:          cfg.Storage.FenceBurst,
			FenceMaxPerHost:     cfg.Storage.FenceMaxPerHost,
			MaxInflightObjects:  cfg.External.Meter.MaxInflightObjects,
		},
	})
	if err != nil {
		return fmt.Errorf("relay directory: %w", err)
	}

	// Production object-storage adapter: exact ciphertext reservation and
	// transfer through the deployment-selected backend. The requests service
	// uses it as its PayloadChecker and the object-storage worker uses it for
	// stale-scope cleanup; the WebSocket publish path does not call Stage.
	stager, err := relay.NewStagerWithBackend(db, storage.backend, relay.StagerConfig{
		Enabled:     storageEnabled,
		Backend:     cfg.Storage.Backend,
		NodeID:      cfg.Storage.NodeID,
		OwnerID:     cfg.Storage.OwnerID,
		Retention:   cfg.Storage.Retention.D(),
		Metrics:     metrics,
		Observation: sink,
	})
	if err != nil {
		return fmt.Errorf("payload stager: %w", err)
	}

	queryService, err := query.New(query.Dependencies{
		Store:       db,
		Connections: wsServer,
		Hosts:       wsServer,
		Publisher:   wsServer,
		Config: query.Config{
			MaxTTL: cfg.Requests.MaxTTL.D(),
		},
		Metrics:     metrics,
		Observation: sink,
	})
	if err != nil {
		return fmt.Errorf("query lane: %w", err)
	}
	relayService.SetQueryScopes(queryService)

	selfStatusService, err := selfstatus.New(selfstatus.Dependencies{
		Presence:  wsServer,
		Publisher: wsServer,
		Metrics:   metrics,
		Logger:    logger,
	})
	if err != nil {
		return fmt.Errorf("self-status relay: %w", err)
	}

	requestDeps := requests.Dependencies{
		Store:     db,
		Transport: wsServer,
		Presence:  wsServer,
		Grants:    db,
		Payloads:  stager,
		Config: requests.Config{
			SessionAuthorityRevision: cfg.External.SessionAuthorityRevision,
			ProtocolVersion:          cfg.Protocol.Version,
			MaxTTL:                   cfg.Requests.MaxTTL.D(),
			ForwardInterval:          cfg.Requests.ForwardInterval.D(),
			Lease:                    cfg.Requests.Lease.D(),
			RetryInterval:            cfg.Requests.RetryInterval.D(),
			MaxAttempts:              cfg.Requests.MaxAttempts,
			BatchSize:                cfg.Requests.BatchSize,
			MaxResultBytes:           transport.ResultLimitBytes,
			MaxDeliveryBytes:         transport.HTTPBodyBytes,
			EnvelopeBytes:            int64(transport.EnvelopeBytes),
			PayloadOwnerID:           ownerNodeID(cfg),
			NoticeInterval:           cfg.Requests.ForwardInterval.D(),
			NoticeBatch:              cfg.Requests.BatchSize,
		},
		Metrics:     metrics,
		Masker:      masker,
		Logger:      logger,
		Observation: sink,
	}
	if cfg.Mode == "external" {
		requestDeps.Sessions = db
	}
	requestService, err := requests.New(requestDeps)
	if err != nil {
		return err
	}

	eventService, err := ws.NewEventRouter(ws.EventRouterDependencies{
		Admission: admissionService, Publisher: wsServer, Metrics: metrics, Masker: masker, Logger: logger,
	})
	if err != nil {
		return err
	}

	var onCloudPairingCommitted func(context.Context)
	if controlClient != nil {
		cc := controlClient
		onCloudPairingCommitted = func(ctx context.Context) {
			syncCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
			defer cancel()
			if _, err := cc.Heartbeat(syncCtx); err != nil {
				logger.Warn("post-pairing control heartbeat failed", "error", err.Error())
				cc.Trigger()
			}
		}
	}

	pairingService, err := pairing.New(pairing.Dependencies{
		Store:     db.Control(),
		Policy:    enforcer,
		Transport: wsServer,
		Presence:  wsServer,
		Config: pairing.Config{
			PublicURL:       cfg.PublicURL,
			WSURL:           wsPublicURL,
			InvitationTTL:   cfg.Pairing.InvitationTTL.D(),
			ClaimTimeout:    cfg.Pairing.ClaimTimeout.D(),
			ClaimTTL:        cfg.Pairing.ClaimTTL.D(),
			MaxFailures:     cfg.Pairing.MaxFailures,
			ProtocolVersion: cfg.Protocol.Version,
		},
		Metrics:                 metrics,
		Masker:                  masker,
		Logger:                  logger,
		OnCloudPairingCommitted: onCloudPairingCommitted,
	})
	if err != nil {
		return err
	}

	// A ping-only check would keep a read-only replica or an exhausted pool in
	// rotation. The write probe is a no-op transaction that proves writability.
	readiness.Add("database", diagnostics.DatabaseReadiness(db))
	addReadinessChecks(readiness, wsReadiness, storage.readiness)
	if blockEnforcer != nil {
		readiness.Add("workspace_blocks", blockSetReadiness(blockEnforcer.Ready))
	}

	var externalService *external.Service
	var revocationClient *revocations.Client
	if cfg.Mode == "external" {
		trust, err := externalTrust(cfg)
		if err != nil {
			return err
		}
		externalService, err = external.New(external.Dependencies{
			Trust:                 trust,
			Store:                 db,
			WSURL:                 cfg.External.WSURL,
			NodeID:                cfg.External.NodeID,
			Incarnation:           cfg.External.Incarnation,
			AuthorityPublicKey:    authorityPublicKey(trust),
			HostEnforcer:          authService,
			DevicePairing:         pairingService,
			DeviceGrants:          db,
			DeviceEnforcer:        authService,
			HostClientProbe:       wsServer,
			DeviceSessions:        db,
			DeviceSessionEnforcer: wsServer,
			RequireDeviceSession:  cfg.External.RequireDeviceSession,
		})
		if err != nil {
			return fmt.Errorf("external service: %w", err)
		}
		logger.Info("external account mode enabled", "issuer", trust.Issuer, "region", trust.Region)
		// App-session admission is local, but it is only safe while this node
		// can prove its revocation cursor is current. A deployment without the
		// channel fails startup instead of silently admitting stale sessions.
		revocationClient, err = revocations.New(ctx, revocations.Config{
			BaseURL:     cfg.External.ControlURL,
			Token:       cfg.External.NodeToken,
			NodeID:      cfg.External.NodeID,
			FreshWindow: cfg.External.Sync.FreshWindow.D(),
		}, db, externalService, logger)
		if err != nil {
			return fmt.Errorf("revocation channel: %w", err)
		}
		externalService.ConfigureRevocationFreshness(revocationClient)
		authService.ConfigureSessionPermits(externalPermitAdmitter{service: externalService}, revocationClient)
		// New managed sessions fail closed while the revocation cursor is not
		// fresh. Readiness must reflect that so a rolling deploy or control
		// outage does not keep routing logins and pairing to this node.
		addRevocationReadiness(readiness, revocationClient.Fresh, func() time.Time { return time.Now().UTC() })
		if revocationClient != nil && externalService != nil {
			revocationClient.SetCommandApplier(externalService, controlClient.Trigger)
		}
	}

	// HostReady is the only readiness source that advances an external
	// enrollment. A probe principal cannot publish a Result, so it never
	// reaches this handler, and the auth replay keeps its existing behavior.
	// A same-generation return after eviction revives the Host's preserved
	// grants, so readiness also refreshes its cached admission decisions; a
	// superseded generation stays inactive and denied.
	handleEnrollmentReady := func(ctx context.Context, hostID string) error {
		if externalService == nil {
			return nil
		}
		return advanceHostReadyAndAdmission(ctx, hostID, externalService, admissionService)
	}
	var routeControl route.ControlClient
	if controlClient != nil {
		routeControl = controlClient
	}
	routeService = &route.Service{
		Enrollments: db, Control: routeControl,
		NodeID: cfg.External.NodeID, Incarnation: cfg.External.Incarnation,
		Observe: func(operation string, ok bool) { observeRoute(metrics, operation, ok) },
		Pending: db, Summary: db.SetHostSummary,
		OnAttached: func(ctx context.Context, hostID string) error {
			if err := handleEnrollmentReady(ctx, hostID); err != nil {
				return err
			}
			if controlClient != nil {
				controlClient.Trigger()
			}
			return nil
		},
	}
	if cfg.Mode == "standalone" {
		routeService.StandaloneKey = db.HostAuthorizationKey
	}
	if err := routeService.Restore(ctx); err != nil {
		logger.Warn("restore pending route operations failed", "error", err.Error())
	}
	verifyReady := func(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
		if err := routeService.VerifyReady(ctx, hostID, ready); err != nil {
			return err
		}
		return authService.RememberVerifiedReadiness(ctx, hostID, ready.GetRouteSignedAtUnixMs(),
			identity.Signature(ready.GetRouteSignature(), ready.GetRoutePqSignature()))
	}
	handleReady := func(ctx context.Context, hostID string, ready *whalereinv1.HostReady) error {
		err := processHostReady(ctx, hostID, ready, routeService, db.SetHostDirectory,
			authService.ReplayPendingRevocations, handleEnrollmentReady, logger)
		if err == nil && controlClient != nil {
			controlClient.Trigger()
		}
		return err
	}
	var laneQuota requestlane.QuotaChecker
	if blockEnforcer != nil {
		laneQuota = blockEnforcer
	}
	requestLaneService, err := requestlane.New(requestlane.Dependencies{
		Auth: authService, Requests: requestService, Quota: laneQuota, Publisher: wsServer,
		MaxBodyBytes: transport.HTTPBodyBytes, Logger: logger,
	})
	if err != nil {
		return fmt.Errorf("request lane: %w", err)
	}
	if controlClient != nil {
		wsServer.SetPresenceObserver(func(_ ws.Principal, _ ws.Ref, _ bool) {
			controlClient.Trigger()
		})
	}
	wsServer.SetAuthenticators(wsAuth{service: authService}, wsAuth{service: authService})
	wsServer.SetHostDeviceGrants(hostDeviceGrants{store: db})
	enforcer.SetRegistry(wsServer)
	// One cancellable service context owns background workers and WebSocket
	// readiness work. BindHandlers receives it so shutdown can cancel HostReady
	// work even when a server error, not a signal, triggers the stop.
	serviceCtx, cancelService, err := bindServiceHandlers(ctx, wsServer, ws.Handlers{
		Result:      requestService.HandleHostResult,
		Event:       eventService.Handle,
		RequestLane: requestLaneService,
		Query:       queryService,
		SelfStatus:  selfStatusService,
		VerifyReady: verifyReady,
		Ready:       handleReady,
		RememberKey: authService.RememberHostAuthorizationKey,
		// The verified Host principal, not the frame field, is the host id the
		// Cloud route authorizes. A nil forwarder (no Cloud control
		// configuration) makes the method a no-op.
		SessionAlert: sessionAlertClient.Handle,
	})
	if err != nil {
		return err
	}
	defer cancelService()

	dependencies := httpapi.Dependencies{
		SeparateMetrics:          metricsAddr != "",
		SessionAuthorityRevision: cfg.External.SessionAuthorityRevision,
		RequireDeviceSession:     cfg.Mode == "external" && cfg.External.RequireDeviceSession,
		Auth:                     authService,
		Pairing:                  pairingService,
		Directory:                pairingService,
		SelfStatus:               selfStatusService,
		SelfStatusMaxBytes:       selfstatus.MaxRequestBytes,
		Readiness:                readiness,
		Metrics:                  metrics,
		Masker:                   masker,
		Logger:                   logger,
		MaxBodyBytes:             transport.HTTPBodyBytes,
		ClientAddress:            resolver,
		ClientReference:          referencer,
		Relay:                    relayService,
	}
	// Assign through the interface only when external mode is configured. A
	// typed nil *external.Service would make the interface non-nil and turn the
	// documented 501 into a nil-pointer panic.
	if externalService != nil {
		dependencies.External = externalService
	}
	if enrollmentService != nil {
		dependencies.Standalone = enrollmentService
	}
	if blockEnforcer != nil {
		dependencies.Quota = blockEnforcer
	}
	if usageMeter != nil {
		dependencies.Meter = usageMeter
	}
	api, err := httpapi.New(dependencies)
	if err != nil {
		return err
	}

	logger.Info("access starting", "config", cfg.Redacted(), "version", releaseVersion)

	publicListener, err := net.Listen("tcp", cfg.Listen)
	if err != nil {
		return fmt.Errorf("listen public: %w", err)
	}

	lifecycle := newServiceLifecycle(readiness)
	lifecycle.workerCtx = serviceCtx
	lifecycle.cancelWorkers = cancelService
	if controlClient != nil {
		lifecycle.onDrain = func() { controlClient.SetDraining(true) }
	}
	lifecycle.metrics, lifecycle.metricsListener, err = openMetricsListener(metricsAddr, metrics.Handler())
	if err != nil {
		_ = publicListener.Close()
		return fmt.Errorf("listen metrics: %w", err)
	}
	if adminHandler != nil {
		lifecycle.admin, lifecycle.adminListener, err = openAdminListener(cfg.AdminListen, adminHandler)
		if err != nil {
			if lifecycle.metricsListener != nil {
				_ = lifecycle.metricsListener.Close()
			}
			_ = publicListener.Close()
			return fmt.Errorf("listen admin: %w", err)
		}
	}

	// A ciphertext upload or fetch may legitimately outlive the default HTTP
	// read/write bounds. Keep the bounds at least as large as the configured
	// payload transfer timeout plus a small grace, without changing the
	// behavior of any other route.
	readTimeout, writeTimeout := httpTimeouts(
		cfg.HTTP.ReadTimeout.D(), cfg.HTTP.WriteTimeout.D(), storageEnabled,
		cfg.Storage.UploadTimeout.D(), cfg.Storage.ReadTimeout.D())

	publicServer := &http.Server{
		Handler:           mountWebSocket(api.PublicHandler(), wsServer.Handler()),
		ErrorLog:          errorLog,
		ReadHeaderTimeout: cfg.HTTP.ReadHeaderTimeout.D(),
		ReadTimeout:       readTimeout,
		WriteTimeout:      writeTimeout,
		IdleTimeout:       cfg.HTTP.IdleTimeout.D(),
	}

	var wsListener net.Listener
	if cfg.WS.Listen != "" {
		wsListener, err = net.Listen("tcp", cfg.WS.Listen)
		if err != nil {
			if lifecycle.adminListener != nil {
				_ = lifecycle.adminListener.Close()
			}
			if lifecycle.metricsListener != nil {
				_ = lifecycle.metricsListener.Close()
			}
			_ = publicListener.Close()
			return fmt.Errorf("listen ws: %w", err)
		}
		if cfg.WS.TLSCert != "" {
			certificate, err := tls.LoadX509KeyPair(cfg.WS.TLSCert, cfg.WS.TLSKey)
			if err != nil {
				_ = wsListener.Close()
				if lifecycle.adminListener != nil {
					_ = lifecycle.adminListener.Close()
				}
				if lifecycle.metricsListener != nil {
					_ = lifecycle.metricsListener.Close()
				}
				_ = publicListener.Close()
				return fmt.Errorf("ws tls: %w", err)
			}
			wsListener = tls.NewListener(wsListener, &tls.Config{
				Certificates: []tls.Certificate{certificate},
				MinVersion:   tls.VersionTLS13,
			})
		}
	}

	if ops.wired != nil {
		ops.wired(serviceCtx, cancelService, publicListener)
	}

	var usageWorker func(context.Context) error
	if usageMeter != nil {
		usageWorker = func(runCtx context.Context) error {
			return runUsageCollection(runCtx, wsServer, usageMeter, usageInterval)
		}
	}
	relayWorker := func(runCtx context.Context) error {
		<-runCtx.Done()
		wsServer.ShutdownRelay()
		return nil
	}
	return runServices(ctx, publicServer, publicListener,
		relayWorker, requestService.Run, requestService.RunNotices, usageWorker,
		func(runCtx context.Context) {
			var background sync.WaitGroup
			if controlClient != nil {
				background.Go(func() { controlClient.Run(runCtx) })
			}
			if revocationClient != nil {
				background.Go(func() { revocationClient.Run(runCtx) })
			}
			if sessionAlertClient != nil {
				background.Go(func() { sessionAlertClient.Run(runCtx) })
			}
			if wsListener != nil {
				background.Go(func() {
					wsReadiness.setServing(true)
					defer wsReadiness.setServing(false)
					if err := wsServer.Serve(runCtx, wsListener); err != nil {
						logger.Warn("ws transport stopped", "error", err.Error())
					}
				})
			}
			if usageMeter != nil {
				background.Go(func() { _ = usageMeter.Run(runCtx) })
			}
			if blockEnforcer != nil {
				background.Go(func() { _ = blockEnforcer.Run(runCtx) })
			}
			background.Go(func() { routeService.ReconcileLoop(runCtx, 10*time.Second) })
			if storageEnabled {
				background.Go(func() {
					relay.RunObjectStorage(runCtx, storageWorker(storage.payloads, relayService), stager, cfg.Storage.CleanupInterval.D(), logger)
				})
			}
			// Transient query waiters are bounded by their own deadline even
			// when no result and no disconnect ever arrives.
			background.Go(func() { runExpirySweep(runCtx, time.Second, func() { queryService.Sweep() }) })
			background.Go(func() {
				ops.cleanup(runCtx, db, cfg.Cleanup.Interval.D(), cfg.Cleanup.PairingTokenRetention.D(), cfg.Storage.FenceRetention.D(), logger, metrics)
			})
			background.Wait()
		}, logger, lifecycle)
}

// wsClientIP adapts the trusted-proxy resolver to the WebSocket admission cap.
// An unresolvable address becomes the transport's shared fail-closed bucket.
func wsClientIP(resolver *clientaddr.Resolver) func(*http.Request) string {
	return func(r *http.Request) string {
		identity := resolver.Resolve(r.RemoteAddr, r.Header)
		if identity.Address.IsValid() {
			return identity.Address.String()
		}
		return ""
	}
}

// admissionWarmTimeout bounds the startup grant warm so an unavailable store
// cannot hold startup indefinitely. Cache misses still resolve authoritatively
// on demand, and database readiness keeps the node unready.
const admissionWarmTimeout = 10 * time.Second

// warmAdmission loads durable grant state, including live session-only fallback
// rows, into the bounded admission cache before external traffic is admitted. A
// failed warm is logged and left to on-demand authoritative loads; it does not
// fail startup.
func warmAdmission(ctx context.Context, service *admission.Service, logger *slog.Logger) {
	if service == nil || logger == nil {
		return
	}
	warmCtx, cancel := context.WithTimeout(ctx, admissionWarmTimeout)
	defer cancel()
	if err := service.Warm(warmCtx); err != nil {
		logger.Warn("admission warm failed; grants will load on demand", "error", err.Error())
		return
	}
	logger.Info("admission cache warmed", "grants", service.Counts())
}

// mountWebSocket routes the one transport path on the public handler and leaves
// every other route untouched. The ingress upgrades /v1/ws on the same public
// port, so no second listener is required in a deployment.
func mountWebSocket(public, transport http.Handler) http.Handler {
	mux := http.NewServeMux()
	mux.Handle("/v1/ws", transport)
	mux.Handle("/", public)
	return mux
}

// wsAuth adapts the auth service to the transport's local identity types, so
// the transport package never imports the auth domain.
type wsAuth struct{ service wsAuthService }

// admissionGrantReader is the narrow grant lookup the WebSocket presence gate
// needs. *store.Store implements it; keeping the seam explicit lets tests model
// a missing, revoked and unavailable grant without a database.
type admissionGrantReader interface {
	AdmissionGrantFor(ctx context.Context, hostID, deviceID string) (store.AdmissionGrant, error)
}

// hostDeviceGrants gates Host subscriptions to one Device's presence lane on an
// active grant. A missing row and a revoked row are indistinguishable to the
// caller (both forbidden).
type hostDeviceGrants struct{ store admissionGrantReader }

func (g hostDeviceGrants) HostHasDeviceGrant(ctx context.Context, hostID, deviceID string) error {
	grant, err := g.store.AdmissionGrantFor(ctx, hostID, deviceID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ws.ErrForbidden
		}
		return ws.ErrUnavailable
	}
	if !grant.Active {
		return ws.ErrForbidden
	}
	return nil
}

// externalPermitAdmitter bridges external.Service's single App-session permit
// admission path onto auth.SessionPermitAdmitter without coupling internal/auth
// to internal/external.
type externalPermitAdmitter struct {
	service interface {
		AdmitSessionPermit(ctx context.Context, token string) (store.DeviceSession, error)
	}
}

func (a externalPermitAdmitter) AdmitSessionPermit(ctx context.Context, token string) (store.DeviceSession, error) {
	permission, err := a.service.AdmitSessionPermit(ctx, token)
	if err != nil {
		if errors.Is(err, external.ErrAuthorizationMismatch) ||
			errors.Is(err, external.ErrAuthorizationSignature) ||
			errors.Is(err, external.ErrAuthorizationExpired) {
			return store.DeviceSession{}, auth.ErrUnauthorized
		}
		return store.DeviceSession{}, auth.ErrUnavailable
	}
	return permission, nil
}

// wsAuthService is the authentication surface the WebSocket transport needs.
// *auth.Service implements it; the narrow seam keeps the transport adapter
// testable without a database.
type wsAuthService interface {
	AuthenticateDeviceToken(ctx context.Context, token string) (auth.Identity, error)
	AuthorizeHost(ctx context.Context, identity auth.Identity, hostID string) error
	AuthenticateHost(ctx context.Context, hostID, credential string) error
}

func (a wsAuth) AuthenticateDeviceToken(ctx context.Context, token string) (ws.DeviceIdentity, error) {
	identity, err := a.service.AuthenticateDeviceToken(ctx, token)
	if err != nil {
		return ws.DeviceIdentity{}, wsAuthError(err)
	}
	return ws.DeviceIdentity{DeviceID: identity.DeviceID, SessionID: identity.SessionID,
		ExpiresAt: identity.ExpiresAt}, nil
}

func (a wsAuth) AuthorizeHost(ctx context.Context, identity ws.DeviceIdentity, hostID string) error {
	err := a.service.AuthorizeHost(ctx, auth.Identity{DeviceID: identity.DeviceID, SessionID: identity.SessionID}, hostID)
	return wsAuthError(err)
}

func (a wsAuth) AuthenticateHost(ctx context.Context, hostID, credential string) (ws.HostIdentity, error) {
	if err := a.service.AuthenticateHost(ctx, hostID, credential); err != nil {
		return ws.HostIdentity{}, wsAuthError(err)
	}
	return ws.HostIdentity{HostID: hostID}, nil
}

func wsAuthError(err error) error {
	var denial *auth.AuthorityDenial
	if errors.As(err, &denial) {
		if denial.StatusCode == 503 {
			return ws.ErrUnavailable
		}
		return err
	}
	if errors.Is(err, auth.ErrUnavailable) {
		return ws.ErrUnavailable
	}
	return err
}

// newSessionAlertForwarder builds the bounded Cloud session-alert forwarder
// only when a Cloud control plane is configured. It shares the node bearer and
// base URL of the control client.
func newSessionAlertForwarder(cfg config.Config, cloudConfigured bool, logger *slog.Logger, metrics *diagnostics.Metrics) (*alerts.Client, error) {
	if !cloudConfigured {
		return nil, nil
	}
	return alerts.New(alerts.Config{
		BaseURL: cfg.External.ControlURL,
		Token:   cfg.External.NodeToken,
		Logger:  logger,
		Metrics: metrics,
	})
}
