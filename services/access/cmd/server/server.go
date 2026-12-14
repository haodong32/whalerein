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
	"sync"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/broker"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/blocks"
	"github.com/whalerein/whalerein/services/access/internal/config"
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
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
	"github.com/whalerein/whalerein/services/access/internal/syncquery"
	"github.com/whalerein/whalerein/services/access/internal/syncwrite"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

func runServer(ctx context.Context, cfg config.Config, logger *slog.Logger) error {
	return runServerWithStore(ctx, cfg, logger, defaultStartupStoreOps())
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
	// listener, database or broker connection becomes ready.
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
		"receive_maximum", transport.MaxReceive(),
		"send_in_flight", transport.MaxInFlight(),
		"send_queue_depth", transport.QueueDepth(),
		"send_queue_bytes", transport.QueueBytes(),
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

	presence := broker.NewPresence(cfg.Presence.CacheTTL.D(), metrics, logger)
	readiness := diagnostics.NewReadiness()

	releaseVersion := os.Getenv("WHALEREIN_RELEASE_VERSION")
	if releaseVersion == "" {
		releaseVersion = version
	}
	ring := os.Getenv("WHALEREIN_RELEASE_RING")
	if ring == "" {
		ring = "stable"
	}
	metrics.RegisterBusinessMetrics(releaseVersion, ring, presence.ServingCounts)
	load := newMachineLoad()
	snapshot := nodeSnapshot(readiness, presence.ServingCounts, load, releaseVersion)

	nicReader := hostnic.New(cfg.External.Meter.NICInterface)
	healthProvider := func(ctx context.Context) accesssync.Health {
		ready, hosts, _ := snapshot(ctx)
		counters := nicReader.Read()
		return accesssync.Health{
			Ready: ready, Capacity: uint32(cfg.External.NodeCapacity), HostCount: hosts,
			BootID: counters.BootID, NICInterface: cfg.External.Meter.NICInterface,
			NICScope:   cfg.External.Meter.NICScope,
			NICTxBytes: counters.TxBytes, NICRxBytes: counters.RxBytes,
		}
	}
	syncClient, err := accesssync.NewFromConfig(cfg, releaseVersion, db, logger, func(at time.Time) { metrics.ControlLastSuccess.Set(float64(at.Unix())) }, healthProvider)
	if err != nil {
		return fmt.Errorf("node sync client: %w", err)
	}
	var usageMeter *meter.Meter
	if syncClient != nil && cfg.External.Meter.Enabled {
		usageReporter, reporterErr := meter.NewHTTPReporter(meter.HTTPReporterConfig{
			BaseURL:  cfg.External.ControlURL,
			NodeID:   cfg.External.NodeID,
			Token:    cfg.External.NodeToken,
			Interval: cfg.External.Meter.ReportInterval.D(),
			Sequence: db,
		})
		if reporterErr != nil {
			return fmt.Errorf("usage reporter: %w", reporterErr)
		}
		usageMeter, err = meter.New(meter.Config{}, db, usageReporter, metrics, logger)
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
		logger.Warn("broker.public_url is not configured; deriving the pairing WebSocket URL",
			"ws_public_url", wsPublicURL)
	}

	var service *broker.Service
	connector := broker.NewWSConnector(func(message broker.Message) {
		service.HandleMessage(message)
	}, logger)
	service, err = broker.New(broker.Dependencies{
		Config:      cfg.Broker,
		Transport:   transport,
		Presence:    presence,
		Connector:   connector,
		DeviceHosts: db.ListAuthorizedHostIDs,
		Metrics:     metrics,
		Masker:      masker,
		Logger:      logger,
		Observation: sink,
	})
	if err != nil {
		return err
	}
	var blockEnforcer *blocks.Enforcer
	if syncClient != nil {
		blockEnforcer, err = blocks.NewEnforcer(blocks.EnforcerConfig{}, db, service, logger)
		if err != nil {
			return fmt.Errorf("workspace block enforcement: %w", err)
		}
		blockHandler, handlerErr := blocks.NewBlockHandler(db, blockEnforcer.Notify)
		if handlerErr != nil {
			return fmt.Errorf("workspace block handler: %w", handlerErr)
		}
		if err := syncClient.RegisterCommand(blocks.WorkspaceBlockKind, blockHandler); err != nil {
			return fmt.Errorf("register workspace block handler: %w", err)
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

	enforcer := enforce.New(admissionService)

	authDeps := auth.Dependencies{
		Store:     db.Control(),
		Admission: admissionService,
		Enforcer:  enforcer,
		Presence:  service,
		Transport: service,
		Metrics:   metrics,
		Masker:    masker,
		Logger:    logger,
		Config: auth.Config{
			AdminToken:               cfg.AdminToken,
			HostProvisioningToken:    cfg.HostProvisioningToken,
			AccessUsername:           cfg.Broker.Username,
			AccessPassword:           cfg.Broker.Password,
			ProtocolVersion:          cfg.Protocol.Version,
			RevocationAckTimeout:     cfg.Revocation.AckTimeout.D(),
			RequireHostEnrollment:    cfg.Mode == "external",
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

	// Production staging adapter: exact ciphertext reservation and transfer
	// through the deployment-selected backend. The broker blocks a reference
	// publish until Stage returns a readable object.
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
	service.SetPayloadStager(stager)

	queryService, err := query.New(query.Dependencies{
		Store:       db,
		Connections: presence,
		Hosts:       presence,
		Publisher:   service,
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
		Presence:  presence,
		Publisher: service,
		Metrics:   metrics,
		Logger:    logger,
	})
	if err != nil {
		return fmt.Errorf("self-status relay: %w", err)
	}

	requestDeps := requests.Dependencies{
		Store:    db,
		Broker:   service,
		Presence: service,
		Grants:   db,
		Payloads: stager,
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

	eventService, err := broker.NewEventRouter(broker.EventRouterDependencies{
		Admission: admissionService, Broker: service, Metrics: metrics, Masker: masker, Logger: logger,
	})
	if err != nil {
		return err
	}

	pairingService, err := pairing.New(pairing.Dependencies{
		Store:     db.Control(),
		Policy:    enforcer,
		Transport: service,
		Presence:  service,
		Config: pairing.Config{
			PublicURL:       cfg.PublicURL,
			WSURL:           wsPublicURL,
			InvitationTTL:   cfg.Pairing.InvitationTTL.D(),
			ClaimTimeout:    cfg.Pairing.ClaimTimeout.D(),
			ClaimTTL:        cfg.Pairing.ClaimTTL.D(),
			MaxFailures:     cfg.Pairing.MaxFailures,
			ProtocolVersion: cfg.Protocol.Version,
		},
		Metrics: metrics,
		Masker:  masker,
		Logger:  logger,
	})
	if err != nil {
		return err
	}

	// A ping-only check would keep a read-only replica or an exhausted pool in
	// rotation. The write probe is a no-op transaction that proves writability.
	readiness.Add("database", diagnostics.DatabaseReadiness(db))
	addReadinessChecks(readiness, service, presence, storage.readiness)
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
			HostClientGrants:      db,
			HostClientProbe:       service,
			HostPresence:          presence,
			DeviceSessions:        db,
			DeviceSessionEnforcer: service,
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
		authService.ConfigureSessionPermits(externalService, revocationClient)
	}
	if syncClient != nil && externalService != nil {
		queries, err := syncquery.New(syncquery.Dependencies{
			Service:  externalService,
			Presence: presence,
		})
		if err != nil {
			return fmt.Errorf("node sync query handlers: %w", err)
		}
		if err := queries.Register(syncClient); err != nil {
			return fmt.Errorf("register node sync query handlers: %w", err)
		}
		writes, err := syncwrite.New(syncwrite.Dependencies{Service: externalService})
		if err != nil {
			return fmt.Errorf("node sync write handlers: %w", err)
		}
		if err := writes.Register(syncClient); err != nil {
			return fmt.Errorf("register node sync write handlers: %w", err)
		}
	}

	// HostReady is the only readiness source that advances an external
	// enrollment. A probe principal cannot publish a Result, so it never
	// reaches this handler, and the auth replay keeps its existing behavior.
	var routeControl route.ControlClient
	if syncClient != nil {
		routeControl = &route.SyncControl{Client: syncClient}
	}
	routeService = &route.Service{
		Enrollments: db, Control: routeControl,
		NodeID: cfg.External.NodeID, Incarnation: cfg.External.Incarnation,
		Observe: func(operation string, ok bool) { observeRoute(metrics, operation, ok) },
		Pending: db, Summary: db.SetHostSummary,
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
		return processHostReady(ctx, hostID, ready, routeService, db.SetHostDirectory,
			authService.ReplayPendingRevocations,
			func(ctx context.Context, hostID string) error {
				if externalService == nil {
					return nil
				}
				return externalService.HandleHostReady(ctx, hostID)
			}, logger)
	}
	var laneQuota requestlane.QuotaChecker
	if blockEnforcer != nil {
		laneQuota = blockEnforcer
	}
	requestLaneService, err := requestlane.New(requestlane.Dependencies{
		Auth: authService, Requests: requestService, Quota: laneQuota, Publisher: service,
		MaxBodyBytes: transport.HTTPBodyBytes, Logger: logger,
	})
	if err != nil {
		return fmt.Errorf("request lane: %w", err)
	}
	if err := service.BindHandlers(broker.Handlers{
		Result: requestService.HandleHostResult, Event: eventService.Handle,
		RequestLane: requestLaneService,
		Query:       queryService, SelfStatus: selfStatusService,
		VerifyReady: verifyReady, Ready: handleReady,
		RememberKey: authService.RememberHostAuthorizationKey, Connected: enforcer.Reconcile,
	}); err != nil {
		return err
	}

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
		InternalToken:            cfg.Internal.CallbackToken,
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
	internalListener, err := net.Listen("tcp", cfg.InternalListen)
	if err != nil {
		_ = publicListener.Close()
		return fmt.Errorf("listen internal: %w", err)
	}

	lifecycle := serviceLifecycle{readiness: readiness, readyDelay: time.Second, shutdownTimeout: 120 * time.Second}
	lifecycle.metrics, lifecycle.metricsListener, err = openMetricsListener(metricsAddr, metrics.Handler())
	if err != nil {
		_ = internalListener.Close()
		_ = publicListener.Close()
		return fmt.Errorf("listen metrics: %w", err)
	}

	// A ciphertext upload or fetch may legitimately outlive the default HTTP
	// read/write bounds. Keep the bounds at least as large as the configured
	// payload transfer timeout plus a small grace, without changing the
	// behavior of any other route.
	readTimeout, writeTimeout := httpTimeouts(
		cfg.HTTP.ReadTimeout.D(), cfg.HTTP.WriteTimeout.D(), storageEnabled,
		cfg.Storage.UploadTimeout.D(), cfg.Storage.ReadTimeout.D())

	publicServer := &http.Server{
		Handler:           api.PublicHandler(),
		ErrorLog:          errorLog,
		ReadHeaderTimeout: cfg.HTTP.ReadHeaderTimeout.D(),
		ReadTimeout:       readTimeout,
		WriteTimeout:      writeTimeout,
		IdleTimeout:       cfg.HTTP.IdleTimeout.D(),
	}
	internalServer := &http.Server{
		Handler:           api.InternalHandler(),
		ErrorLog:          errorLog,
		ReadHeaderTimeout: cfg.HTTP.ReadHeaderTimeout.D(),
		ReadTimeout:       readTimeout,
		WriteTimeout:      writeTimeout,
		IdleTimeout:       cfg.HTTP.IdleTimeout.D(),
	}

	// The WebSocket transport is the client/Host data plane. It is always
	// mounted on the public HTTPS handler at /v1/ws, so an ingress upgrade on
	// the public port reaches the in-process transport and a node needs exactly
	// one public port. A dedicated listener is optional and exists for tests
	// and development.
	wsServer, err := ws.New(ws.Config{
		Listen:                     cfg.WS.Listen,
		MaxFrame:                   cfg.WS.MaxFrame,
		PingInterval:               cfg.WS.PingInterval.D(),
		IdleTimeout:                cfg.WS.IdleTimeout.D(),
		MaxConnectionsPerIP:        cfg.WS.MaxConnectionsPerIP,
		MaxConnectionsPerPrincipal: cfg.WS.MaxConnectionsPerPrincipal,
		// Behind the ingress every peer looks like the proxy. Resolve the real
		// address with the same trusted-proxy rules the HTTP API uses, so the
		// per-IP bound never collapses into a node-wide bound.
		ClientIP: func(r *http.Request) string {
			identity := resolver.Resolve(r.RemoteAddr, r.Header)
			if identity.Address.IsValid() {
				return identity.Address.String()
			}
			return ""
		},
	}, wsAuth{service: authService}, wsAuth{service: authService}, logger)
	if err != nil {
		_ = internalListener.Close()
		_ = publicListener.Close()
		return fmt.Errorf("ws transport: %w", err)
	}
	wsServer.SetHostDeviceGrants(hostDeviceGrants{store: db})
	connector.SetServer(wsServer)
	service.SetTransport(wsServer)
	wsServer.SetBlocker(service.Blocked)
	enforcer.SetRegistry(wsServer)
	if epoch := wsServer.Epoch(); epoch != "" {
		service.Presence().SetBrokerEpoch(epoch)
	}
	wsServer.SetPresenceObserver(func(principal ws.Principal, connection ws.Ref, online bool) {
		now := time.Now().UTC()
		if principal.HostID != "" {
			service.Presence().SetHostOnline(principal.HostID, online, now)
		}
		if principal.DeviceID != "" {
			service.Presence().SetDeviceOnline(principal.DeviceID, online, now)
		}
	})
	// The query lane binds each transient waiter to the exact connection. Every
	// admitted connection must be recorded, not only the first one that makes
	// the principal online: a watcher and a command share one Device identity.
	wsServer.SetConnectionObserver(func(principal ws.Principal, connection ws.Ref, connected bool) {
		if principal.DeviceID == "" {
			return
		}
		ref := store.ConnectionRef{Epoch: connection.Epoch, ID: connection.ID}
		if connected {
			service.Presence().NoteDeviceConnection(principal.DeviceID, ref, principal.SessionID)
		} else {
			service.Presence().DropDeviceConnection(principal.DeviceID, ref)
		}
	})
	publicServer.Handler = mountWebSocket(api.PublicHandler(), wsServer.Handler())

	var wsListener net.Listener
	if cfg.WS.Listen != "" {
		wsListener, err = net.Listen("tcp", cfg.WS.Listen)
		if err != nil {
			_ = internalListener.Close()
			_ = publicListener.Close()
			return fmt.Errorf("listen ws: %w", err)
		}
		if cfg.WS.TLSCert != "" {
			certificate, err := tls.LoadX509KeyPair(cfg.WS.TLSCert, cfg.WS.TLSKey)
			if err != nil {
				_ = wsListener.Close()
				_ = internalListener.Close()
				_ = publicListener.Close()
				return fmt.Errorf("ws tls: %w", err)
			}
			wsListener = tls.NewListener(wsListener, &tls.Config{
				Certificates: []tls.Certificate{certificate},
				MinVersion:   tls.VersionTLS13,
			})
		}
	}

	usageWorker := func(runCtx context.Context) error { return idleWorker(runCtx) }
	if usageMeter != nil {
		usageWorker = func(runCtx context.Context) error { return runUsageCollection(runCtx, wsServer, usageMeter) }
	}
	return runServices(ctx, publicServer, internalServer, publicListener, internalListener,
		service.Run, requestService.Run, requestService.RunNotices, usageWorker,
		func(runCtx context.Context) {
			var background sync.WaitGroup
			if syncClient != nil {
				background.Go(func() { _ = syncClient.Run(runCtx) })
			}
			if revocationClient != nil {
				background.Go(func() { revocationClient.Run(runCtx) })
			}
			if wsListener != nil {
				background.Go(func() {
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
			sweeps := []func(){func() { queryService.Sweep() }}
			if externalService != nil {
				sweeps = append(sweeps, externalService.SweepSessionProofs)
			}
			background.Go(func() { runExpirySweep(runCtx, time.Second, sweeps...) })
			background.Go(func() {
				ops.cleanup(runCtx, db, cfg.Cleanup.Interval.D(), cfg.Cleanup.PairingTokenRetention.D(), cfg.Storage.FenceRetention.D(), logger, metrics)
			})
			background.Wait()
		}, logger, lifecycle)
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
type wsAuth struct{ service *auth.Service }

// hostDeviceGrants gates Host subscriptions to one Device's presence lane on an
// active grant. A missing row and a revoked row are indistinguishable to the
// caller (both forbidden).
type hostDeviceGrants struct{ store *store.Store }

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

func (a wsAuth) AuthenticateDeviceToken(ctx context.Context, token string) (ws.DeviceIdentity, error) {
	identity, err := a.service.AuthenticateDeviceToken(ctx, token)
	if err != nil {
		if errors.Is(err, auth.ErrUnavailable) {
			return ws.DeviceIdentity{}, ws.ErrUnavailable
		}
		return ws.DeviceIdentity{}, err
	}
	return ws.DeviceIdentity{DeviceID: identity.DeviceID, SessionID: identity.SessionID,
		ExpiresAt: identity.ExpiresAt}, nil
}

func (a wsAuth) AuthorizeHost(ctx context.Context, identity ws.DeviceIdentity, hostID string) error {
	err := a.service.AuthorizeHost(ctx, auth.Identity{DeviceID: identity.DeviceID, SessionID: identity.SessionID}, hostID)
	if errors.Is(err, auth.ErrUnavailable) {
		return ws.ErrUnavailable
	}
	return err
}

func (a wsAuth) AuthenticateBroker(ctx context.Context, clientID, username, password string) (ws.HostIdentity, error) {
	identity, err := a.service.AuthenticateBroker(ctx, clientID, username, password)
	if err != nil {
		return ws.HostIdentity{}, err
	}
	return ws.HostIdentity{HostID: identity.HostID}, nil
}
