package main

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/relay"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestStorageSeamConversions keeps the operator settings and the backend seams
// in agreement, including fields that are easy to transpose.
func TestStorageSeamConversions(t *testing.T) {
	cfg := config.Default()
	cfg.Storage.Backend = config.StorageBackendS3
	cfg.Storage.MaxObjectBytes = 1
	cfg.Storage.MaxHostBytes = 2
	cfg.Storage.MaxNodeBytes = 3
	cfg.Storage.MaxObjects = 4
	cfg.Storage.MaxActiveUploads = 5
	cfg.Storage.S3.Bucket = "bucket"
	cfg.Storage.S3.Region = "region"
	cfg.Storage.S3.Endpoint = "https://provider.example"
	cfg.Storage.S3.Prefix = "relay"
	cfg.Storage.S3.ForcePathStyle = true
	cfg.Storage.S3.PresignTTL = config.Duration(60_000_000_000)
	cfg.Storage.S3.AccessKeyID = "key"
	cfg.Storage.S3.SecretAccessKey = "secret"
	cfg.Storage.S3.SessionToken = "token"

	limits := payloadLimits(cfg)
	if limits.MaxObjectBytes != 1 || limits.MaxHostBytes != 2 || limits.MaxNodeBytes != 3 ||
		limits.MaxObjects != 4 || limits.MaxActiveUploads != 5 {
		t.Fatalf("limits = %#v", limits)
	}
	s3 := s3payloadConfig(cfg)
	if s3.Bucket != "bucket" || s3.Region != "region" || s3.Endpoint != "https://provider.example" ||
		s3.Prefix != "relay" || !s3.ForcePathStyle ||
		s3.PresignTTL != cfg.Storage.S3.PresignTTL.D() || s3.AccessKeyID != "key" ||
		s3.SecretAccessKey != "secret" || s3.SessionToken != "token" {
		t.Fatalf("s3 config = %#v", s3)
	}
}

// TestRunServerWiresTheSelectedBackend reaches the broker configuration step
// for each backend, proving startup opens only the configured object path and
// that an s3 deployment needs no payload directory.
func TestRunServerWiresTheSelectedBackend(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	for _, backend := range []string{config.StorageBackendAccessHTTP, config.StorageBackendS3} {
		t.Run(backend, func(t *testing.T) {
			cfg := config.Default()
			cfg.Storage.Backend = backend
			cfg.Storage.NodeID = "node-a"
			cfg.Storage.OwnerID = "node-a"
			cfg.Storage.Enabled = true
			cfg.Storage.RootDir = filepath.Join(t.TempDir(), "payloads")
			cfg.Storage.S3.Bucket = "bucket"
			cfg.Storage.S3.Region = "region"
			cfg.Storage.S3.Prefix = "relay"
			cfg.Storage.S3.PresignTTL = config.Duration(60_000_000_000)
			cfg.Storage.S3.AccessKeyID = "key"
			cfg.Storage.S3.SecretAccessKey = "secret"
			cfg.DatabasePath = filepath.Join(t.TempDir(), "access.db")
			err := runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps())
			if err == nil || !strings.Contains(err.Error(), "configure broker") {
				t.Fatalf("startup error = %v", err)
			}
		})
	}
}

// TestStorageWorkerSelectsOneBackend keeps the cleanup owner tied to the
// deployment mode without running a second worker.
func TestStorageWorkerSelectsOneBackend(t *testing.T) {
	relayService, err := relay.New(relay.Dependencies{Config: relay.Config{Enabled: false}})
	if err != nil {
		t.Fatal(err)
	}
	if worker := storageWorker(nil, relayService); worker == nil {
		t.Fatal("s3 worker missing")
	}
	if worker := storageWorker(&payload.Service{}, relayService); worker == nil {
		t.Fatal("http worker missing")
	}
}

// TestRunServerRejectsInvalidBackendSeams covers the startup errors that must
// precede any listener: an unusable S3 provider setting, an unusable local
// quota directory and an unknown mode.
func TestRunServerRejectsInvalidBackendSeams(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	dbPath := func() string { return filepath.Join(t.TempDir(), "access.db") }

	s3Invalid := config.Default()
	s3Invalid.Storage.Backend = config.StorageBackendS3
	s3Invalid.Storage.S3.Bucket = ""
	s3Invalid.DatabasePath = dbPath()
	if err := runServerWithStore(context.Background(), s3Invalid, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "s3 payload storage") {
		t.Fatalf("invalid s3 = %v", err)
	}

	file := filepath.Join(t.TempDir(), "not-a-directory")
	if err := os.WriteFile(file, []byte("x"), 0o600); err != nil {
		t.Fatal(err)
	}
	httpInvalid := config.Default()
	httpInvalid.Storage.Backend = config.StorageBackendAccessHTTP
	httpInvalid.Storage.Enabled = true
	httpInvalid.Storage.RootDir = file
	httpInvalid.DatabasePath = dbPath()
	if err := runServerWithStore(context.Background(), httpInvalid, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "payload storage") {
		t.Fatalf("invalid http = %v", err)
	}

	unknown := config.Default()
	unknown.Storage.Backend = "bogus"
	unknown.DatabasePath = dbPath()
	if err := runServerWithStore(context.Background(), unknown, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "unsupported storage backend") {
		t.Fatalf("unknown backend = %v", err)
	}
}

// TestRunServerRejectsStorageChangesWithRetainedObjects verifies that an S3
// object keeps its destination across restart and prevents a switch to HTTP.
func TestRunServerRejectsStorageChangesWithRetainedObjects(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	cfg := config.Default()
	cfg.Storage.Backend = config.StorageBackendS3
	cfg.Storage.NodeID = "node-a"
	cfg.Storage.OwnerID = "node-a"
	cfg.Storage.S3.Bucket = "bucket"
	cfg.Storage.S3.Region = "region"
	cfg.Storage.S3.Prefix = "relay"
	cfg.Storage.S3.PresignTTL = config.Duration(60_000_000_000)
	cfg.Storage.S3.AccessKeyID = "key"
	cfg.Storage.S3.SecretAccessKey = "secret"
	cfg.DatabasePath = filepath.Join(t.TempDir(), "access.db")

	// First start adopts the s3 binding, then fails at the broker (no URL).
	if err := runServerWithStore(context.Background(), cfg, logger, defaultStartupStoreOps()); err == nil ||
		!strings.Contains(err.Error(), "configure broker") {
		t.Fatalf("first startup = %v", err)
	}
	db, err := store.Open(context.Background(), cfg.DatabasePath)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	outcome, err := db.ReservePayload(context.Background(), store.PayloadReservation{
		ObjectID: "0123456789abcdef0123456789abcdef", NodeID: "node-a", OwnerID: "node-a",
		HostID: "host", Purpose: "PAYLOAD_PURPOSE_REQUEST", Length: 4, ReservedBytes: 4,
		Digest: make([]byte, 32), ExpiresAt: time.Now().Add(time.Hour), Backend: store.ObjectBackendS3,
	}, store.PayloadLimits{
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4,
	})
	if err != nil || outcome.Reason != "" {
		t.Fatalf("retained object = %#v, %v", outcome, err)
	}
	changedDestination := cfg
	changedDestination.Storage.S3.Prefix = "another"
	err = runServerWithStore(context.Background(), changedDestination, logger, defaultStartupStoreOps())
	if !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("restart with a different S3 destination = %v", err)
	}

	changedBackend := cfg
	changedBackend.Storage.Backend = config.StorageBackendAccessHTTP
	changedBackend.Storage.Enabled = true
	changedBackend.Storage.RootDir = filepath.Join(t.TempDir(), "payloads")
	err = runServerWithStore(context.Background(), changedBackend, logger, defaultStartupStoreOps())
	if !errors.Is(err, store.ErrObjectBackendMismatch) {
		t.Fatalf("switch to HTTP with retained objects = %v", err)
	}

	binding, err := db.ObjectTransport(context.Background())
	if err != nil || !binding.Found || binding.Backend != store.ObjectBackendS3 ||
		binding.Destination != relay.S3Destination(s3payloadConfig(cfg)) {
		t.Fatalf("stored binding after refused reconfiguration = %#v, %v", binding, err)
	}
}
